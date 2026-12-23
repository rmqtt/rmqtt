//! Configuration types for the ACL plugin.
//!
//! Defines [`PluginConfig`], [`Rule`], [`Access`], [`User`], [`Control`],
//! and [`Topics`] used to control publish/subscribe access based on client
//! identity, IP address, protocol version, and topic filters.

use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;

use anyhow::{anyhow, bail, ensure, Context};
use ipnet::IpNet;
use serde::de::{self, Deserializer};
use serde::ser;
use serde::{Deserialize, Serialize};
use serde_json::{self, Value};
use tokio::sync::RwLock;

use rmqtt::topic::is_literal_topic_level;
use rmqtt::trie::{VecToString, VecToTopic};
use rmqtt::{
    hook::Priority,
    trie::TopicTree,
    types::{ClientId, Id, Password, Superuser, Topic, UserName},
    Error, Result,
};

type DashSet<V> = dashmap::DashSet<V, ahash::RandomState>;

/// Placeholder for client ID in topic filters.
pub const PH_C: &str = "%c";
/// Placeholder for username in topic filters.
pub const PH_U: &str = "%u";

/// Top-level configuration for the ACL plugin.
///
/// Controls access rules, hook priority, and behavior when a publish
/// is rejected.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PluginConfig {
    /// Disconnect the client if a publish is rejected by ACL rules.
    #[serde(default = "PluginConfig::disconnect_if_pub_rejected_default")]
    pub disconnect_if_pub_rejected: bool,

    /// Hook execution priority.
    #[serde(default = "PluginConfig::priority_default")]
    pub priority: Priority,

    #[serde(
        default = "PluginConfig::rules_default",
        serialize_with = "PluginConfig::serialize_rules",
        deserialize_with = "PluginConfig::deserialize_rules"
    )]
    rules: (Vec<Rule>, RedactedJson),
}

impl PluginConfig {
    fn disconnect_if_pub_rejected_default() -> bool {
        true
    }

    fn priority_default() -> Priority {
        10
    }

    fn rules_default() -> (Vec<Rule>, RedactedJson) {
        let rules = r###"rules = [
                ["allow", { user = "dashboard" }, "subscribe", ["$SYS/#"]],
                ["allow", { ipaddr = "127.0.0.1" }, "pubsub", ["$SYS/#", "#"]],
                ["deny", "all", "subscribe", ["$SYS/#", { eq = "#" }]],
                # The rule below OMITS the action column, which resolves to ALL
                # operations, INCLUDING CONNECT. This plugin also hooks
                # ClientAuthenticate: with this rule every connection is
                # explicitly allowed, unless an earlier auth plugin already
                # returned 'deny'. A connection that a custom auth plugin
                # (rmqtt-auth-http, rmqtt-auth-jwt, ...) decided to 'ignore' is
                # allowed here too, EVEN when allow_anonymous = false. If you
                # enable a custom auth plugin, comment out ["allow", "all"] and
                # enable ["deny", "all"] for fail-closed behavior.
                ["allow", "all"]
                #["deny", "all"]
        ]"###;

        let josn_rules = match toml::from_str::<serde_json::Value>(rules) {
            Ok(mut josn_rules) => {
                let rules =
                    josn_rules.as_object_mut().and_then(|obj| obj.remove("rules").map(Self::parse_rules));
                match rules {
                    Some(Ok(rules)) => rules,
                    Some(Err(e)) => {
                        log::error!("{e}");
                        Default::default()
                    }
                    None => Default::default(),
                }
            }
            Err(e) => {
                log::error!("{e}");
                Default::default()
            }
        };

