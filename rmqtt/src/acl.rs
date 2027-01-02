//! MQTT Access Control List (ACL) Implementation
//!
//! This module provides granular authorization controls for MQTT operations, implementing:
//! - Dynamic topic composition with client-specific placeholders
//! - Rule-based permission evaluation for PUBLISH/SUBSCRIBE operations
//! - Hierarchical authorization checks with superuser privileges
//! - Serde-compatible configuration parsing for ACL rules
//!
//! ## Core Components
//! 1. ​**​AuthInfo​**​: Container for client authentication state including:
//!    - Superuser flag bypassing ACL checks
//!    - Expiring credentials with timestamp validation
//!    - Rule collection for granular access control
//!
//! 2. ​**​Rule Engine​**​: Evaluates operations against configured rules with:
//!    - Topic pattern matching (exact/wildcard)
//!    - QoS level filtering
//!    - Retention flag validation
//!    - Protocol-aware placeholder substitution (client ID, username, etc.)
//!
//! 3. ​**​Permission Model​**​:
//!    - Allow/Deny decision hierarchy
//!    - Action-specific controls (Publish/Subscribe/All)
//!    - Asynchronous evaluation pipeline
//!
//! ## Design Highlights
//! - Uses Rust's ownership system for memory-safe credential handling
//! - Tokio-based async evaluation for high-throughput scenarios
//! - Zero-copy deserialization of ACL rules via Serde integration
//! - Compile-time validated topic pattern parsing
//!

use std::borrow::Cow;
use std::str::FromStr;
use std::time::Duration;

use anyhow::anyhow;
use serde::{Deserialize, Serialize};
use serde_json;

use crate::codec::types::Publish;
use crate::codec::v5::SubscribeAckReason;
use crate::hook::{Hook, HookResult, ReturnType};
use crate::net::{Error, Result};
use crate::types::{ConnectInfo, PublishAclResult, QoS, Subscribe, SubscribeAclResult, Subscriptions};
use crate::utils::timestamp;

/// Placeholder variables for dynamic topic composition
pub const PLACEHOLDER_USERNAME: &str = "${username}";
pub const PLACEHOLDER_CLIENTID: &str = "${clientid}";
pub const PLACEHOLDER_IPADDR: &str = "${ipaddr}";
pub const PLACEHOLDER_PROTOCOL: &str = "${protocol}";

/// Represents user authentication and authorization information
/// # Example
/// ```
/// use rmqtt::acl::AuthInfo;
/// let auth = AuthInfo {
///     superuser: true,
///     expire_at: None,
///     rules: vec![]
/// };
/// ```
#[derive(Debug, Clone)]
pub struct AuthInfo {
    /// Indicates administrator privileges
    pub superuser: bool,
    /// Optional authentication expiration time
    pub expire_at: Option<Duration>,
    /// Collection of access control rules
    pub rules: Vec<Rule>,
}

impl AuthInfo {
    /// Checks if authentication has expired
    #[inline]
    pub fn is_expired(&self) -> bool {
        self.expire_at.map(|exp| exp < timestamp()).unwrap_or_default()
    }

    /// Evaluates subscription access against ACL rules.
    ///
    /// Returns `Some(Allow)` only when an allow rule covers the whole requested
    /// filter, and `Some(Deny)` when a deny rule intersects it. Anything else
    /// returns `None`: the rule set has no opinion and later authentication-chain
    /// handlers (including the `rmqtt-acl` plugin with its `["deny", "all"]`
    /// terminal rule in production) decide.
    ///
    /// # Arguments
    /// * `subscribe` - Subscription request to validate
    #[inline]
    pub async fn subscribe_acl(&self, subscribe: &Subscribe) -> Option<ReturnType> {
        if self.superuser {
            return Some((
                false,
                Some(HookResult::SubscribeAclResult(SubscribeAclResult::new_success(
                    subscribe.opts.qos(),
                    None,
                ))),
            ));
        }

        // A filter that cannot be parsed cannot be checked against any rule: fail
        // closed instead of returning `None` (which callers treat as "no opinion").
        let Ok(requested) = crate::topic::Topic::from_str(&subscribe.topic_filter) else {
            log::debug!("subscribe ACL rejected unparsable topic filter {:?}", subscribe.topic_filter);
            return Some((
                false,
                Some(HookResult::SubscribeAclResult(SubscribeAclResult::new_failure(
                    SubscribeAckReason::NotAuthorized,
                ))),
            ));
        };

        for rule in &self.rules {
            match rule.permission {
                Permission::Deny => {
                    if rule.subscribe_deny_hit(subscribe, &requested) {
                        return Some((
                            false,
                            Some(HookResult::SubscribeAclResult(SubscribeAclResult::new_failure(
                                SubscribeAckReason::NotAuthorized,
                            ))),
                        ));
                    }
                }
                Permission::Allow => {
                    if rule.subscribe_allow_hit(subscribe, &requested) {
                        return Some((
                            false,
                            Some(HookResult::SubscribeAclResult(SubscribeAclResult::new_success(
                                subscribe.opts.qos(),
                                None,
                            ))),
                        ));
                    }
                }
            }
        }
        None
    }

