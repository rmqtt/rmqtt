//! External security report (2026-12), issue 3 — core `Rule::subscribe_hit`
//! (`rmqtt/src/acl.rs`) wildcard escalation on the JWT/auth-http rule path.
//!
//! `Rule::subscribe_hit` hands the requested SUBSCRIBE filter to
//! `Topic::is_match`, which matches it like a concrete topic name: a rule of
//! `a/+` therefore "matches" the request `a/#` (the trie lets a `SingleWildcard`
//! branch consume the request's `MultiWildcard` level). #584 fixed the same
//! escalation inside the `rmqtt-acl` plugin; the rules carried in a JWT
//! `acl` claim (and in auth-http ACL responses) go through the core
//! implementation and stayed vulnerable.
//!
//! The cases are written against the *safe* expectation, so they fail while
//! the defect is present. Most tokens carry a trailing deny-all subscribe
//! rule; the allow-only case relies on the production-style chain terminal
//! (`rmqtt-acl` `["deny", "all"]` in `plugins/rmqtt-acl.toml`, priority 10,
//! after rmqtt-auth-jwt at 50):
//!
//! * `security_jwt_rule_plus_does_not_grant_hash` — a rule of `a/+` grants
//!   `a/x` (positive control) but must NOT grant `a/#`;
//! * `security_jwt_deny_rule_catches_unlisted_topics` — the trailing deny
//!   rule refuses topics the allow rule never mentions (control);
//! * `security_jwt_rule_hash_grants_plus` — a rule written with `#` keeps
//!   allowing the narrower `+` request (positive control, both directions);
//! * `security_jwt_deny_rule_intersects_requested_hash` — with rules
//!   `[deny a/+/c, allow a/#]`, the request `a/#` must be refused while
//!   `a/b` (outside the denied set) stays granted;
//! * `security_jwt_allow_only_falls_back_to_acl_terminal` — with allow-only
//!   `a/+`, the uncovered `a/#` makes the core abstain (`None`), the
//!   terminal `rmqtt-acl` rule refuses it, and `b/#` (explicitly allowed by
//!   the terminal) proves the abstention was passed through, not hard-denied;
//! * `security_jwt_resume_narrowed_token_uses_hook_chain` — reconnect of a
//!   persistent v3 session (`clean_session = 0`) with a narrowed token: the
//!   persisted `a/x` is re-checked by the full ACL hook chain (JWT abstains →
//!   `rmqtt-acl` `["deny", "all"]` refuses), resetting the old session
//!   (`session_present = 0`), while an unchanged token keeps the session
//!   (`session_present = 1`, positive control).
//!
//! Fixture: `configs/security-jwt-sub-acl` (MQTT 1948). Run it alone with:
//!
//!     ./target/release/mqtt_harness --binary target/release/rmqttd.exe \
//!         --workspace . --suites security_audit -t security_jwt_rule

use std::time::Duration;

use bytes::Bytes;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use rmqtt_codec::v3::SubscribeReturnCode;

use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v311::MqttV311Client;

use super::security_report_common::{run, spawn_broker};

const SUITE: &str = "security_audit";
const MQTT_ADDR: &str = "127.0.0.1:1948";
/// Same secret as `configs/security-jwt-sub-acl/plugins/rmqtt-auth-jwt.toml`.
const SECRET: &[u8] = b"rmqttsecret";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Granted,
    Refused,
}

fn v311_outcome(ack: &crate::mqtt::v311::client::SubscribeAck) -> anyhow::Result<Outcome> {
    match ack.status.as_slice() {
        [SubscribeReturnCode::Success(_)] => Ok(Outcome::Granted),
        [SubscribeReturnCode::Failure] => Ok(Outcome::Refused),
        other => anyhow::bail!("expected exactly one SUBACK status, got {other:?}"),
    }
}