        josn_rules
    }

    /// Returns the parsed ACL rule list.
    #[inline]
    pub fn rules(&self) -> &Vec<Rule> {
        let (_rules, _) = &self.rules;
        _rules
    }

    #[inline]
    fn serialize_rules<S>(rules: &(Vec<Rule>, RedactedJson), s: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: ser::Serializer,
    {
        let (_, rules) = rules;
        rules.serialize(s)
    }

    /// Deserializes ACL rules from a `serde_json::Value`, returning both the parsed
    /// `Vec<Rule>` and the original JSON value for re-serialization.
    #[inline]
    pub fn deserialize_rules<'de, D>(
        deserializer: D,
    ) -> std::result::Result<(Vec<Rule>, RedactedJson), D::Error>
    where
        D: Deserializer<'de>,
    {
        let json_rules = serde_json::Value::deserialize(deserializer)?;
        // `{:#}` keeps the reason, not only the outermost context.
        Self::parse_rules(json_rules).map_err(|e| de::Error::custom(format!("{e:#}")))
    }

    /// Serializes the configuration to a JSON value.
    #[inline]
    pub fn to_json(&self) -> Result<serde_json::Value> {
        Ok(serde_json::to_value(self)?)
    }

    #[inline]
    fn parse_rules(json_rules: serde_json::Value) -> Result<(Vec<Rule>, RedactedJson)> {
        let mut rules = Vec::new();
        if let Some(rules_cfg) = json_rules.as_array() {
            for rule_cfg in rules_cfg {
                let r = Rule::try_from(rule_cfg)?;
                rules.push(r);
            }
        }
        Ok((rules, RedactedJson(json_rules)))
    }
}

/// A single ACL rule specifying access permission, matching users, MQTT
/// operation control, and topic filters.
#[derive(Debug, Clone)]
pub struct Rule {
    pub access: Access,
    pub users: Vec<User>,
    pub control: Control,
    pub topics: Topics,
}

impl Rule {
    /// Adds a topic filter owned by the given connection identity to this
    /// rule's topic tree.
    #[inline]
    pub async fn add_topic_filter(&self, topic_filter: &str, owner: Id) -> Result<()> {
        let t = Topic::from_str(topic_filter)?;
        self.topics.tree.write().await.insert(&t, Some(owner));
        Ok(())
    }

    /// Removes the tree entries matching `topic` that are owned by `owner`.
    ///
    /// Ownership is the full connection `Id`, not only the ClientId: a
    /// takeover creates a new connection `Id` for the same ClientId, so the
    /// old connection's teardown cannot remove the new connection's entries.
    #[inline]
    pub async fn remove_topic(&self, topic: &str, owner: &Id) -> Result<()> {
        let mut topics = Vec::new();
        {
            let t = Topic::from_str(topic)?;
            for (topic_levels, owners) in self.topics.tree.read().await.matches(&t).iter() {
                for entry_owner in owners.iter() {
                    if entry_owner.as_ref() == Some(owner) {
                        topics.push(topic_levels.to_topic());
                    }
                }
            }
        }
        let owner = Some(owner.clone());
        for topic in topics {
            self.topics.tree.write().await.remove(&topic, &owner);
        }
        Ok(())
    }

    /// Checks whether all user conditions in this rule are satisfied by the
    /// given client `id`.
    ///
    /// Returns `(all_users_hit, superuser)`.
    #[inline]
    pub fn hit(
        &self,
        id: &Id,
        password: Option<&Password>,
        protocol: Option<u8>,
        allow: bool,
    ) -> (bool, Superuser) {
        let mut superuser: Superuser = false;
        for user in &self.users {
            let (hit, _superuser) = user.hit(id, password, protocol, allow);
            if !hit {
                return (false, false);
            }
            superuser = _superuser;
        }
        (true, superuser)
    }
}

impl std::convert::TryFrom<&serde_json::Value> for Rule {
    type Error = Error;
    #[inline]
    fn try_from(rule_cfg: &serde_json::Value) -> std::result::Result<Self, Self::Error> {
        let err_msg = format!("ACL Rule config error, rule config is {:?}", RedactedJson(rule_cfg.clone()));
        if let Some(cfg_items) = rule_cfg.as_array() {
            let access_cfg = cfg_items.first().ok_or_else(|| anyhow!(err_msg.clone()))?;
            let user_cfg = cfg_items.get(1).ok_or_else(|| anyhow!(err_msg))?;
            let control_cfg = cfg_items.get(2);
            let topics_cfg = cfg_items.get(3);

            let access = Access::try_from(access_cfg)?;
            let users = users_try_from(user_cfg, access)?;
            let control = Control::try_from(control_cfg)?;
            let topics = Topics::try_from(topics_cfg)?;
            if topics_cfg.is_some() && matches!(control, Control::Connect) {
                log::warn!("ACL Rule config, the third column of a quadruple is Connect, but the fourth column is not empty! topics config is {topics_cfg:?}");
            }
            Ok(Rule { access, users, control, topics })
        } else {
            Err(anyhow!(err_msg))
        }
    }
}

/// Whether the rule allows or denies access.
#[derive(Debug, Clone, Copy)]
pub enum Access {
    Allow,
    Deny,
}