    /// Validates publish authorization against ACL rules
    /// # Arguments
    /// * `publish` - Publish request to validate
    /// * `disconnect_if_pub_rejected` - Flag for connection termination on denial
    #[inline]
    pub async fn publish_acl(
        &self,
        publish: &Publish,
        disconnect_if_pub_rejected: bool,
    ) -> Option<ReturnType> {
        if self.superuser {
            return Some((false, Some(HookResult::PublishAclResult(PublishAclResult::allow()))));
        }

        for rule in &self.rules {
            return match rule.permission {
                Permission::Allow => {
                    if rule.publish_allow_hit(publish).await {
                        Some((false, Some(HookResult::PublishAclResult(PublishAclResult::allow()))))
                    } else {
                        continue;
                    }
                }
                Permission::Deny => {
                    if rule.publish_deny_hit(publish).await {
                        Some((
                            false,
                            Some(HookResult::PublishAclResult(PublishAclResult::rejected(
                                disconnect_if_pub_rejected,
                                None,
                            ))),
                        ))
                    } else {
                        continue;
                    }
                }
            };
        }
        None
    }
}

/// D4-C (#558): re-check the persisted subscriptions of an offline session
/// through the `ClientSubscribeCheckAcl` hook chain — the same decision path a
/// live SUBSCRIBE takes (auth-http per-request ACL, auth-jwt claim rules,
/// `rmqtt-acl` including its terminal rule, third-party handlers).
///
/// `hook` is bound to a detached probe session (`Session::new_acl_probe`)
/// carrying this CONNECT's identity, connect info, `AuthInfo` and superuser
/// flag. Returns the first rejected topic filter, or `None` when every
/// subscription is allowed or left undecided (`None`, same as a live
/// SUBSCRIBE). A single denial resets the resumed session as a whole.
pub async fn first_denied_subscription(
    hook: &dyn Hook,
    auth_info: Option<&AuthInfo>,
    subscriptions: &Subscriptions,
) -> Option<String> {
    if auth_info.is_some_and(AuthInfo::is_expired) {
        return Some("<expired auth_info>".to_owned());
    }
    for (tf, opts) in subscriptions {
        let sub = Subscribe { topic_filter: tf.clone(), opts: opts.clone() };
        if let Some(result) = hook.client_subscribe_check_acl(&sub).await {
            if result.failure() {
                return Some(tf.to_string());
            }
        }
    }
    None
}

/// Defines an access control rule for MQTT operations
/// # Example
/// ```
/// use rmqtt::acl::{Rule, Permission, Action, Topic};
/// use rmqtt::types::{ConnectInfo, Id, QoS};
/// let rule = Rule {
///     permission: Permission::Deny,
///     action: Action::Subscribe,
///     qos: Some(vec![QoS::ExactlyOnce]),
///     retain: None,
///     topic: Topic::try_from(("events/#", &ConnectInfo::from(Id::from(1, "clientid001".into())))).unwrap()
/// };
/// ```
#[derive(Debug, Clone)]
pub struct Rule {
    /// Allow/Deny decision for matching operations
    pub permission: Permission,
    /// Type of MQTT operation this rule applies to
    pub action: Action,
    /// Optional QoS level restrictions
    pub qos: Option<Vec<QoS>>,
    /// Retention flag restriction for publish operations
    pub retain: Option<bool>,
    /// Topic pattern to match against
    pub topic: Topic,
}

impl Rule {
    /// Whether the rule's action and QoS columns apply to this subscription.
    #[inline]
    fn subscribe_gate(&self, subscribe: &Subscribe) -> bool {
        matches!(self.action, Action::Subscribe | Action::All)
            && self.qos.as_ref().map(|qos| qos.contains(&subscribe.opts.qos())).unwrap_or(true)
    }

    /// Allow side: the rule filter must cover the whole requested filter.
    #[inline]
    fn subscribe_allow_hit(&self, subscribe: &Subscribe, requested: &crate::topic::Topic) -> bool {
        self.subscribe_gate(subscribe) && self.topic.covers_filter(&subscribe.topic_filter, requested)
    }

    /// Deny side: any overlap with the requested filter denies it (fail-closed).
    #[inline]
    fn subscribe_deny_hit(&self, subscribe: &Subscribe, requested: &crate::topic::Topic) -> bool {
        self.subscribe_gate(subscribe) && self.topic.intersects_filter(&subscribe.topic_filter, requested)
    }

    /// Checks if subscription matches rule criteria
    ///
    /// Permission-dependent: an allow rule hits only when its filter covers the
    /// whole requested filter, a deny rule hits when the two filters intersect.
    /// A request filter that cannot be parsed never hits.
    /// # Returns
    /// true if subscription matches rule conditions
    #[inline]
    pub async fn subscribe_hit(&self, subscribe: &Subscribe) -> bool {
        let Ok(requested) = crate::topic::Topic::from_str(&subscribe.topic_filter) else {
            return false;
        };
        match self.permission {
            Permission::Allow => self.subscribe_allow_hit(subscribe, &requested),
            Permission::Deny => self.subscribe_deny_hit(subscribe, &requested),
        }
    }

    /// Checks if publish operation meets allow conditions
    #[inline]
    pub async fn publish_allow_hit(&self, publish: &Publish) -> bool {
        if let Some(retain) = self.retain {
            if !retain && publish.retain {
                return false;
            }
        }
        self.publish_hit(publish).await
    }

    /// Checks if publish operation meets deny conditions
    #[inline]
    pub async fn publish_deny_hit(&self, publish: &Publish) -> bool {
        if let Some(retain) = self.retain {
            if retain != publish.retain {
                return false;
            }
        }
        self.publish_hit(publish).await
    }

    /// Internal method for publish operation matching
    #[inline]
    async fn publish_hit(&self, publish: &Publish) -> bool {
        if !matches!(self.action, Action::Publish | Action::All) {
            return false;
        }

        if !self.qos.as_ref().map(|qos| qos.contains(&publish.qos)).unwrap_or(true) {
            return false;
        }

        if !self.topic.is_match(&publish.topic).await {
            return false;
        }

        true
    }
}

