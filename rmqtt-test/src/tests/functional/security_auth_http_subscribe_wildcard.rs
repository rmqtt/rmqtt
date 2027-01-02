//! External security report (2026-12), issue 3 — core `Rule::subscribe_hit`
//! (`rmqtt/src/acl.rs`) wildcard escalation and deny-rule gap on the
//! rmqtt-auth-http rule path.
//!
//! rmqtt-auth-http builds the session's `AuthInfo` from the `acl` array of
//! the JSON authentication response, and every rule is a core
//! `rmqtt::acl::Rule`. `Rule::subscribe_hit` matches the requested SUBSCRIBE
//! filter with `Topic::is_match`, i.e. like a concrete topic name:
//!
//! * a rule of `a/+` "matches" the request `a/#` (a `SingleWildcard` branch
//!   consumes the request's `MultiWildcard` level), so the subscription is
//!   granted although the rule never covers the deeper topics;
//! * a rule of `a/+/c` does NOT match the request `a/#`, so a following
//!   `allow a/#` wins and the subscription reaches topics the deny rule
//!   explicitly forbids — a deny rule must catch every request whose topic
//!   set intersects the denied set.
//!
//! #584 fixed the same escalation inside the `rmqtt-acl` plugin; the rules
//! carried in auth-http ACL responses go through the core implementation
//! and stayed vulnerable. The cases are written against the *safe*
//! expectation, so they fail while the defect is present:
//!
//! * `security_auth_http_rule_plus_does_not_grant_hash` — `a/x` is granted
//!   (positive control) but `a/#` must be refused;
//! * `security_auth_http_deny_rule_catches_unlisted_topics` — the trailing
//!   deny-all rule refuses topics the allow rule never mentions (control);
//! * `security_auth_http_deny_rule_intersects_requested_hash` — with rules
//!   `[deny a/+/c, allow a/#]`, the request `a/#` must be refused while
//!   `a/b` (outside the denied set) stays granted;
//! * `security_auth_http_allow_only_falls_back_to_acl_terminal` — with
//!   allow-only `a/+`, the uncovered `a/#` makes the carried rules abstain
//!   (`None`), the per-request `/mqtt/acl` mock answers `ignore` (no
//!   opinion), and the production-style chain terminal (`rmqtt-acl`
//!   `["deny", "all"]`) refuses it; `b/#`, explicitly allowed by the same
//!   terminal, proves the abstention was passed through, not hard-denied;
//! * `security_auth_http_resume_narrowed_rules_uses_hook_chain` — reconnect
//!   of a persistent v5 session (`clean_start = 0`, `session_expiry_interval
//!   = 60`) whose username is phased by the mock: the first `/mqtt/auth`
//!   returns the broad rule `allow subscribe a/#`, later ones the narrow
//!   `allow subscribe b/#`. The persisted `a/x` must be re-checked by the
//!   full ACL hook chain (carried rules abstain → `/mqtt/acl` `ignore` →
//!   `rmqtt-acl` `["deny", "all"]` refuses), resetting the old session
//!   (`session_present = 0`); a `wide-*` user keeps the broad rule and the
//!   resumed session (`session_present = 1`, positive control).
//!
//! Fixture: `configs/security-auth-http-sub-acl` (MQTT 1950; the mock's
//! ephemeral port is patched into the plugin config at runtime). The mock
//! answers `/mqtt/auth` with JSON `{"result": "allow", "acl": [...]}`, which
//! the plugin turns into the session's `AuthInfo` rules, and `/mqtt/acl`
//! (per-request ACL) with `{"result": "ignore"}` so the chain continues to
//! `rmqtt-acl`. Run it alone with:
//!
//!     ./target/release/mqtt_harness --binary target/release/rmqttd.exe \
//!         --workspace . --suites security_audit -t security_auth_http_rule
//!     ./target/release/mqtt_harness --binary target/release/rmqttd.exe \
//!         --workspace . --suites security_audit -t security_auth_http_deny

use std::time::Duration;

use bytes::Bytes;
use bytestring::ByteString;

use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;

use super::security_report_common::{run, spawn_broker};

const SUITE: &str = "security_audit";
const MQTT_ADDR: &str = "127.0.0.1:1950";
const MOCK_PLACEHOLDER: &str = "127.0.0.1:9099";

