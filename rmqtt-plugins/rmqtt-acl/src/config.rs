//! Configuration types for the ACL plugin.
//!
//! Defines [`PluginConfig`], [`Rule`], [`Access`], [`User`], [`Control`],
//! and [`Topics`] used to control publish/subscribe access based on client
//! identity, IP address, protocol version, and topic filters.

use std::str::FromStr;
use std::sync::Arc;

use anyhow::anyhow;
use serde::de::{self, Deserializer};
use serde::ser;
use serde::{Deserialize, Serialize};
use serde_json::{self, Value};
use tokio::sync::RwLock;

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
    rules: (Vec<Rule>, serde_json::Value),
}

impl PluginConfig {
    fn disconnect_if_pub_rejected_default() -> bool {
        true
    }

    fn priority_default() -> Priority {
        10
    }

    fn rules_default() -> (Vec<Rule>, serde_json::Value) {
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
    fn serialize_rules<S>(
        rules: &(Vec<Rule>, serde_json::Value),
        s: S,
    ) -> std::result::Result<S::Ok, S::Error>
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
    ) -> std::result::Result<(Vec<Rule>, serde_json::Value), D::Error>
    where
        D: Deserializer<'de>,
    {
        let json_rules = serde_json::Value::deserialize(deserializer)?;
        Self::parse_rules(json_rules).map_err(de::Error::custom)
    }

    /// Serializes the configuration to a JSON value.
    #[inline]
    pub fn to_json(&self) -> Result<serde_json::Value> {
        Ok(serde_json::to_value(self)?)
    }

    #[inline]
    fn parse_rules(json_rules: serde_json::Value) -> Result<(Vec<Rule>, serde_json::Value)> {
        let mut rules = Vec::new();
        if let Some(rules_cfg) = json_rules.as_array() {
            for rule_cfg in rules_cfg {
                let r = Rule::try_from(rule_cfg)?;
                rules.push(r);
            }
        }
        Ok((rules, redact(json_rules)))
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
    /// Adds a topic filter with the given client ID to this rule's topic tree.
    #[inline]
    pub async fn add_topic_filter(&self, topic_filter: &str, clientid: ClientId) -> Result<()> {
        let t = Topic::from_str(topic_filter)?;
        self.topics.tree.write().await.insert(&t, Some(clientid));
        Ok(())
    }

    /// Removes all topic entries matching the given topic string for the
    /// specified client ID.
    #[inline]
    pub async fn remove_topic(&self, topic: &str, clientid: &str) -> Result<()> {
        let mut topics = Vec::new();
        {
            let t = Topic::from_str(topic)?;
            for (topic_levels, clientids) in self.topics.tree.read().await.matches(&t).iter() {
                for cid in clientids.iter().copied().flatten() {
                    if *cid == clientid {
                        topics.push(topic_levels.to_topic());
                    }
                }
            }
        }
        let clientid = Some(ClientId::from(clientid));
        for topic in topics {
            self.topics.tree.write().await.remove(&topic, &clientid);
        }
        Ok(())
    }

    /// Adds a topic string to the exact-match set.
    #[inline]
    pub fn add_topic_to_eqs(&self, topic: String) {
        self.topics.eqs.insert(topic);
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
        let err_msg = format!("ACL Rule config error, rule config is {:?}", redact(rule_cfg.clone()));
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

/// Returns `v` with the value of every `"password"` key replaced, for logs and `get_config`.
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
    Username(UserName, Option<RedactedPassword>, Superuser),
    Clientid(ClientId),
    Ipaddr(String),
    Protocol(u8), //MQTT Protocol Ver, 3=MQTT 3.1, 4=MQTT 3.11, 5=MQTT 5.0
    All,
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
                        (name1 == name2 && password1.0 == *password2, *superuser)
                    }
                    (Some(name2), Some(_), &Some(_), false) => (name1 == name2, false),
                    (Some(name2), _, None, true) => (name1 == name2, *superuser),
                    (Some(name2), _, None, false) => (name1 == name2, false),
                    (Some(_), None, Some(_), _) => (false, false),
                    (None, _, _, _) => (false, false),
                }
            }
            User::Clientid(clientid) => (id.client_id == clientid, false),
            User::Ipaddr(ipaddr) => {
                if let Some(remote_addr) = id.remote_addr {
                    (ipaddr == remote_addr.ip().to_string().as_str(), false) //@TODO Consider using integer representation of IP addresses
                } else {
                    (false, false)
                }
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
    pub eqs: Arc<DashSet<String>>,
    pub eq_placeholders: Vec<String>,
    //"sensor/%u/ctrl", "sensor/%c/ctrl"
    pub tree: Arc<RwLock<TopicTree<Option<ClientId>>>>,
    pub placeholders: Vec<String>, //"sensor/%u/ctrl", "sensor/%c/ctrl"
}