const REDACTED_PASSWORD: &str = "******";

/// A rule password whose `Debug` output never reveals the secret.
#[derive(Clone)]
pub struct RedactedPassword(Password);

impl std::fmt::Debug for RedactedPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{REDACTED_PASSWORD:?}")
    }
}

/// Rule JSON kept as configured; its `Debug` and `Serialize` output mask every `"password"`.
#[derive(Clone, Default)]
pub struct RedactedJson(Value);

impl std::fmt::Debug for RedactedJson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", redact(self.0.clone()))
    }
}

impl Serialize for RedactedJson {
    fn serialize<S: ser::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        redact(self.0.clone()).serialize(s)
    }
}

/// Returns `v` with the value of every `"password"` key replaced.
fn redact(v: Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| {
                    let v = if k == "password" { Value::String(REDACTED_PASSWORD.into()) } else { redact(v) };
                    (k, v)
                })
                .collect(),
        ),
        Value::Array(items) => items.into_iter().map(redact).collect(),
        _ => v,
    }
}

/// A client matching criterion used in ACL rules.
///
/// Can match by username (optionally with password and superuser flag),
/// client ID, IP address, MQTT protocol version, or match all clients.
#[derive(Debug, Clone)]
pub enum User {
    Username(UserNameMatch, Option<RedactedPassword>, Superuser),
    Clientid(ClientId),
    Ipaddr(IpNet),
    Protocol(u8), //MQTT Protocol Ver, 3=MQTT 3.1, 4=MQTT 3.11, 5=MQTT 5.0
    All,
}

/// How a username is matched: literally or by prefix.
#[derive(Debug, Clone)]
pub enum UserNameMatch {
    Eq(UserName),
    Prefix(UserName),
}

impl UserNameMatch {
    #[inline]
    fn is_match(&self, name: &str) -> bool {
        match self {
            UserNameMatch::Eq(n) => n == name,
            UserNameMatch::Prefix(n) => name.starts_with(&**n),
        }
    }
}

impl User {
    /// Checks whether this user criterion matches the given client `id`.
    ///
    /// Returns `(matched, superuser)`.
    #[inline]
    pub fn hit(
        &self,
        id: &Id,
        password: Option<&Password>,
        protocol: Option<u8>,
        allow: bool,
    ) -> (bool, Superuser) {
        match self {
            User::All => (true, false),
            User::Username(name1, password1, superuser) => {
                match (id.username.as_ref(), password, password1, allow) {
                    (Some(name2), Some(password2), Some(password1), true) => {
                        (name1.is_match(name2) && password1.0 == *password2, *superuser)
                    }
                    (Some(name2), Some(_), &Some(_), false) => (name1.is_match(name2), false),
                    (Some(name2), _, None, true) => (name1.is_match(name2), *superuser),
                    (Some(name2), _, None, false) => (name1.is_match(name2), false),
                    (Some(_), None, Some(_), _) => (false, false),
                    (None, _, _, _) => (false, false),
                }
            }
            User::Clientid(clientid) => (id.client_id == clientid, false),
            User::Ipaddr(net) => {
                // to_canonical: an IPv4-mapped IPv6 client still matches IPv4 rules
                (id.remote_addr.is_some_and(|a| net.contains(&a.ip().to_canonical())), false)
            }
            User::Protocol(protocol1) => {
                if let Some(protocol) = protocol {
                    (protocol == *protocol1, false)
                } else {
                    (false, false)
                }
            }
        }
    }
}

/// The MQTT operation(s) an ACL rule applies to.
#[derive(Debug, Clone, Copy)]
pub enum Control {
    ///ALL
    All,
    ///CONNECT
    Connect,
    ///PUBLISH
    Publish,
    ///SUBSCRIBE
    Subscribe,
    ///PUBLISH and SUBSCRIBE
    Pubsub,
}

/// Topic filters associated with an ACL rule.
///
/// Supports exact-match topics (`eqs`), topic-tree matching (`tree`),
/// and placeholder substitution for `%u` (username) and `%c` (client ID).
#[derive(Debug, Clone)]
pub struct Topics {
    pub all: bool,
    /// Static exact topics apply to every client.
    pub eqs: Arc<DashSet<String>>,
    /// Exact rules that carry `%c` / `%u`. Expanded for the requesting client
    /// at authorization time; nothing is stored per connection.
    pub eq_placeholders: Vec<String>,
    //"sensor/%u/ctrl", "sensor/%c/ctrl"
    /// `None` = static filter shared by every client; `Some(owner)` = filter
    /// expanded for one connection (`session.id`).
    pub tree: Arc<RwLock<TopicTree<Option<Id>>>>,
    pub placeholders: Vec<String>, //"sensor/%u/ctrl", "sensor/%c/ctrl"
}