/// Rules: allow `a/+`, then deny every other subscribe.
fn plus_rules() -> serde_json::Value {
    serde_json::json!([
        {"permission": "allow", "action": "subscribe", "topic": "a/+"},
        {"permission": "deny", "action": "subscribe", "topic": "#"},
    ])
}

/// Rules: allow `a/+` only — no trailing `deny #` fallback.
fn plus_only_rules() -> serde_json::Value {
    serde_json::json!([{"permission": "allow", "action": "subscribe", "topic": "a/+"}])
}

/// Rules: deny the `a/<level>/c` subtree, then allow the rest of `a/#`.
fn deny_intersection_rules() -> serde_json::Value {
    serde_json::json!([
        {"permission": "deny", "action": "subscribe", "topic": "a/+/c"},
        {"permission": "allow", "action": "subscribe", "topic": "a/#"},
    ])
}

/// Outcome of one SUBSCRIBE filter, decoded from the v5 SUBACK reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Granted,
    Refused,
}

fn v5_outcome(ack: &crate::mqtt::v5::client::SubscribeAck) -> anyhow::Result<Outcome> {
    match ack.status.as_slice() {
        [rmqtt_codec::v5::SubscribeAckReason::GrantedQos0]
        | [rmqtt_codec::v5::SubscribeAckReason::GrantedQos1]
        | [rmqtt_codec::v5::SubscribeAckReason::GrantedQos2] => Ok(Outcome::Granted),
        [reason] if u8::from(*reason) >= 0x80 => Ok(Outcome::Refused),
        other => anyhow::bail!("expected exactly one SUBACK reason, got {other:?}"),
    }
}

/// Which ACL rule set the mock hands out on `/mqtt/auth`.
enum MockRules {
    /// Every login gets the same rule set.
    Fixed(serde_json::Value),
    /// Logins whose username starts with `narrow-` get `wide` on their first
    /// authentication and `narrow` on every later one (the reconnect of the
    /// same persistent session); any other username always gets `wide`.
    Phased { wide: serde_json::Value, narrow: serde_json::Value },
}

impl MockRules {
    fn rules_for(
        &self,
        username: &str,
        seen: &std::sync::Mutex<std::collections::HashMap<String, u32>>,
    ) -> serde_json::Value {
        match self {
            MockRules::Fixed(rules) => rules.clone(),
            MockRules::Phased { wide, narrow } => {
                if !username.starts_with("narrow-") {
                    return wide.clone();
                }
                let mut seen = seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let count = seen.entry(username.to_owned()).or_insert(0);
                *count += 1;
                if *count == 1 {
                    wide.clone()
                } else {
                    narrow.clone()
                }
            }
        }
    }
}

/// Extract one `application/x-www-form-urlencoded` field (`key=value&...`).
/// Fixture values are plain ASCII, so no percent-decoding is needed.
fn form_field(body: &str, key: &str) -> String {
    body.split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.to_owned())
        .unwrap_or_default()
}