impl TryFrom<(&serde_json::Value, &ConnectInfo)> for Rule {
    type Error = Error;
    #[inline]
    fn try_from(
        (acl_cfg, connect_info): (&serde_json::Value, &ConnectInfo),
    ) -> std::result::Result<Self, Self::Error> {
        let err_msg = || anyhow!(format!("ACL Rule config error, rule config is {:?}", acl_cfg));

        if let Some(obj) = acl_cfg.as_object() {
            let permission = obj
                .get("permission")
                .and_then(|permi| permi.as_str().map(Permission::try_from))
                .ok_or_else(err_msg)??;
            let action = obj
                .get("action")
                .and_then(|action| action.as_str().map(Action::try_from))
                .ok_or_else(err_msg)??;
            let qos = obj
                .get("qos")
                .map(|qos| {
                    if let Some(qos) = qos.as_array() {
                        qos.iter()
                            .flat_map(|q| {
                                q.as_u64()
                                    .map(|q| QoS::try_from(q as u8).map_err(|e| anyhow!(e)))
                                    .ok_or_else(|| anyhow!("Unknown QoS"))
                            })
                            .collect::<Result<Vec<QoS>>>()
                    } else if let Some(qos) = qos.as_u64() {
                        match QoS::try_from(qos as u8) {
                            Ok(q) => Ok(vec![q]),
                            Err(e) => Err(anyhow!(e)),
                        }
                    } else {
                        Err(anyhow!("Unknown QoS"))
                    }
                })
                .transpose()?;
            let retain = obj.get("retain").and_then(|retain| retain.as_bool());
            let topic = obj
                .get("topic")
                .and_then(|topic| topic.as_str().map(|t| Topic::try_from((t, connect_info))))
                .ok_or_else(err_msg)??;

            Ok(Rule { permission, action, qos, retain, topic })
        } else {
            Err(err_msg())
        }
    }
}

/// Access control permission type
/// # Example
/// ```
/// let perm = rmqtt::acl::Permission::try_from("allow").unwrap();
/// ```
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
pub enum Permission {
    /// Grants access to matched operations
    Allow,
    /// Denies access to matched operations
    Deny,
}

impl FromStr for Permission {
    type Err = Error;
    #[inline]
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "allow" => Ok(Permission::Allow),
            "deny" => Ok(Permission::Deny),
            _ => Err(anyhow!("Unknown Permission")),
        }
    }
}

#[allow(unknown_lints, clippy::try_from_instead_of_from_str)]
impl TryFrom<&str> for Permission {
    type Error = Error;
    #[inline]
    fn try_from(s: &str) -> std::result::Result<Self, Self::Error> {
        s.parse()
    }
}

/// MQTT operation type for rule matching
/// # Example
/// ```
/// let action = rmqtt::acl::Action::try_from("publish").unwrap();
/// ```
#[derive(Debug, Clone, Copy)]
pub enum Action {
    /// Applies to both PUBLISH and SUBSCRIBE
    All,
    /// Applies only to PUBLISH operations
    Publish,
    /// Applies only to SUBSCRIBE operations
    Subscribe,
}

impl FromStr for Action {
    type Err = Error;
    #[inline]
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "all" => Ok(Action::All),
            "publish" => Ok(Action::Publish),
            "subscribe" => Ok(Action::Subscribe),
            _ => Err(anyhow!("Unknown Action")),
        }
    }
}

#[allow(unknown_lints, clippy::try_from_instead_of_from_str)]
impl TryFrom<&str> for Action {
    type Error = Error;
    #[inline]
    fn try_from(s: &str) -> std::result::Result<Self, Self::Error> {
        s.parse()
    }
}

/// Topic matching configuration
/// # Example
/// ```
/// use rmqtt::types::{ConnectInfo, Id};
/// use rmqtt::acl::Topic;
/// let topic = Topic::try_from(("eq devices/${clientid}", &ConnectInfo::from(Id::from(1, "clientid001".into())))).unwrap();
/// ```
#[derive(Debug, Clone)]
pub struct Topic {
    /// Exact match topic filter (prefixed with "eq ")
    pub eq_topic_filter: Option<String>,
    /// Wildcard pattern topic filter
    pub topic_filter: Option<crate::topic::Topic>,
}

impl Topic {
    /// Checks if topic matches stored filter
    /// # Arguments
    /// * `topic` - Topic string to match against
    #[inline]
    pub async fn is_match(&self, topic: &str) -> bool {
        if let Some(eq_topic_filter) = &self.eq_topic_filter {
            return eq_topic_filter == topic;
        }
        if let Some(topic_filter) = &self.topic_filter {
            return topic_filter.matches_str(topic);
        }
        false
    }

    /// Whether this rule topic authorizes the *whole* requested SUBSCRIBE filter.
    ///
    /// A SUBSCRIBE's topic is a filter, not a topic name: an allow rule must cover
    /// every topic name the request can match (`F ⊇ R`). `matches_str` is a
    /// topic-name matcher, so `a/+` would wrongly "match" the request `a/#`.
    ///
    /// - `eq` rule: literal string equality with the requested filter.
    /// - filter rule: filter containment ([`crate::topic::Topic::covers`]).
    /// - skipped rule (both fields `None`): matches nothing.
    fn covers_filter(&self, requested_filter: &str, requested: &crate::topic::Topic) -> bool {
        if let Some(eq_topic_filter) = &self.eq_topic_filter {
            return eq_topic_filter == requested_filter;
        }
        self.topic_filter.as_ref().is_some_and(|filter| filter.covers(requested))
    }