impl Topics {
    /// Checks whether the given `topic_filter` string matches any topic in
    /// this rule, optionally scoped to a specific `client_id`.
    pub async fn is_match(&self, topic_filter: &Topic, topic_filter_str: &str, client_id: &str) -> bool {
        if self.all {
            return true;
        }

        if self.eqs.contains(topic_filter_str) {
            return true;
        }

        {
            let tree = self.tree.read().await;
            let matcheds = tree.matches(topic_filter);
            for (topic, values) in matcheds.iter() {
                log::debug!("topic: {:?}, topic_filter_str: {topic_filter_str}", topic.to_string());
                log::debug!("values: {values:?}");
                for cid in values {
                    log::debug!("cid: {cid:?}, client_id: {client_id:?}");
                    if let Some(cid) = cid {
                        if cid == client_id {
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

/// Resolves the rule password from at most one of `password`, `password_file`
/// or `password_env`. Errors name the key, path or variable, never the secret.
fn rule_password(map: &serde_json::Map<String, Value>) -> Result<Option<RedactedPassword>> {
    let mut keys =
        ["password", "password_file", "password_env"].into_iter().filter_map(|k| Some((k, map.get(k)?)));
    let Some((key, value)) = keys.next() else {
        return Ok(None);
    };
    if keys.next().is_some() {
        return Err(anyhow!("only one of password, password_file and password_env may be set"));
    }
    let value = value.as_str().ok_or_else(|| anyhow!("{key} must be a string"))?;
    let password = match key {
        "password" => value.to_owned(),
        "password_file" => {
            let mut s = std::fs::read_to_string(value)
                .map_err(|e| anyhow!("cannot read password_file \"{value}\": {e}"))?;
            // secret files usually end in a newline that is not part of the password
            if s.ends_with('\n') {
                s.pop();
                if s.ends_with('\r') {
                    s.pop();
                }
            }
            s
        }
        _ => std::env::var(value).map_err(|e| anyhow!("cannot read password_env {value:?}: {e}"))?,
    };
    Ok(Some(RedactedPassword(Password::from(password))))
}

fn users_try_from(user_cfg: &Value, access: Access) -> Result<Vec<User>> {
    let err_msg = format!("ACL Rule config error, user config is {:?}", redact(user_cfg.clone()));
    let users = match user_cfg {
        Value::String(all) => {
            if all.to_lowercase() == "all" {
                Ok(vec![User::All])
            } else {
                Err(anyhow!(err_msg))
            }
        }
        Value::Object(map) => {
            let name = map.get("user").and_then(|v| v.as_str());
            let superuser = map.get("superuser").and_then(|v| v.as_bool());
            let clientid = map.get("clientid").and_then(|v| v.as_str());
            let ipaddr = map.get("ipaddr").and_then(|v| v.as_str());
            let mqtt_protocol = map.get("protocol").and_then(|v| v.as_u64());

            let mut users = Vec::new();
            if let Some(name) = name {
                match access {
                    Access::Allow => {
                        let password = rule_password(map).map_err(|e| anyhow!("{err_msg}: {e}"))?;
                        let superuser = superuser.unwrap_or_default();
                        users.push(User::Username(UserName::from(name), password, superuser));
                    }
                    Access::Deny => {
                        users.push(User::Username(UserName::from(name), None, false));
                    }
                }
            }

            if let Some(clientid) = clientid {
                users.push(User::Clientid(ClientId::from(clientid)));
            }

            if let Some(ipaddr) = ipaddr {
                users.push(User::Ipaddr(String::from(ipaddr)));
            }

            if let Some(mqtt_protocol) = mqtt_protocol {
                users.push(User::Protocol(mqtt_protocol as u8));
            }
            Ok(users)
        }
        _ => Err(anyhow!(err_msg)),
    };
    users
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
        let mut tree = TopicTree::default();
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
            let err = PluginConfig::parse_rules(json!([rule])).unwrap_err().to_string();
            assert!(!err.contains(SECRET), "{err}");
        }
    }

    fn parse(user: Value, access: &str) -> Result<(Vec<Rule>, Value)> {
        PluginConfig::parse_rules(json!([[access, user, "connect"]]))
    }

    fn matches(rules: &[Rule], password: &str) -> bool {
        let id = Id::new(1, 0, None, None, ClientId::from("c"), Some(UserName::from("u")));
        rules[0].hit(&id, Some(&Password::from(password.to_owned())), None, true).0
    }

    fn temp_path(name: &str) -> String {
        std::env::temp_dir()
            .join(format!("rmqtt-acl-test-{}-{name}", std::process::id()))
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn password_file_strips_one_trailing_newline() {
        let path = temp_path("file");
        std::fs::write(&path, format!("{SECRET}\n")).unwrap();
        let (rules, json) = parse(json!({"user": "u", "password_file": path}), "allow").unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(matches(&rules, SECRET));
        assert!(!matches(&rules, &format!("{SECRET}\n")));
        let json = json.to_string();
        assert!(json.contains("password_file") && !json.contains(SECRET), "{json}");
    }

    #[test]
    fn password_env_is_read() {
        let var = "RMQTT_ACL_TEST_PASSWORD_ENV";
        std::env::set_var(var, SECRET);
        let (rules, _) = parse(json!({"user": "u", "password_env": var}), "allow").unwrap();
        assert!(matches(&rules, SECRET));
        assert!(!matches(&rules, "wrong"));
    }

    #[test]
    fn missing_sources_are_errors_naming_them() {
        let path = temp_path("missing");
        let err = parse(json!({"user": "u", "password_file": path}), "allow").unwrap_err().to_string();
        assert!(err.contains(&path), "{err}");
        let var = "RMQTT_ACL_TEST_PASSWORD_ENV_UNSET";
        let err = parse(json!({"user": "u", "password_env": var}), "allow").unwrap_err().to_string();
        assert!(err.contains(var), "{err}");
    }

    #[test]
    fn more_than_one_password_source_is_an_error() {
        let user = json!({"user": "u", "password": SECRET, "password_file": temp_path("both")});
        let err = parse(user, "allow").unwrap_err().to_string();
        assert!(err.contains("only one of") && !err.contains(SECRET), "{err}");
    }

    #[test]
    fn deny_rule_ignores_password_file() {
        assert!(parse(json!({"user": "u", "password_file": temp_path("deny")}), "deny").is_ok());
    }
}