/// Mint an HS256 token whose `acl` claim carries the given rules (plus a
/// far-future `exp`; the fixture validates exp).
fn build_token(rules: serde_json::Value) -> String {
    let claims = serde_json::json!({
        "sub": "acl-user",
        "exp": chrono::Utc::now().timestamp() + 3600,
        "acl": rules,
    });
    encode(&Header::new(Algorithm::HS256), &claims, &EncodingKey::from_secret(SECRET))
        .expect("HS256 token encode")
}

async fn connect_with_token(client_id: &str, rules: serde_json::Value) -> anyhow::Result<MqttV311Client> {
    MqttV311Client::connect_with_options(
        MQTT_ADDR,
        client_id,
        Duration::from_secs(5),
        true,
        60,
        None,
        None,
        Some(Bytes::from(build_token(rules))),
    )
    .await
}

/// Persistent v3 CONNECT (`CleanSession = 0`) carrying the given token.
async fn connect_persistent_with_token(
    client_id: &str,
    rules: serde_json::Value,
) -> anyhow::Result<MqttV311Client> {
    MqttV311Client::connect_with_options(
        MQTT_ADDR,
        client_id,
        Duration::from_secs(5),
        false,
        60,
        None,
        None,
        Some(Bytes::from(build_token(rules))),
    )
    .await
}

/// Token rules: allow `a/+`, then deny every other subscribe.
fn plus_rules() -> serde_json::Value {
    serde_json::json!([
        {"permission": "allow", "action": "subscribe", "topic": "a/+"},
        {"permission": "deny", "action": "subscribe", "topic": "#"},
    ])
}

/// Token rules: allow `a/+` only — no trailing `deny #` fallback.
fn plus_only_rules() -> serde_json::Value {
    serde_json::json!([{"permission": "allow", "action": "subscribe", "topic": "a/+"}])
}

/// Token rules: allow `a/#`, then deny every other subscribe.
fn hash_rules() -> serde_json::Value {
    serde_json::json!([
        {"permission": "allow", "action": "subscribe", "topic": "a/#"},
        {"permission": "deny", "action": "subscribe", "topic": "#"},
    ])
}

/// Token rules: deny the `a/<level>/c` subtree, then allow the rest of `a/#`.
fn deny_intersection_rules() -> serde_json::Value {
    serde_json::json!([
        {"permission": "deny", "action": "subscribe", "topic": "a/+/c"},
        {"permission": "allow", "action": "subscribe", "topic": "a/#"},
    ])
}

fn spawn() -> anyhow::Result<crate::tests::functional::cluster_session_restart::ClusterNode> {
    let config = crate::tests::fixture_config("security-jwt-sub-acl");
    spawn_broker(config, MQTT_ADDR, "security-jwt-sub-acl-node.log")
}

/// A rule of `a/+` must not authorize the subscription `a/#`.
pub struct SecurityJwtRulePlusDoesNotGrantHashTest;