/// Whether every placeholder that `template` actually uses carries a value
/// that can be one literal topic level.
///
/// The outcome must be a refusal (skip the filter), not a rewritten value:
/// `%c` = `+` would become a single-level wildcard, `%c` = `a/b` would move the
/// rule into another client's subtree, and a `%u` with no value (`None` or the
/// empty string) would collapse into the Blank level `user//`, shared by every
/// username-less client.
pub(crate) fn placeholder_values_are_literal(
    template: &str,
    client_id: &str,
    username: Option<&str>,
) -> bool {
    let cid_ok = !template.contains(PH_C) || is_literal_topic_level(client_id);
    let un_ok = !template.contains(PH_U) || username.is_some_and(is_literal_topic_level);
    cid_ok && un_ok
}

/// Whether `topic` is exactly what `template` produces for this identity,
/// without allocating. The caller must have checked
/// [`placeholder_values_are_literal`] first.
fn eq_placeholder_matches(template: &str, client_id: &str, username: Option<&str>, topic: &str) -> bool {
    let mut rest = template;
    let mut t = topic;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix(PH_C) {
            let Some(rest_t) = t.strip_prefix(client_id) else { return false };
            rest = after;
            t = rest_t;
        } else if let Some(after) = rest.strip_prefix(PH_U) {
            let Some(un) = username else { return false };
            let Some(rest_t) = t.strip_prefix(un) else { return false };
            rest = after;
            t = rest_t;
        } else {
            let ch = rest.chars().next().expect("rest is non-empty");
            let n = ch.len_utf8();
            if !t.starts_with(&rest[..n]) {
                return false;
            }
            rest = &rest[n..];
            t = &t[n..];
        }
    }
    t.is_empty()
}