    /// Whether this rule topic shares at least one topic name with the requested
    /// SUBSCRIBE filter (fail-closed deny: a request that may receive a denied
    /// topic must be refused).
    ///
    /// - `eq` rule: identical request strings intersect; a concrete literal topic
    ///   name (`eq a/b`, no wildcard levels) also intersects any request whose
    ///   filter matches that topic name.
    /// - filter rule: filter intersection ([`crate::topic::Topic::intersects`]).
    /// - skipped rule: matches nothing.
    fn intersects_filter(&self, requested_filter: &str, requested: &crate::topic::Topic) -> bool {
        if let Some(eq_topic_filter) = &self.eq_topic_filter {
            if eq_topic_filter == requested_filter {
                return true;
            }
            return eq_concrete_topic(eq_topic_filter)
                .is_some_and(|eq_topic| requested.matches_name(&eq_topic));
        }
        self.topic_filter.as_ref().is_some_and(|filter| filter.intersects(requested))
    }
}

/// Parses an `eq` rule topic as a concrete topic name (no `+`/`#` levels).
///
/// `eq` keeps literal-string semantics, so only a wildcard-free value denotes a
/// single topic name that a requested filter can cover.
fn eq_concrete_topic(eq: &str) -> Option<crate::topic::Topic> {
    let topic = crate::topic::Topic::from_str(eq).ok()?;
    let concrete = topic.levels().iter().all(|level| {
        matches!(
            level,
            crate::topic::Level::Normal(_) | crate::topic::Level::Metadata(_) | crate::topic::Level::Blank
        )
    });
    concrete.then_some(topic)
}

/// Result of substituting the identity placeholders into a topic template.
enum Substituted<'a> {
    Text(Cow<'a, str>),
    /// At least one substituted value cannot be a single literal topic level
    /// (it contains `/`, `+` or `#`, or `%u` has no value at all).
    ///
    /// The rule must then match *nothing*. Widening it would grant another
    /// identity's topics, and returning an error would be worse: the
    /// `rmqtt-auth-http` / `rmqtt-auth-jwt` rule builders collect with
    /// `collect::<Result<Vec<Rule>>>()`, so one error drops the whole rule set,
    /// `auth_info` becomes `None`, and the session falls back to "no ACL
    /// result" — which allows the operation.
    NotRepresentable,
}

#[inline]
fn replaces<'a>(topic_cfg: &'a str, connect_info: &ConnectInfo) -> Substituted<'a> {
    let has_username = topic_cfg.contains(PLACEHOLDER_USERNAME);
    let has_clientid = topic_cfg.contains(PLACEHOLDER_CLIENTID);
    if !has_username && !has_clientid {
        return Substituted::Text(Cow::Borrowed(topic_cfg));
    }

    if has_clientid && !crate::topic::is_literal_topic_level(connect_info.client_id()) {
        return Substituted::NotRepresentable;
    }

    let username: &str = if has_username {
        match connect_info.username() {
            Some(name) if crate::topic::is_literal_topic_level(name) => name.as_ref(),
            _ => return Substituted::NotRepresentable,
        }
    } else {
        ""
    };

    let mut text = topic_cfg.to_owned();
    if has_clientid {
        text = text.replace(PLACEHOLDER_CLIENTID, connect_info.client_id());
    }
    if has_username {
        text = text.replace(PLACEHOLDER_USERNAME, username);
    }
    Substituted::Text(Cow::Owned(text))
}