/// The mock auth backend: every login is accepted and the `/mqtt/auth`
/// response carries the session's ACL rules as JSON
/// `{"result": "allow", "acl": [...]}` (the `Content-Type: application/json`
/// header makes the plugin parse the body as JSON and build `AuthInfo`).
/// The per-request `/mqtt/acl` endpoint answers `{"result": "ignore"}`
/// ("no opinion"), so an abstaining carried rule set falls through to the
/// next authentication-chain handler (`rmqtt-acl`, the chain terminal).
async fn spawn_mock(auth: MockRules) -> anyhow::Result<(tokio::task::JoinHandle<()>, u16)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let auth = std::sync::Arc::new(auth);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::<String, u32>::new()));
    let acl_body = r#"{"result":"ignore"}"#.to_owned();

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let auth = auth.clone();
            let seen = seen.clone();
            let acl_body = acl_body.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let mut request = String::new();
                loop {
                    let n = match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    request.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if let Some(header_end) = request.find("\r\n\r\n") {
                        let content_length = request
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        let body_start = header_end + 4;
                        if request.len() >= body_start + content_length {
                            break;
                        }
                    }
                }

                // The rule set rides on the authentication response; the
                // per-request ACL endpoint has no opinion ("ignore"), leaving
                // the decision to the next authentication-chain handler.
                let request_path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or_default();
                let body = if request_path.starts_with("/mqtt/acl") {
                    acl_body
                } else if request_path.starts_with("/mqtt/auth") {
                    let request_body =
                        request.split_once("\r\n\r\n").map(|(_, body)| body).unwrap_or_default();
                    let username = form_field(request_body, "username");
                    let rules = auth.rules_for(&username, &seen);
                    serde_json::json!({"result": "allow", "acl": rules}).to_string()
                } else {
                    // Readiness probe and anything else: answer with the bare
                    // allow shape, without touching the per-username counters.
                    r#"{"result":"allow"}"#.to_owned()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(response.as_bytes()).await;
            });
        }
    });

    // Readiness probe: a real HTTP exchange before the broker starts.
    {
        let addr = format!("127.0.0.1:{port}");
        let mut probe = tokio::net::TcpStream::connect(&addr).await?;
        probe.write_all(b"GET /readiness HTTP/1.1\r\nHost: probe\r\n\r\n").await?;
        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(3), probe.read(&mut buf))
            .await
            .map_err(|_| anyhow::anyhow!("mock auth server did not become ready on {addr}"))??;
        if n == 0 || !buf.starts_with(b"HTTP/1.1") {
            return Err(anyhow::anyhow!("mock auth server readiness probe failed"));
        }
    }

    Ok((handle, port))
}

/// Patch the mock's ephemeral port into the fixture's plugin config,
/// always rewriting from the pristine template (the fixture copy is
/// memoized per harness process — see the placeholder file's notes).
fn patch_mock_port(port: u16) -> anyhow::Result<()> {
    let template = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("configs")
        .join("security-auth-http-sub-acl")
        .join("plugins")
        .join("rmqtt-auth-http.toml");
    let pristine = std::fs::read_to_string(&template)?;
    let patched = pristine.replace(MOCK_PLACEHOLDER, &format!("127.0.0.1:{port}"));
    let plugin_cfg = crate::tests::fixture_config("security-auth-http-sub-acl")
        .parent()
        .ok_or_else(|| anyhow::anyhow!("fixture config has no parent"))?
        .join("plugins")
        .join("rmqtt-auth-http.toml");
    std::fs::write(&plugin_cfg, patched)?;
    Ok(())
}

/// v5 CONNECT as `acl-user` (any password; the mock accepts everyone).
async fn connect_v5(client_id: &str) -> anyhow::Result<MqttV5Client> {
    MqttV5Client::connect_with_options(
        MQTT_ADDR,
        client_id,
        Duration::from_secs(5),
        true,
        60,
        None,
        Some(ByteString::from("acl-user")),
        Some(Bytes::from(b"pw".to_vec())),
        None,
        None,
        None,
    )
    .await
}

/// Persistent v5 CONNECT (`clean_start = false`, `session_expiry_interval = 60`)
/// with an explicit username; the mock phases rules on that username.
async fn connect_v5_persistent(client_id: &str, username: &str) -> anyhow::Result<MqttV5Client> {
    MqttV5Client::connect_with_options(
        MQTT_ADDR,
        client_id,
        Duration::from_secs(5),
        false,
        60,
        None,
        Some(ByteString::from(username)),
        Some(Bytes::from(b"pw".to_vec())),
        Some(60),
        None,
        None,
    )
    .await
}

/// Spawn the mock (with the given rule set) + patched fixture broker.
async fn spawn_stack(
    auth: MockRules,
) -> anyhow::Result<(
    tokio::task::JoinHandle<()>,
    crate::tests::functional::cluster_session_restart::ClusterNode,
)> {
    let (mock, port) = spawn_mock(auth).await?;
    let spawned = (|| -> anyhow::Result<_> {
        patch_mock_port(port)?;
        let config = crate::tests::fixture_config("security-auth-http-sub-acl");
        spawn_broker(config, MQTT_ADDR, "security-auth-http-sub-acl-node.log")
    })();
    match spawned {
        Ok(node) => Ok((mock, node)),
        Err(e) => {
            mock.abort();
            Err(e)
        }
    }
}

