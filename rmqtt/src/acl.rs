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
use crate::hook::{HookResult, ReturnType};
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

    /// Evaluates subscription access against ACL rules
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
        for rule in &self.rules {
            if !rule.subscribe_hit(subscribe).await {
                continue;
            }

            return match rule.permission {
                Permission::Allow => Some((
                    false,
                    Some(HookResult::SubscribeAclResult(SubscribeAclResult::new_success(
                        subscribe.opts.qos(),
                        None,
                    ))),
                )),
                Permission::Deny => Some((
                    false,
                    Some(HookResult::SubscribeAclResult(SubscribeAclResult::new_failure(
                        SubscribeAckReason::NotAuthorized,
                    ))),
                )),
            };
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
/// against the `AuthInfo` produced by the current CONNECT.
///
/// Returns the first rejected topic filter, or `None` when every subscription
/// is allowed/undecided (`AuthInfo::subscribe_acl` → `None`), the session has
/// no subscriptions, or `auth_info` is absent (outside this scope). A single
/// denial means the resumed session must be reset as a whole.
pub async fn first_denied_subscription(
    auth_info: Option<&AuthInfo>,
    subscriptions: &Subscriptions,
) -> Option<String> {
    let auth_info = auth_info?;
    if auth_info.is_expired() {
        return Some("<expired auth_info>".to_owned());
    }
    for (tf, opts) in subscriptions {
        let sub = Subscribe { topic_filter: tf.clone(), opts: opts.clone() };
        if let Some((_, Some(HookResult::SubscribeAclResult(result)))) = auth_info.subscribe_acl(&sub).await {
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
    /// Checks if subscription matches rule criteria
    /// # Returns
    /// true if subscription matches rule conditions
    #[inline]
    pub async fn subscribe_hit(&self, subscribe: &Subscribe) -> bool {
        if !matches!(self.action, Action::Subscribe | Action::All) {
            return false;
        }

        if !self.qos.as_ref().map(|qos| qos.contains(&subscribe.opts.qos())).unwrap_or(true) {
            return false;
        }

        if !self.topic.is_match(&subscribe.topic_filter).await {
            return false;
        }

        true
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

    #[tokio::test]
    async fn first_denied_subscription_checks_auth_info_rules() {
        let ci = connect_info("resume-acl-test", None);
        let mk = |permission, topic: &str| Rule {
            permission,
            action: Action::All,
            qos: None,
            retain: None,
            topic: Topic::try_from((topic, &ci)).unwrap(),
        };
        let allowed = vec![("secret/#".into(), SubscriptionOptions::default())];
        let mixed = vec![
            ("secret/a".into(), SubscriptionOptions::default()),
            ("public/a".into(), SubscriptionOptions::default()),
        ];

        // No auth_info -> outside this check's scope (never a denial).
        assert_eq!(first_denied_subscription(None, &mixed).await, None);

        // Allow rule hits; undecided (None) is not a denial.
        let allow_only =
            AuthInfo { superuser: false, expire_at: None, rules: vec![mk(Permission::Allow, "secret/#")] };
        assert_eq!(first_denied_subscription(Some(&allow_only), &allowed).await, None);
        assert_eq!(first_denied_subscription(Some(&allow_only), &mixed).await, None);

        // Explicit deny on public/# -> reported.
        let with_deny = AuthInfo {
            superuser: false,
            expire_at: None,
            rules: vec![mk(Permission::Allow, "secret/#"), mk(Permission::Deny, "#")],
        };
        assert_eq!(first_denied_subscription(Some(&with_deny), &mixed).await.as_deref(), Some("public/a"));

        // Expired auth_info resets as well.
        let expired = AuthInfo {
            superuser: false,
            expire_at: Some(Duration::from_secs(0)),
            rules: vec![mk(Permission::Allow, "secret/#")],
        };
        assert_eq!(
            first_denied_subscription(Some(&expired), &allowed).await.as_deref(),
            Some("<expired auth_info>")
        );
    }
}