impl TryFrom<(&str, &ConnectInfo)> for Topic {
    type Error = Error;
    #[inline]
    fn try_from((topic_cfg, connect_info): (&str, &ConnectInfo)) -> std::result::Result<Self, Self::Error> {
        let mut eq_topic_filter = None;
        let mut topic_filter = None;
        if let Some(stripped) = topic_cfg.strip_prefix("eq ") {
            match replaces(stripped, connect_info) {
                Substituted::Text(text) => eq_topic_filter = Some(text.into()),
                Substituted::NotRepresentable => {
                    log::warn!(
                        "{} ACL rule skipped, the placeholder value is not a single literal \
                         topic level: {:?}",
                        connect_info.id(),
                        topic_cfg
                    );
                    return Ok(Topic { eq_topic_filter: None, topic_filter: None });
                }
            }
        } else if !topic_cfg.is_empty() {
            match replaces(topic_cfg, connect_info) {
                Substituted::Text(text) => topic_filter = Some(crate::topic::Topic::from_str(text.as_ref())?),
                Substituted::NotRepresentable => {
                    log::warn!(
                        "{} ACL rule skipped, the placeholder value is not a single literal \
                         topic level: {:?}",
                        connect_info.id(),
                        topic_cfg
                    );
                    return Ok(Topic { eq_topic_filter: None, topic_filter: None });
                }
            }
        } else {
            return Err(anyhow!(format!("ACL Rule config error, topic config is {:?}", topic_cfg)));
        }

        Ok(Topic { eq_topic_filter, topic_filter })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytestring::ByteString;

    use crate::codec::v3::Connect as ConnectV3;
    use crate::types::{ClientId, Id, SubscriptionOptions};

    /// A `ConnectInfo` carrying the two fields a topic config can interpolate.
    /// `ConnectInfo::username()` reads the inner CONNECT packet for the v3 variant,
    /// not the `Id`, so the username has to be set there.
    fn connect_info(client_id: &str, username: Option<&str>) -> ConnectInfo {
        let conn = ConnectV3 { username: username.map(ByteString::from), ..Default::default() };
        ConnectInfo::V3(
            Id::new(0, 1883, None, None, ClientId::from(client_id.to_owned()), None),
            Box::new(conn),
        )
    }

    /// `eq` compares the rest of the string verbatim — it is not a filter, so a `+`
    /// or `#` inside it is an ordinary character.
    #[tokio::test]
    async fn eq_topic_is_a_plain_string() {
        let connect_info = connect_info("acl-eq-test", None);

        let topic = Topic::try_from(("eq a/+", &connect_info)).unwrap();
        assert!(topic.is_match("a/+").await);
        assert!(!topic.is_match("a/b").await);

        let topic = Topic::try_from(("eq $SYS/broker/version", &connect_info)).unwrap();
        assert!(topic.is_match("$SYS/broker/version").await);
        assert!(!topic.is_match("$SYS/broker/version/x").await);
    }

    /// Without `eq` the config is a topic filter, so the ordinary wildcard rules
    /// apply — including `#` answering for its parent level.
    #[tokio::test]
    async fn filter_topic_follows_the_wildcard_rules() {
        let connect_info = connect_info("acl-filter-test", None);

        let topic = Topic::try_from(("a/#", &connect_info)).unwrap();
        assert!(topic.is_match("a").await);
        assert!(topic.is_match("a/b/c").await);
        assert!(!topic.is_match("b").await);

        let topic = Topic::try_from(("a/+", &connect_info)).unwrap();
        assert!(topic.is_match("a/b").await);
        assert!(!topic.is_match("a/b/c").await);
        assert!(!topic.is_match("a").await);
    }

    /// [MQTT-4.7.2-1] on the matcher ACL rules go through: `#` does not reach a topic
    /// name that begins with `$`, while an explicit `$` filter does.
    #[tokio::test]
    async fn root_wildcard_does_not_reach_a_dollar_name() {
        let connect_info = connect_info("acl-dollar-test", None);

        let topic = Topic::try_from(("#", &connect_info)).unwrap();
        assert!(topic.is_match("a/b").await);
        assert!(!topic.is_match("$SYS/broker/version").await);

        let topic = Topic::try_from(("$SYS/#", &connect_info)).unwrap();
        assert!(topic.is_match("$SYS/broker/version").await);

        // ⚠️ Recorded deviation, so that it is visible rather than assumed: a `+`
        // that is the filter's last level is swallowed by the `break` in
        // `Topic::matches_str`, so an ACL rule written `+` also authorises a
        // `$`-topic — a fail-open. See `topic.rs`, same test name.
        let topic = Topic::try_from(("+", &connect_info)).unwrap();
        assert!(topic.is_match("$SYS").await);
    }

    /// A `$` level *below* the root is an ordinary level here as well, so an ACL rule
    /// can cover the Homie shape with a wildcard above it (GitHub issue #537).
    #[tokio::test]
    async fn dollar_level_below_the_root_is_reachable() {
        let connect_info = connect_info("acl-dollar-nested-test", None);

        let topic = Topic::try_from(("#", &connect_info)).unwrap();
        assert!(topic.is_match("homie/dev/$state").await);

        let topic = Topic::try_from(("homie/+/$state", &connect_info)).unwrap();
        assert!(topic.is_match("homie/dev/$state").await);
        assert!(!topic.is_match("homie/dev/plain").await);
    }

    /// The placeholder terms are interpolated before the filter is parsed. A
    /// value that cannot be one literal topic level resolves the rule to
    /// "match nothing" instead of widening it — and deliberately not to an
    /// error, which would drop the whole rule set in `rmqtt-auth-http`.
    #[tokio::test]
    async fn placeholders_are_interpolated_before_parsing() {
        let named = connect_info("acl-device-1", Some("barry"));

        let topic = Topic::try_from(("${clientid}/#", &named)).unwrap();
        assert!(topic.is_match("acl-device-1/a").await);
        assert!(!topic.is_match("acl-device-2/a").await);

        let topic = Topic::try_from(("${username}/#", &named)).unwrap();
        assert!(topic.is_match("barry/a").await);

        // Nothing to interpolate the term with: the filter must not resolve to
        // the Blank level `//#`, which every username-less client shares.
        let anonymous = connect_info("acl-device-2", None);
        let topic = Topic::try_from(("${username}/#", &anonymous)).unwrap();
        assert!(!topic.is_match("barry/a").await);
        assert!(!topic.is_match("/a").await);
    }

    /// A substituted value is usable only as one literal topic level. Anything
    /// else (a wildcard, a separator, or an empty `%u`) resolves the rule to
    /// "match nothing": accepting it would grant another identity's topics.
    #[tokio::test]
    async fn placeholder_values_must_be_literal_topic_levels() {
        // `+` would become a single-level wildcard under `dev/<value>/#`.
        let plus = connect_info("+", None);
        let topic = Topic::try_from(("dev/${clientid}/#", &plus)).unwrap();
        assert!(!topic.is_match("dev/alice/x").await);

        // `/` would move the rule into another client's subtree.
        let slash = connect_info("alice/secret", None);
        let topic = Topic::try_from(("dev/${clientid}/#", &slash)).unwrap();
        assert!(!topic.is_match("dev/alice/secret/x").await);

        // The username side behaves the same way.
        let slash_user = connect_info("device", Some("alice/secret"));
        let topic = Topic::try_from(("home/${username}/#", &slash_user)).unwrap();
        assert!(!topic.is_match("home/alice/secret/x").await);

        let plus_user = connect_info("device", Some("+"));
        let topic = Topic::try_from(("home/${username}/#", &plus_user)).unwrap();
        assert!(!topic.is_match("home/alice/x").await);

        // Control: an ordinary identity still resolves and matches.
        let normal = connect_info("alice", Some("barry"));
        let topic = Topic::try_from(("dev/${clientid}/${username}/#", &normal)).unwrap();
        assert!(topic.is_match("dev/alice/barry/x").await);
        assert!(!topic.is_match("dev/alice/other/x").await);
    }

    /// An empty topic config is a configuration error, and so are the permission and
    /// action keywords outside their vocabulary.
    #[test]
    fn malformed_config_is_rejected() {
        let connect_info = connect_info("acl-config-test", None);
        assert!(Topic::try_from(("", &connect_info)).is_err());

        assert!(matches!(Permission::try_from("allow").unwrap(), Permission::Allow));
        assert!(matches!(Permission::try_from("deny").unwrap(), Permission::Deny));
        assert!(Permission::try_from("maybe").is_err());

        assert!(matches!(Action::try_from("all").unwrap(), Action::All));
        assert!(matches!(Action::try_from("subscribe").unwrap(), Action::Subscribe));
        assert!(Action::try_from("read").is_err());
    }

    /// The same line through the ACL config: a level that merely *holds* a `$` is
    /// wildcarded like any other, a `$`-prefixed level is not, and a root `#` still
    /// covers everything below the root.
    #[tokio::test]
    async fn dollar_inside_a_level_is_ordinary() {
        let connect_info = connect_info("acl-dollar-inside-test", None);

        let topic = Topic::try_from(("homie/+/+", &connect_info)).unwrap();
        assert!(topic.is_match("homie/dev$/sta$te").await);
        assert!(topic.is_match("homie/d$ev/state").await);
        assert!(!topic.is_match("homie/$dev/$state").await);

        let topic = Topic::try_from(("#", &connect_info)).unwrap();
        assert!(topic.is_match("homie/$dev/$state").await);
    }

    /// A rule read from JSON carries its topic pattern into the same matcher, so a
    /// wildcard rule does not cover a `$` topic, and the action gates the decision.
    #[tokio::test]
    async fn rule_from_json_matches_through_its_topic_pattern() {
        let connect_info = connect_info("acl-rule-test", None);
        let rule = Rule::try_from((
            &serde_json::json!({"permission": "allow", "action": "subscribe", "topic": "a/#"}),
            &connect_info,
        ))
        .unwrap();

        assert!(matches!(rule.permission, Permission::Allow));
        assert!(matches!(rule.action, Action::Subscribe));

        let subscribe = Subscribe { topic_filter: "a/b".into(), opts: SubscriptionOptions::default() };
        assert!(rule.subscribe_hit(&subscribe).await);

        let subscribe = Subscribe { topic_filter: "$SYS/a".into(), opts: SubscriptionOptions::default() };
        assert!(!rule.subscribe_hit(&subscribe).await);

        // The action is part of the decision: the same topic under a publish-only
        // rule never hits a subscription.
        let rule = Rule::try_from((
            &serde_json::json!({"permission": "allow", "action": "publish", "topic": "a/#"}),
            &connect_info,
        ))
        .unwrap();
        let subscribe = Subscribe { topic_filter: "a/b".into(), opts: SubscriptionOptions::default() };
        assert!(!rule.subscribe_hit(&subscribe).await);
    }

    fn sub(filter: &str) -> Subscribe {
        Subscribe { topic_filter: filter.into(), opts: SubscriptionOptions::default() }
    }

    /// `Some(true)` = Allow, `Some(false)` = Deny, `None` = undecided (falls through).
    async fn subscribe_verdict(auth: &AuthInfo, filter: &str) -> Option<bool> {
        let subscribe = sub(filter);
        let (_, result) = auth.subscribe_acl(&subscribe).await?;
        match result {
            Some(HookResult::SubscribeAclResult(result)) => Some(result.success().is_some()),
            other => panic!("unexpected ACL result: {other:?}"),
        }
    }

    fn sub_rule(ci: &ConnectInfo, permission: Permission, action: Action, topic: &str) -> Rule {
        Rule { permission, action, qos: None, retain: None, topic: Topic::try_from((topic, ci)).unwrap() }
    }

    #[tokio::test]
    async fn allow_rule_must_cover_the_whole_requested_filter() {
        let ci = connect_info("acl-sub-cover-test", None);
        let allow = |topic: &str| AuthInfo {
            superuser: false,
            expire_at: None,
            rules: vec![sub_rule(&ci, Permission::Allow, Action::Subscribe, topic)],
        };

        // Allow-only `a/+`: `a/#` is not covered -> undecided (None), left to the chain.
        let auth = allow("a/+");
        assert_eq!(subscribe_verdict(&auth, "a/#").await, None);
        assert_eq!(subscribe_verdict(&auth, "a/b").await, Some(true));
        assert_eq!(subscribe_verdict(&auth, "a/+").await, Some(true));
        // Disjoint request: the rule set has no opinion and the chain continues.
        assert_eq!(subscribe_verdict(&auth, "b/c").await, None);

        // A later allow rule that covers the request still grants it.
        let auth = AuthInfo {
            superuser: false,
            expire_at: None,
            rules: vec![
                sub_rule(&ci, Permission::Allow, Action::Subscribe, "a/+"),
                sub_rule(&ci, Permission::Allow, Action::Subscribe, "a/#"),
            ],
        };
        assert_eq!(subscribe_verdict(&auth, "a/#").await, Some(true));

        // Rule narrower than the request: `a/b` does not cover `a/+`, so it abstains.
        assert_eq!(subscribe_verdict(&allow("a/b"), "a/+").await, None);
    }

    #[tokio::test]
    async fn deny_rule_intersects_the_requested_filter() {
        let ci = connect_info("acl-sub-deny-test", None);
        let mk = |permission, topic: &str| sub_rule(&ci, permission, Action::Subscribe, topic);
        let deny_plus = || AuthInfo {
            superuser: false,
            expire_at: None,
            rules: vec![mk(Permission::Deny, "a/+/c"), mk(Permission::Allow, "a/#")],
        };

        assert_eq!(subscribe_verdict(&deny_plus(), "a/#").await, Some(false));
        assert_eq!(subscribe_verdict(&deny_plus(), "a/b/+").await, Some(false));
        assert_eq!(subscribe_verdict(&deny_plus(), "a/b/c").await, Some(false));
        assert_eq!(subscribe_verdict(&deny_plus(), "a/b/d").await, Some(true));

        // The action gate still applies: a publish-only deny rule does not affect SUBSCRIBE.
        let auth = AuthInfo {
            superuser: false,
            expire_at: None,
            rules: vec![
                sub_rule(&ci, Permission::Deny, Action::Publish, "a/#"),
                mk(Permission::Allow, "a/#"),
            ],
        };
        assert_eq!(subscribe_verdict(&auth, "a/b").await, Some(true));
    }

    #[tokio::test]
    async fn first_matching_rule_still_decides_in_order() {
        let ci = connect_info("acl-sub-order-test", None);
        let mk = |permission, topic: &str| sub_rule(&ci, permission, Action::Subscribe, topic);

        // Allow before deny: the covering allow rule decides first (order unchanged).
        let allow_first = AuthInfo {
            superuser: false,
            expire_at: None,
            rules: vec![mk(Permission::Allow, "a/#"), mk(Permission::Deny, "a/+/c")],
        };
        assert_eq!(subscribe_verdict(&allow_first, "a/b/c").await, Some(true));

        // Deny before allow: the intersecting deny rule decides first.
        let deny_first = AuthInfo {
            superuser: false,
            expire_at: None,
            rules: vec![mk(Permission::Deny, "a/+/c"), mk(Permission::Allow, "a/#")],
        };
        assert_eq!(subscribe_verdict(&deny_first, "a/b/c").await, Some(false));
    }

    #[tokio::test]
    async fn eq_rules_keep_literal_equality_and_concrete_intersection() {
        let ci = connect_info("acl-sub-eq-test", None);
        let allow = |topic: &str| AuthInfo {
            superuser: false,
            expire_at: None,
            rules: vec![sub_rule(&ci, Permission::Allow, Action::Subscribe, topic)],
        };

        // `eq a/b` authorizes only the exact request filter string `a/b`; a broader
        // request `a/#` is not covered and is left undecided.
        assert_eq!(subscribe_verdict(&allow("eq a/b"), "a/b").await, Some(true));
        assert_eq!(subscribe_verdict(&allow("eq a/b"), "a/#").await, None);

        // `eq a/+` is a literal string, not a filter: it matches itself only.
        assert_eq!(subscribe_verdict(&allow("eq a/+"), "a/+").await, Some(true));
        assert_eq!(subscribe_verdict(&allow("eq a/+"), "a/b").await, None);

        // Deny `eq a/b` also refuses a wildcard request that may receive `a/b`.
        let deny_eq = AuthInfo {
            superuser: false,
            expire_at: None,
            rules: vec![
                sub_rule(&ci, Permission::Deny, Action::Subscribe, "eq a/b"),
                sub_rule(&ci, Permission::Allow, Action::Subscribe, "a/#"),
            ],
        };
        assert_eq!(subscribe_verdict(&deny_eq, "a/+").await, Some(false));
        assert_eq!(subscribe_verdict(&deny_eq, "a/c").await, Some(true));
    }

    #[tokio::test]
    async fn unparsable_subscribe_filter_is_denied() {
        let ci = connect_info("acl-sub-bad-filter-test", None);
        for rules in [vec![], vec![sub_rule(&ci, Permission::Allow, Action::Subscribe, "a/#")]] {
            let auth = AuthInfo { superuser: false, expire_at: None, rules };
            assert_eq!(subscribe_verdict(&auth, "a/+b").await, Some(false));
        }
    }

    #[tokio::test]
    async fn root_dollar_isolation_is_preserved() {
        let ci = connect_info("acl-sub-dollar-test", None);
        let allow_hash = AuthInfo {
            superuser: false,
            expire_at: None,
            rules: vec![sub_rule(&ci, Permission::Allow, Action::Subscribe, "#")],
        };
        // Root wildcard rules never cover or touch `$`-prefixed topics.
        assert_eq!(subscribe_verdict(&allow_hash, "$SYS/#").await, None);
        assert_eq!(subscribe_verdict(&allow_hash, "a/b").await, Some(true));

        let deny_sys = AuthInfo {
            superuser: false,
            expire_at: None,
            rules: vec![
                sub_rule(&ci, Permission::Deny, Action::Subscribe, "$SYS/#"),
                sub_rule(&ci, Permission::Allow, Action::Subscribe, "#"),
            ],
        };
        assert_eq!(subscribe_verdict(&deny_sys, "$SYS/a").await, Some(false));
        assert_eq!(subscribe_verdict(&deny_sys, "a/b").await, Some(true));
    }

    #[tokio::test]
    async fn subscribe_hit_follows_the_rule_permission() {
        let ci = connect_info("acl-sub-hit-test", None);
        let allow = sub_rule(&ci, Permission::Allow, Action::Subscribe, "a/+");
        assert!(allow.subscribe_hit(&sub("a/b")).await);
        assert!(!allow.subscribe_hit(&sub("a/#")).await);

        let deny = sub_rule(&ci, Permission::Deny, Action::Subscribe, "a/+/c");
        assert!(deny.subscribe_hit(&sub("a/#")).await);
        assert!(!deny.subscribe_hit(&sub("a/b/d")).await);
    }

    /// Scripted `Hook` double for `first_denied_subscription`: each call to
    /// `client_subscribe_check_acl` pops the next scripted reply (missing
    /// replies behave like "no handler", i.e. `None`) and records the call.
    struct FakeHook {
        replies: std::sync::Mutex<std::collections::VecDeque<Option<SubscribeAclResult>>>,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl FakeHook {
        fn new(replies: Vec<Option<SubscribeAclResult>>) -> Self {
            Self {
                replies: std::sync::Mutex::new(replies.into()),
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl Hook for FakeHook {
        async fn client_subscribe_check_acl(&self, _subscribe: &Subscribe) -> Option<SubscribeAclResult> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.replies.lock().unwrap().pop_front().unwrap_or(None)
        }

        async fn session_created(&self) {
            unimplemented!("not exercised by first_denied_subscription")
        }

        async fn client_connected(&self) {
            unimplemented!("not exercised by first_denied_subscription")
        }

        async fn client_disconnected(&self, _r: crate::types::Reason) {
            unimplemented!("not exercised by first_denied_subscription")
        }

        async fn session_terminated(&self, _r: crate::types::Reason) {
            unimplemented!("not exercised by first_denied_subscription")
        }

        async fn message_publish_check_acl(&self, _publish: &crate::types::Publish) -> PublishAclResult {
            unimplemented!("not exercised by first_denied_subscription")
        }

        async fn client_subscribe(&self, _subscribe: &Subscribe) -> Option<crate::types::TopicFilter> {
            unimplemented!("not exercised by first_denied_subscription")
        }

        async fn session_subscribed(&self, _subscribe: Subscribe) {
            unimplemented!("not exercised by first_denied_subscription")
        }

        async fn client_unsubscribe(
            &self,
            _unsubscribe: &crate::types::Unsubscribe,
        ) -> Option<crate::types::TopicFilter> {
            unimplemented!("not exercised by first_denied_subscription")
        }

        async fn session_unsubscribed(&self, _unsubscribe: crate::types::Unsubscribe) {
            unimplemented!("not exercised by first_denied_subscription")
        }

        async fn message_publish(
            &self,
            _from: crate::types::From,
            _p: &crate::types::Publish,
        ) -> Option<crate::types::Publish> {
            unimplemented!("not exercised by first_denied_subscription")
        }

        async fn message_delivered(
            &self,
            _from: crate::types::From,
            _publish: &crate::types::Publish,
        ) -> Option<crate::types::Publish> {
            unimplemented!("not exercised by first_denied_subscription")
        }

        async fn message_acked(&self, _from: crate::types::From, _publish: &crate::types::Publish) {
            unimplemented!("not exercised by first_denied_subscription")
        }

        async fn offline_message(&self, _from: crate::types::From, _publish: &crate::types::Publish) {
            unimplemented!("not exercised by first_denied_subscription")
        }

        async fn offline_inflight_messages(
            &self,
            _inflight_messages: Vec<crate::inflight::OutInflightMessage>,
        ) {
            unimplemented!("not exercised by first_denied_subscription")
        }

        async fn message_expiry_check(
            &self,
            _from: crate::types::From,
            _publish: &crate::types::Publish,
        ) -> crate::types::MessageExpiryCheckResult {
            unimplemented!("not exercised by first_denied_subscription")
        }

        async fn client_keepalive(&self, _ping: crate::types::IsPing) {
            unimplemented!("not exercised by first_denied_subscription")
        }
    }

    #[tokio::test]
    async fn first_denied_subscription_uses_hook_chain() {
        let two = vec![
            ("a/#".into(), SubscriptionOptions::default()),
            ("b/#".into(), SubscriptionOptions::default()),
        ];
        let one = vec![two[0].clone()];
        let ok = || SubscribeAclResult::new_success(sub("a/#").opts.qos(), None);
        let deny = || SubscribeAclResult::new_failure(SubscribeAckReason::NotAuthorized);

        // Chain abstains then allows, with no AuthInfo at all: the check still runs
        // on the chain and nothing is denied.
        let hook = FakeHook::new(vec![None, Some(ok())]);
        assert_eq!(first_denied_subscription(&hook, None, &two).await, None);
        assert_eq!(hook.calls(), 2);

        // First denial wins and the following subscriptions are not checked.
        let hook = FakeHook::new(vec![Some(deny()), Some(ok())]);
        assert_eq!(first_denied_subscription(&hook, None, &two).await.as_deref(), Some("a/#"));
        assert_eq!(hook.calls(), 1);

        // An expired AuthInfo is still refused before the chain runs.
        let expired = AuthInfo { superuser: false, expire_at: Some(Duration::from_secs(0)), rules: vec![] };
        let hook = FakeHook::new(vec![Some(ok())]);
        assert_eq!(
            first_denied_subscription(&hook, Some(&expired), &two).await.as_deref(),
            Some("<expired auth_info>")
        );
        assert_eq!(hook.calls(), 0);

        // No handler (`None`) is an abstention, not a denial.
        let hook = FakeHook::new(vec![None]);
        assert_eq!(first_denied_subscription(&hook, None, &one).await, None);
        assert_eq!(hook.calls(), 1);

        // A success does not short-circuit: the next subscription is still checked.
        let hook = FakeHook::new(vec![Some(ok()), Some(deny())]);
        assert_eq!(first_denied_subscription(&hook, None, &two).await.as_deref(), Some("b/#"));
        assert_eq!(hook.calls(), 2);

        // Empty subscription set: nothing is evaluated and the hook is not called.
        let empty: Subscriptions = Vec::new();
        let hook = FakeHook::new(vec![Some(deny())]);
        assert_eq!(first_denied_subscription(&hook, None, &empty).await, None);
        assert_eq!(hook.calls(), 0);
    }
}