impl Topics {
    /// Checks whether the given `topic_filter` string matches any topic in
    /// this rule for the requesting session `session_id`.
    pub async fn is_match(&self, topic_filter: &Topic, topic_filter_str: &str, session_id: &Id) -> bool {
        let client_id: &str = &session_id.client_id;
        let username = session_id.username.as_deref();

        if self.all {
            return true;
        }

        if self.eqs.contains(topic_filter_str) {
            return true;
        }

        for template in &self.eq_placeholders {
            if placeholder_values_are_literal(template, client_id, username)
                && eq_placeholder_matches(template, client_id, username, topic_filter_str)
            {
                return true;
            }
        }

        {
            let tree = self.tree.read().await;
            let matcheds = tree.matches(topic_filter);
            for (topic, values) in matcheds.iter() {
                log::debug!("topic: {:?}, topic_filter_str: {topic_filter_str}", topic.to_string());
                log::debug!("values: {values:?}");
                for owner in values {
                    log::debug!("owner: {owner:?}, session_id: {session_id:?}");
                    if let Some(owner) = owner {
                        if owner == session_id {
                            return true;
                        }
                    } else {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Checks whether a rule topic filter covers the requested SUBSCRIBE
    /// filter: every topic name matched by `topic_filter` must also be matched
    /// by a filter in this rule.
    ///
    /// Unlike [`Topics::is_match`], which treats its argument as a concrete
    /// topic name for PUBLISH checks, a SUBSCRIBE filter may itself contain
    /// wildcards, so a rule ending in `+` must not cover a requested `#`.
    pub async fn covers_filter(&self, topic_filter: &Topic, topic_filter_str: &str, session_id: &Id) -> bool {
        let client_id: &str = &session_id.client_id;
        let username = session_id.username.as_deref();

        if self.all {
            return true;
        }

        if self.eqs.contains(topic_filter_str) {
            return true;
        }

        for template in &self.eq_placeholders {
            if placeholder_values_are_literal(template, client_id, username)
                && eq_placeholder_matches(template, client_id, username, topic_filter_str)
            {
                return true;
            }
        }

        let tree = self.tree.read().await;
        tree.covers_filter(topic_filter, |value| match value {
            None => true,
            Some(owner) => owner == session_id,
        })
    }
}

impl std::convert::TryFrom<&serde_json::Value> for Access {
    type Error = Error;
    #[inline]
    fn try_from(access_cfg: &serde_json::Value) -> std::result::Result<Self, Self::Error> {
        let err_msg = format!("ACL Rule config error, access config is {access_cfg:?}");
        match access_cfg.as_str().ok_or_else(|| anyhow!(err_msg.clone()))?.to_lowercase().as_str() {
            "allow" => Ok(Access::Allow),
            "deny" => Ok(Access::Deny),
            _ => Err(anyhow!(err_msg)),
        }
    }
}

/// Parses a `user = { <kind> = "<value>" }` matcher, where `<kind>` is `eq`
/// or `prefix`.
///
/// # Errors
///
/// Returns an error if the map does not have exactly one key, the key is
/// unknown, the value is not a string, or a `prefix` is empty (it would match
/// every username).
fn parse_matcher(map: &serde_json::Map<String, Value>) -> Result<UserNameMatch> {
    let mut entries = map.iter();
    let (Some((key, value)), None) = (entries.next(), entries.next()) else {
        bail!("user matcher must have exactly one of 'eq' or 'prefix'");
    };
    let value = value.as_str().ok_or_else(|| anyhow!("user matcher '{key}' must be a string"))?;
    match key.as_str() {
        "eq" => Ok(UserNameMatch::Eq(UserName::from(value))),
        "prefix" => {
            ensure!(!value.is_empty(), "user matcher 'prefix' must not be empty");
            Ok(UserNameMatch::Prefix(UserName::from(value)))
        }
        _ => bail!("user matcher '{key}' is not recognized, expected 'eq' or 'prefix'"),
    }
}

/// Parses the `user` condition with its `password` and `superuser` options;
/// `None` if the rule has no `user`. The types of the options are checked by
/// [`users_try_from`].
///
/// # Errors
///
/// Returns an error if `user` is neither a string nor a map, or if `password`
/// or `superuser` is set without `user`.
fn username_try_from(map: &serde_json::Map<String, Value>, access: Access) -> Result<Option<User>> {
    let password = map.get("password").and_then(|v| v.as_str());
    let superuser = map.get("superuser").and_then(|v| v.as_bool());
    let name = match map.get("user") {
        Some(Value::String(name)) => UserNameMatch::Eq(UserName::from(name.as_str())),
        Some(Value::Object(matcher)) => parse_matcher(matcher)?,
        Some(_) => bail!("'user' must be a string or a map"),
        None => {
            ensure!(password.is_none() && superuser.is_none(), "'password' and 'superuser' require 'user'");
            return Ok(None);
        }
    };
    Ok(Some(match access {
        Access::Deny => User::Username(name, None, false),
        Access::Allow => User::Username(
            name,
            password.map(|p| RedactedPassword(Password::from(p.to_owned()))),
            superuser.unwrap_or_default(),
        ),
    }))
}

/// Parses a rule's condition column: `"all"` or a map of conditions that must
/// all hold.
///
/// # Errors
///
/// Returns an error for anything else, for an unknown key or a value of the
/// wrong type in the map, and for a map without any condition, which would
/// otherwise match every client.
fn users_try_from(user_cfg: &Value, access: Access) -> Result<Vec<User>> {
    let context = || format!("ACL Rule config error, user config is {:?}", RedactedJson(user_cfg.clone()));
    let Value::Object(map) = user_cfg else {
        return match user_cfg {
            Value::String(all) if all.eq_ignore_ascii_case("all") => Ok(vec![User::All]),
            _ => Err(anyhow!("expected \"all\" or a map")).with_context(context),
        };
    };
    let mut users = Vec::with_capacity(map.len());
    users.extend(username_try_from(map, access).with_context(context)?);
    for (key, value) in map {
        match (key.as_str(), value) {
            // Handled by `username_try_from`.
            ("user", Value::String(_) | Value::Object(_))
            | ("password", Value::String(_))
            | ("superuser", Value::Bool(_)) => {}
            ("clientid", Value::String(c)) => users.push(User::Clientid(ClientId::from(c.as_str()))),
            ("ipaddr", Value::String(ip)) => {
                let net = ip.parse::<IpNet>().or_else(|_| ip.parse::<IpAddr>().map(IpNet::from));
                let net = net.map_err(|_| anyhow!("'ipaddr' = {ip} is not an IP address or CIDR range"));
                users.push(User::Ipaddr(net.with_context(context)?));
            }
            ("protocol", Value::Number(n)) => {
                let protocol = n.as_u64().and_then(|p| u8::try_from(p).ok());
                let protocol = protocol.ok_or_else(|| anyhow!("'protocol' = {n} is not a protocol level"));
                users.push(User::Protocol(protocol.with_context(context)?));
            }
            _ => {
                let value = redact(serde_json::json!({ key: value }));
                return Err(anyhow!("unknown key or wrong type: {value}")).with_context(context);
            }
        }
    }
    // `Rule::hit` treats no conditions as a match, so an empty rule would apply to everyone.
    ensure!(!users.is_empty(), "rule has no condition: {:?}", RedactedJson(user_cfg.clone()));
    Ok(users)
}

impl std::convert::TryFrom<Option<&serde_json::Value>> for Control {
    type Error = Error;
    #[inline]
    fn try_from(control_cfg: Option<&serde_json::Value>) -> std::result::Result<Self, Self::Error> {
        let err_msg = format!("ACL Rule config error, control config is {control_cfg:?}");
        let control = match control_cfg {
            None => Ok(Control::All),
            Some(Value::String(control)) => match control.to_lowercase().as_str() {
                "connect" => Ok(Control::Connect),
                "publish" => Ok(Control::Publish),
                "subscribe" => Ok(Control::Subscribe),
                "pubsub" => Ok(Control::Pubsub),
                "all" => Ok(Control::All),
                _ => Err(anyhow!(err_msg)),
            },
            _ => Err(anyhow!(err_msg)),
        };
        control
    }
}

impl std::convert::TryFrom<Option<&serde_json::Value>> for Topics {
    type Error = Error;
    #[inline]
    fn try_from(topics_cfg: Option<&serde_json::Value>) -> std::result::Result<Self, Self::Error> {
        let err_msg = format!("ACL Rule config error, topics config is {topics_cfg:?}");
        let mut all = false;
        let eqs = DashSet::default();
        let mut tree: TopicTree<Option<Id>> = TopicTree::default();
        let mut placeholders = Vec::new();
        let mut eq_placeholders = Vec::new();
        match topics_cfg {
            None => all = true,
            Some(Value::Array(topics)) => {
                for topic in topics.iter() {
                    match topic {
                        Value::String(topic) => {
                            if topic.contains(PH_U) || topic.contains(PH_C) {
                                placeholders.push(topic.clone());
                            } else {
                                tree.insert(&Topic::from_str(topic.as_str())?, None);
                            }
                        }
                        Value::Object(eq_map) => match eq_map.get("eq") {
                            Some(Value::String(eq)) => {
                                if eq.contains(PH_U) || eq.contains(PH_C) {
                                    eq_placeholders.push(eq.clone());
                                } else {
                                    eqs.insert(eq.clone());
                                }
                            }
                            _ => return Err(anyhow!(err_msg)),
                        },
                        _ => return Err(anyhow!(err_msg)),
                    }
                }
            }
            _ => return Err(anyhow!(err_msg)),
        }
        Ok(Topics {
            all,
            eqs: Arc::new(eqs),
            eq_placeholders,
            tree: Arc::new(RwLock::new(tree)),
            placeholders,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ip_hits(ipaddr: &str, remote: &str) -> bool {
        let users = users_try_from(&json!({ "ipaddr": ipaddr }), Access::Allow).unwrap();
        let id = Id::new(1, 1, None, Some(remote.parse().unwrap()), ClientId::from("c"), None);
        users[0].hit(&id, None, None, true).0
    }

    #[test]
    fn ipaddr_cidr() {
        assert!(ip_hits("127.0.0.1", "127.0.0.1:1883"));
        assert!(!ip_hits("127.0.0.1", "127.0.0.2:1883"));
        assert!(ip_hits("192.168.1.0/24", "192.168.1.200:1883"));
        assert!(!ip_hits("192.168.1.0/24", "192.168.2.1:1883"));
        assert!(ip_hits("0.0.0.0/0", "8.8.8.8:1883"));
        assert!(ip_hits("fd00::/64", "[fd00::abcd]:1883"));
        assert!(!ip_hits("fd00::/64", "[fd00:0:0:1::1]:1883"));
        assert!(ip_hits("10.0.0.0/8", "[::ffff:10.1.2.3]:1883"));
        assert!(!ip_hits("10.0.0.0/8", "[fd00::1]:1883"));
        for bad in ["1.2.3.4/33", "x/24", "1.2.3.4/", "localhost"] {
            assert!(users_try_from(&json!({ "ipaddr": bad }), Access::Allow).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn tree_entries_are_owned_by_connection_id() {
        use std::str::FromStr;

        let rule = Rule::try_from(&json!(["allow", "all", "pubsub", ["dev/%c/#"]])).unwrap();
        let mk = |port: u16| {
            Id::new(
                1,
                1,
                Some("127.0.0.1:1928".parse().unwrap()),
                Some(format!("127.0.0.1:{port}").parse().unwrap()),
                ClientId::from("x"),
                Some(UserName::from("u")),
            )
        };
        // Same ClientId and username, distinct connection identities.
        let a = mk(41000);
        let b = mk(41001);
        assert_ne!(a, b);

        rule.add_topic_filter("dev/x/#", a.clone()).await.unwrap();
        rule.add_topic_filter("dev/x/#", b.clone()).await.unwrap();

        let filter = Topic::from_str("dev/x/#").unwrap();
        let topic = Topic::from_str("dev/x/sensor").unwrap();
        assert!(rule.topics.covers_filter(&filter, "dev/x/#", &a).await);
        assert!(rule.topics.covers_filter(&filter, "dev/x/#", &b).await);
        assert!(rule.topics.is_match(&topic, "dev/x/sensor", &a).await);
        assert!(rule.topics.is_match(&topic, "dev/x/sensor", &b).await);

        // Removing one connection's entries leaves the other's untouched.
        rule.remove_topic("dev/x/#", &a).await.unwrap();
        assert!(!rule.topics.covers_filter(&filter, "dev/x/#", &a).await);
        assert!(rule.topics.covers_filter(&filter, "dev/x/#", &b).await);
        assert!(!rule.topics.is_match(&topic, "dev/x/sensor", &a).await);
        assert!(rule.topics.is_match(&topic, "dev/x/sensor", &b).await);

        rule.remove_topic("dev/x/#", &b).await.unwrap();
        assert!(!rule.topics.covers_filter(&filter, "dev/x/#", &b).await);
        assert!(!rule.topics.is_match(&topic, "dev/x/sensor", &b).await);

        // Static tree entries (`None`) are never removed by a connection cleanup.
        let static_rule = Rule::try_from(&json!(["allow", "all", "pubsub", ["static/#"]])).unwrap();
        let static_topic = Topic::from_str("static/keep").unwrap();
        assert!(static_rule.topics.is_match(&static_topic, "static/keep", &a).await);
        static_rule.remove_topic("static/#", &a).await.unwrap();
        assert!(static_rule.topics.is_match(&static_topic, "static/keep", &a).await);
    }

    const SECRET: &str = "s3cret";

    fn cfg() -> PluginConfig {
        serde_json::from_value(json!({
            "rules": [["allow", {"user": "u", "password": SECRET}, "connect"]]
        }))
        .unwrap()
    }

    #[test]
    fn config_debug_and_json_hide_password() {
        let cfg = cfg();
        assert!(!format!("{cfg:?}").contains(SECRET));
        assert!(!format!("{:?}", cfg.rules()).contains(SECRET));
        assert!(!cfg.to_json().unwrap().to_string().contains(SECRET));
    }

    #[test]
    fn stored_json_keeps_real_password() {
        assert_eq!(cfg().rules.1 .0[0][1]["password"], SECRET);
    }

    #[test]
    fn password_still_matches() {
        let cfg = cfg();
        let id = Id::new(1, 0, None, None, ClientId::from("c"), Some(UserName::from("u")));
        let rule = &cfg.rules()[0];
        assert!(rule.hit(&id, Some(&Password::from(SECRET)), None, true).0);
        assert!(!rule.hit(&id, Some(&Password::from("wrong")), None, true).0);
    }

    #[test]
    fn parse_errors_hide_password() {
        for rule in [json!({"password": SECRET}), json!(["allow", {"user": "u", "password": [SECRET]}])] {
            let err = format!("{:#}", PluginConfig::parse_rules(json!([rule])).unwrap_err());
            assert!(!err.contains(SECRET), "{err}");
        }
    }

    fn hit(cfg: Value, username: &str) -> bool {
        let rule = Rule::try_from(&json!(["allow", cfg])).unwrap();
        let id = Id::new(1, 0, None, None, ClientId::from("c"), Some(UserName::from(username)));
        rule.hit(&id, None, None, true).0
    }

    #[test]
    fn rule_conditions_are_whitelisted() {
        let ok = |cfg: Value| users_try_from(&cfg, Access::Allow).is_ok();
        assert!(ok(json!("all")));
        assert!(ok(json!({ "user": "a", "password": "p", "superuser": true })));
        assert!(ok(json!({ "user": "a", "clientid": "c", "ipaddr": "127.0.0.1", "protocol": 4 })));
        assert!(hit(json!({ "user": "a" }), "a"));
        assert!(!hit(json!({ "user": "a" }), "b"));

        // Each of these used to load and then match every client.
        assert!(!ok(json!({ "usre": "alice" })));
        assert!(!ok(json!({ "clientid": 123 })));
        assert!(!ok(json!({ "user": 1 })));
        assert!(!ok(json!({})));
        assert!(!ok(json!({ "password": "p" })));
        // Wrong types next to a valid condition.
        assert!(!ok(json!({ "user": "a", "superuser": "yes" })));
        assert!(!ok(json!({ "user": "a", "protocol": 260 })));
        assert!(!ok(json!({ "user": "a", "protocol": "4" })));
        assert!(!ok(json!("everyone")));
        assert!(Rule::try_from(&json!(["deny", { "usre": "alice" }, "publish", ["#"]])).is_err());
    }

    #[test]
    fn username_matchers() {
        let m = |kind: &str, v: &str| json!({ "user": { kind: v } });
        assert!(hit(m("eq", "dev"), "dev"));
        assert!(!hit(m("eq", "dev"), "dev1"));
        assert!(hit(m("prefix", "dev-"), "dev-1"));
        assert!(hit(m("prefix", "dev-"), "dev-"));
        assert!(!hit(m("prefix", "dev-"), "xdev-1"));

        let err = |cfg: Value| users_try_from(&cfg, Access::Allow).is_err();
        assert!(err(m("prefix", "")));
        assert!(err(m("postfix", "x")));
        assert!(err(m("re", "x")));
        assert!(err(json!({ "user": {} })));
        assert!(err(json!({ "user": { "eq": "a", "prefix": "a" } })));
        assert!(err(json!({ "user": { "prefix": 1 } })));
    }

    #[test]
    fn mistyped_user_is_reported_as_such() {
        let err = |cfg: Value| {
            let rules = json!({ "rules": [["allow", cfg, "connect"]] });
            serde_json::from_value::<PluginConfig>(rules).unwrap_err().to_string()
        };
        for user in [json!(1), json!(null), json!(true), json!(["a"])] {
            let err = err(json!({ "user": user, "password": SECRET, "superuser": true }));
            assert!(err.contains("'user' must be a string or a map"), "{err}");
            assert!(!err.contains(SECRET), "{err}");
        }
        let err = err(json!({ "password": SECRET }));
        assert!(err.contains("'password' and 'superuser' require 'user'"), "{err}");
    }

    #[test]
    fn prefix_with_options_and_deny() {
        let check = |rule: Value, username: &str, password: Option<&str>| {
            let id = Id::new(1, 0, None, None, ClientId::from("c"), Some(UserName::from(username)));
            let password = password.map(|p| Password::from(p.to_owned()));
            let rule = Rule::try_from(&rule).unwrap();
            let allow = matches!(rule.access, Access::Allow);
            rule.hit(&id, password.as_ref(), None, allow)
        };

        let rule = json!(["allow", { "user": { "prefix": "dev-" }, "password": "p" }]);
        assert_eq!(check(rule.clone(), "dev-1", Some("p")), (true, false));
        assert_eq!(check(rule.clone(), "dev-1", Some("wrong")), (false, false));
        assert_eq!(check(rule.clone(), "dev-1", None), (false, false));
        assert_eq!(check(rule, "ops-1", Some("p")), (false, false));

        let rule = json!(["allow", { "user": { "prefix": "dev-" }, "superuser": true }]);
        assert_eq!(check(rule.clone(), "dev-1", None), (true, true));
        assert_eq!(check(rule, "ops-1", None), (false, false));

        let rule = json!(["deny", { "user": { "prefix": "dev-" } }, "publish", ["#"]]);
        assert!(matches!(Rule::try_from(&rule).unwrap().access, Access::Deny));
        assert_eq!(check(rule.clone(), "dev-1", None), (true, false));
        assert_eq!(check(rule, "ops-1", None), (false, false));
    }
}