impl TestCase for SecurityJwtRulePlusDoesNotGrantHashTest {
    fn name(&self) -> &str {
        "security_jwt_rule_plus_does_not_grant_hash"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let mut _node = spawn()?;
            let uid = uuid::Uuid::new_v4().simple().to_string();
            let mut sub = connect_with_token(&format!("jwt-acl-{uid}"), plus_rules()).await?;

            // Positive control: a one-level filter inside the rule is granted.
            let allowed = v311_outcome(&sub.subscribe("a/x", QoS::AtLeastOnce).await?)?;
            if allowed != Outcome::Granted {
                anyhow::bail!("control: allowed `a/x` was refused ({allowed:?})");
            }

            // The escalation: the request `a/#` must be refused.
            let wildcard = v311_outcome(&sub.subscribe("a/#", QoS::AtLeastOnce).await?)?;
            let _ = sub.disconnect().await;

            if wildcard != Outcome::Refused {
                anyhow::bail!(
                    "JWT rule `a/+` authorized the subscription `a/#` ({wildcard:?}); an \
                     allow rule must cover the whole requested filter"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

/// The trailing deny rule refuses topics the allow rule never mentions.
pub struct SecurityJwtDenyRuleCatchesUnlistedTopicsTest;

impl TestCase for SecurityJwtDenyRuleCatchesUnlistedTopicsTest {
    fn name(&self) -> &str {
        "security_jwt_deny_rule_catches_unlisted_topics"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let mut _node = spawn()?;
            let uid = uuid::Uuid::new_v4().simple().to_string();
            let mut sub = connect_with_token(&format!("jwt-acl-{uid}"), plus_rules()).await?;

            let refused = v311_outcome(&sub.subscribe("other/x", QoS::AtLeastOnce).await?)?;
            let _ = sub.disconnect().await;

            if refused != Outcome::Refused {
                anyhow::bail!("control: the deny-all rule did not refuse `other/x` ({refused:?})");
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

/// A rule written with `#` keeps allowing the narrower `+` request.
pub struct SecurityJwtRuleHashGrantsPlusTest;

impl TestCase for SecurityJwtRuleHashGrantsPlusTest {
    fn name(&self) -> &str {
        "security_jwt_rule_hash_grants_plus"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let mut _node = spawn()?;
            let uid = uuid::Uuid::new_v4().simple().to_string();
            let mut sub = connect_with_token(&format!("jwt-acl-{uid}"), hash_rules()).await?;

            let granted = v311_outcome(&sub.subscribe("a/+", QoS::AtLeastOnce).await?)?;
            let deep = v311_outcome(&sub.subscribe("a/b/c", QoS::AtLeastOnce).await?)?;
            let _ = sub.disconnect().await;

            if granted != Outcome::Granted || deep != Outcome::Granted {
                anyhow::bail!(
                    "control: JWT rule `a/#` should grant `a/+` ({granted:?}) and `a/b/c` \
                     ({deep:?})"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

/// A deny rule must catch a request whose topic set intersects the denied
/// set: with `[deny a/+/c, allow a/#]`, subscribing `a/#` would deliver
/// `a/x/c` topics the deny rule forbids, so the request must be refused.
/// (Under the current `is_match` implementation the deny rule misses and
/// the following `allow a/#` grants the request.)
pub struct SecurityJwtDenyRuleIntersectsRequestedHashTest;

impl TestCase for SecurityJwtDenyRuleIntersectsRequestedHashTest {
    fn name(&self) -> &str {
        "security_jwt_deny_rule_intersects_requested_hash"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let mut _node = spawn()?;
            let uid = uuid::Uuid::new_v4().simple().to_string();
            let mut sub = connect_with_token(&format!("jwt-acl-{uid}"), deny_intersection_rules()).await?;

            // Positive control: `a/b` lies outside the denied subtree.
            let allowed = v311_outcome(&sub.subscribe("a/b", QoS::AtLeastOnce).await?)?;

            // The gap: the request `a/#` includes the denied `a/+/c`.
            let wildcard = v311_outcome(&sub.subscribe("a/#", QoS::AtLeastOnce).await?)?;
            let _ = sub.disconnect().await;

            if allowed != Outcome::Granted {
                anyhow::bail!("control: `a/b` outside the denied subtree was refused ({allowed:?})");
            }
            if wildcard != Outcome::Refused {
                anyhow::bail!(
                    "JWT deny rule `a/+/c` did not stop the subscription `a/#` ({wildcard:?}); \
                     a deny rule must reject every request whose topic set intersects the \
                     denied set"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

/// Allow-only `a/+`: the uncovered request `a/#` makes JWT abstain (`None`);
/// the production-style chain terminal (`rmqtt-acl` `["deny", "all"]`) then
/// refuses it, while `b/#` (explicitly allowed by the same terminal plugin)
/// proves the core did not hard-deny an uncovered request.
pub struct SecurityJwtAllowOnlyFallsBackToAclTerminalTest;

impl TestCase for SecurityJwtAllowOnlyFallsBackToAclTerminalTest {
    fn name(&self) -> &str {
        "security_jwt_allow_only_falls_back_to_acl_terminal"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let mut _node = spawn()?;
            let uid = uuid::Uuid::new_v4().simple().to_string();
            let mut sub = connect_with_token(&format!("jwt-acl-only-{uid}"), plus_only_rules()).await?;

            // JWT covers this request: granted before any later handler.
            let covered = v311_outcome(&sub.subscribe("a/x", QoS::AtLeastOnce).await?)?;
            // The escalation: JWT abstains; the chain terminal refuses it.
            let uncovered = v311_outcome(&sub.subscribe("a/#", QoS::AtLeastOnce).await?)?;
            // Pass-through control: JWT abstains, the terminal plugin explicitly allows `b/#`.
            let terminal_allow = v311_outcome(&sub.subscribe("b/#", QoS::AtLeastOnce).await?)?;
            let _ = sub.disconnect().await;

            if covered != Outcome::Granted {
                anyhow::bail!("control: allowed `a/x` was refused ({covered:?})");
            }
            if uncovered != Outcome::Refused {
                anyhow::bail!(
                    "allow-only rule `a/+` authorized the subscription `a/#` ({uncovered:?}); \
                     an allow rule must cover the whole requested filter"
                );
            }
            if terminal_allow != Outcome::Granted {
                anyhow::bail!(
                    "control: uncovered `b/#` was not passed through to the terminal allow rule \
                     ({terminal_allow:?})"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

/// Reconnect of a persistent v3 session (`clean_session = 0`) with a narrowed
/// token: the persisted `a/x` must be re-checked by the full ACL hook chain
/// (the narrowed token's `allow b/#` abstains, `rmqtt-acl` `["deny", "all"]`
/// refuses), resetting the old session (`session_present = 0`). An unchanged
/// token keeps the session (`session_present = 1`, positive control).
pub struct SecurityJwtResumeNarrowedTokenUsesHookChainTest;

impl TestCase for SecurityJwtResumeNarrowedTokenUsesHookChainTest {
    fn name(&self) -> &str {
        "security_jwt_resume_narrowed_token_uses_hook_chain"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let mut _node = spawn()?;
            let uid = uuid::Uuid::new_v4().simple().to_string();
            let broad = serde_json::json!([{"permission": "allow", "action": "subscribe", "topic": "a/#"}]);
            let narrow = serde_json::json!([{"permission": "allow", "action": "subscribe", "topic": "b/#"}]);

            // Phase 1: persistent session (clean_session = 0), `a/x` granted.
            let cid = format!("jwt-resume-{uid}");
            let mut c = connect_persistent_with_token(&cid, broad.clone()).await?;
            let granted = v311_outcome(&c.subscribe("a/x", QoS::AtLeastOnce).await?)?;
            let _ = c.disconnect().await;

            // Phase 2: narrowed token. `subscribe_acl` abstains for `a/x`
            // (`None`); the chain terminal (`rmqtt-acl` deny all) must refuse
            // it and reset the whole old session (session_present = 0).
            let mut c = connect_persistent_with_token(&cid, narrow).await?;
            let session_present = c.connack().session_present;
            let resubscribe = v311_outcome(&c.subscribe("a/x", QoS::AtLeastOnce).await?)?;
            let _ = c.disconnect().await;

            // Positive control: an unchanged token keeps the resumed session.
            let keep_cid = format!("jwt-keep-{uid}");
            let mut k = connect_persistent_with_token(&keep_cid, broad.clone()).await?;
            let _ = k.subscribe("a/x", QoS::AtLeastOnce).await?;
            let _ = k.disconnect().await;
            let k = connect_persistent_with_token(&keep_cid, broad).await?;
            let keep_present = k.connack().session_present;
            let _ = k.disconnect().await;

            if granted != Outcome::Granted {
                anyhow::bail!("phase 1: `a/x` was refused ({granted:?})");
            }
            if session_present {
                anyhow::bail!(
                    "narrowed reconnect kept the old session (session_present = 1): the persisted \
                     `a/x` was not re-checked by the ACL hook chain"
                );
            }
            if resubscribe != Outcome::Refused {
                anyhow::bail!("after reset a fresh `a/x` must be refused ({resubscribe:?})");
            }
            if !keep_present {
                anyhow::bail!("control: an unchanged token lost a still-allowed session");
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}