/// A rule of `a/+` must not authorize the subscription `a/#`.
pub struct SecurityAuthHttpRulePlusDoesNotGrantHashTest;

impl TestCase for SecurityAuthHttpRulePlusDoesNotGrantHashTest {
    fn name(&self) -> &str {
        "security_auth_http_rule_plus_does_not_grant_hash"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let (mock, mut _node) = spawn_stack(MockRules::Fixed(plus_rules())).await?;
            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let mut client = connect_v5(&format!("sec-http-{uid}")).await?;

                // Positive control: a one-level filter inside the rule is granted.
                let allowed = v5_outcome(&client.subscribe("a/x", QoS::AtLeastOnce).await?)?;

                // The escalation: the request `a/#` must be refused.
                let wildcard = v5_outcome(&client.subscribe("a/#", QoS::AtLeastOnce).await?)?;
                let _ = client.disconnect().await;
                anyhow::Ok((allowed, wildcard))
            }
            .await;
            mock.abort();
            let (allowed, wildcard) = outcome?;

            if allowed != Outcome::Granted {
                anyhow::bail!("control: allowed `a/x` was refused ({allowed:?})");
            }
            if wildcard != Outcome::Refused {
                anyhow::bail!(
                    "auth-http rule `a/+` authorized the subscription `a/#` ({wildcard:?}); \
                     an allow rule must cover the whole requested filter"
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
pub struct SecurityAuthHttpDenyRuleCatchesUnlistedTopicsTest;

impl TestCase for SecurityAuthHttpDenyRuleCatchesUnlistedTopicsTest {
    fn name(&self) -> &str {
        "security_auth_http_deny_rule_catches_unlisted_topics"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let (mock, mut _node) = spawn_stack(MockRules::Fixed(plus_rules())).await?;
            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let mut client = connect_v5(&format!("sec-http-{uid}")).await?;
                let refused = v5_outcome(&client.subscribe("other/x", QoS::AtLeastOnce).await?)?;
                let _ = client.disconnect().await;
                anyhow::Ok(refused)
            }
            .await;
            mock.abort();
            let refused = outcome?;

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

/// A deny rule must catch a request whose topic set intersects the denied
/// set: with `[deny a/+/c, allow a/#]`, subscribing `a/#` would deliver
/// `a/x/c` topics the deny rule forbids, so the request must be refused.
pub struct SecurityAuthHttpDenyRuleIntersectsRequestedHashTest;

impl TestCase for SecurityAuthHttpDenyRuleIntersectsRequestedHashTest {
    fn name(&self) -> &str {
        "security_auth_http_deny_rule_intersects_requested_hash"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let (mock, mut _node) = spawn_stack(MockRules::Fixed(deny_intersection_rules())).await?;
            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let mut client = connect_v5(&format!("sec-http-{uid}")).await?;

                // Positive control: `a/b` lies outside the denied subtree.
                let allowed = v5_outcome(&client.subscribe("a/b", QoS::AtLeastOnce).await?)?;

                // The gap: the request `a/#` includes the denied `a/+/c`.
                let wildcard = v5_outcome(&client.subscribe("a/#", QoS::AtLeastOnce).await?)?;
                let _ = client.disconnect().await;
                anyhow::Ok((allowed, wildcard))
            }
            .await;
            mock.abort();
            let (allowed, wildcard) = outcome?;

            if allowed != Outcome::Granted {
                anyhow::bail!("control: `a/b` outside the denied subtree was refused ({allowed:?})");
            }
            if wildcard != Outcome::Refused {
                anyhow::bail!(
                    "auth-http deny rule `a/+/c` did not stop the subscription `a/#` \
                     ({wildcard:?}); a deny rule must reject every request whose topic \
                     set intersects the denied set"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

/// Allow-only `a/+`: the uncovered request `a/#` makes the carried rules
/// abstain (`None`), the per-request `/mqtt/acl` endpoint answers `ignore`,
/// and the production-style chain terminal (`rmqtt-acl` `["deny", "all"]`)
/// refuses it; `b/#` (explicitly allowed by the same terminal plugin) proves
/// the core did not hard-deny an uncovered request.
pub struct SecurityAuthHttpAllowOnlyFallsBackToAclTerminalTest;

impl TestCase for SecurityAuthHttpAllowOnlyFallsBackToAclTerminalTest {
    fn name(&self) -> &str {
        "security_auth_http_allow_only_falls_back_to_acl_terminal"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let (mock, mut _node) = spawn_stack(MockRules::Fixed(plus_only_rules())).await?;
            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let mut client = connect_v5(&format!("sec-http-only-{uid}")).await?;

                // Carried rules cover this request: granted before any later handler.
                let covered = v5_outcome(&client.subscribe("a/x", QoS::AtLeastOnce).await?)?;
                // The escalation: carried rules abstain; the chain terminal refuses it.
                let uncovered = v5_outcome(&client.subscribe("a/#", QoS::AtLeastOnce).await?)?;
                // Pass-through control: terminal plugin explicitly allows `b/#`.
                let terminal_allow = v5_outcome(&client.subscribe("b/#", QoS::AtLeastOnce).await?)?;
                let _ = client.disconnect().await;
                anyhow::Ok((covered, uncovered, terminal_allow))
            }
            .await;
            mock.abort();
            let (covered, uncovered, terminal_allow) = outcome?;

            if covered != Outcome::Granted {
                anyhow::bail!("control: covered `a/x` was refused ({covered:?})");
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

/// Reconnect of a persistent v5 session (`clean_start = false`,
/// `session_expiry_interval = 60`) whose username is phased by the mock: the
/// first `/mqtt/auth` returns the broad rule `allow subscribe a/#`, later
/// logins return the narrow `allow subscribe b/#`. The persisted `a/x` must be
/// re-checked by the full ACL hook chain (carried rules abstain → `/mqtt/acl`
/// `ignore` → `rmqtt-acl` `["deny", "all"]` refuses), resetting the old
/// session (`session_present = 0`). A `wide-*` user keeps the broad rule on
/// every login and the resumed session stays (`session_present = 1`, positive
/// control).
pub struct SecurityAuthHttpResumeNarrowedRulesUsesHookChainTest;

impl TestCase for SecurityAuthHttpResumeNarrowedRulesUsesHookChainTest {
    fn name(&self) -> &str {
        "security_auth_http_resume_narrowed_rules_uses_hook_chain"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let phased = MockRules::Phased {
                wide: serde_json::json!([{"permission": "allow", "action": "subscribe", "topic": "a/#"}]),
                narrow: serde_json::json!([{"permission": "allow", "action": "subscribe", "topic": "b/#"}]),
            };
            let (mock, mut _node) = spawn_stack(phased).await?;
            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();

                // Phase 1: persistent session, broad rule `allow a/#`;
                // `a/x` is granted.
                let cid = format!("http-resume-{uid}");
                let user = format!("narrow-{uid}");
                let mut c = connect_v5_persistent(&cid, &user).await?;
                let granted = v5_outcome(&c.subscribe("a/x", QoS::AtLeastOnce).await?)?;
                let _ = c.disconnect().await;

                // Phase 2: reconnect (same client id + username): `/mqtt/auth`
                // now returns the narrow rule `allow b/#`. The persisted `a/x`
                // must be re-checked by the ACL hook chain and reset.
                let mut c = connect_v5_persistent(&cid, &user).await?;
                let session_present = c.connack().session_present;
                let resubscribe = v5_outcome(&c.subscribe("a/x", QoS::AtLeastOnce).await?)?;
                let _ = c.disconnect().await;

                // Positive control: a `wide-*` user keeps the broad rule on
                // every login, so the resumed session stays.
                let keep_cid = format!("http-keep-{uid}");
                let keep_user = format!("wide-{uid}");
                let mut k = connect_v5_persistent(&keep_cid, &keep_user).await?;
                let _ = k.subscribe("a/x", QoS::AtLeastOnce).await?;
                let _ = k.disconnect().await;
                let k = connect_v5_persistent(&keep_cid, &keep_user).await?;
                let keep_present = k.connack().session_present;
                let _ = k.disconnect().await;

                anyhow::Ok((granted, session_present, resubscribe, keep_present))
            }
            .await;
            mock.abort();
            let (granted, session_present, resubscribe, keep_present) = outcome?;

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
                anyhow::bail!("control: an unchanged rule set lost a still-allowed session");
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}
