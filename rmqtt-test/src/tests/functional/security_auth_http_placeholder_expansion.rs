//! External security report (2026-12), issue 4 — rmqtt-auth-http
//! `AuthHandler::replaces` double-expansion lets a client be authorized as
//! another user.
//!
//! `replaces()` substitutes `%u` first and `%A` last, re-scanning its own
//! substitutions: a client whose username is `dev1%A` is authenticated as
//! `dev1` (auth request: `%A` has no value there and collapses to "") but
//! authorized as `dev11` (SUBSCRIBE: `%A` = 1) or `dev12` (PUBLISH: `%A` =
//! 2). All placeholders must be expanded in a single pass.
//!
//! The in-test mock models the report's setup: a backend user table where
//! the `dev11` service account is allowed everything through the ACL
//! endpoint, while every other account is denied there. The cases are
//! written against the *safe* expectation, so they fail while the defect is
//! present:
//!
//! * `security_auth_http_placeholder_subscribe_escalation` — a `dev1%A`
//!   client's SUBSCRIBE must not be authorized under the `dev11` identity;
//! * `security_auth_http_placeholder_publish_escalation` — a `dev1%A`
//!   client's PUBLISH must not be authorized under the `dev12` identity;
//! * `security_auth_http_legit_service_account_control` — the real `dev11`
//!   account keeps its blanket ACL grant (mock allow-path control);
//! * `security_auth_http_plain_user_denied_control` — the plain `dev1`
//!   account is denied by the ACL endpoint (mock deny-path control).
//!
//! Fixture: `configs/security-auth-http-placeholder` (MQTT 1949; the mock's
//! ephemeral port is patched into the plugin config at runtime). Run it
//! alone with:
//!
//!     ./target/release/mqtt_harness --binary target/release/rmqttd.exe \
//!         --workspace . --suites security_audit -t security_auth_http_placeholder

use std::time::Duration;

use bytes::Bytes;
use bytestring::ByteString;

use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;

use super::security_report_common::{extract_form_field, run, spawn_broker};

const SUITE: &str = "security_audit";
const MQTT_ADDR: &str = "127.0.0.1:1949";
const MOCK_PLACEHOLDER: &str = "127.0.0.1:9099";

/// Accounts the mock's auth endpoint accepts (all are "valid logins").
const AUTH_ALLOWED: [&str; 4] = ["dev1", "dev11", "dev12", "dev1%A"];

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

/// The mock auth backend: /mqtt/auth consults the user table, /mqtt/acl
/// grants ONLY the `dev11` service account. Replies are plain-text
/// "allow"/"deny" (non-JSON content type), which the plugin maps onto
/// Permission::Allow / Permission::Deny.
async fn spawn_mock() -> anyhow::Result<(tokio::task::JoinHandle<()>, u16)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                // Read the request (headers + form body).
                let request = loop {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            let text = String::from_utf8_lossy(&buf).into_owned();
                            if let Some(header_end) = text.find("\r\n\r\n") {
                                let content_length = text
                                    .lines()
                                    .find_map(|l| {
                                        let (k, v) = l.split_once(':')?;
                                        if k.eq_ignore_ascii_case("content-length") {
                                            v.trim().parse::<usize>().ok()
                                        } else {
                                            None
                                        }
                                    })
                                    .unwrap_or(0);
                                let body_start = header_end + 4;
                                if buf.len() >= body_start + content_length {
                                    break text;
                                }
                            }
                        }
                    }
                };

                let first_line = request.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("");
                let body = request.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                let username = extract_form_field(body, "username").unwrap_or_default();
                eprintln!("[mock-auth] {first_line} body={body:?} username={username:?}");

                let decision = if path.ends_with("/mqtt/auth") {
                    if AUTH_ALLOWED.contains(&username.as_str()) {
                        "allow"
                    } else {
                        "deny"
                    }
                } else if path.ends_with("/mqtt/acl") {
                    // Only the dev11 (subscribe) and dev12 (publish) service
                    // accounts hold the blanket ACL grant; nobody else may
                    // act under their authorization.
                    if username == "dev11" || username == "dev12" {
                        "allow"
                    } else {
                        "deny"
                    }
                } else {
                    "deny"
                };

                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    decision.len(),
                    decision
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

/// Patch the mock's ephemeral port into the prepared fixture's plugin config.
///
/// Always rewrites from the pristine template: the fixture copy is memoized
/// per harness process, so a previous case's port would otherwise hide the
/// `127.0.0.1:9099` placeholder and leave the broker pointing at an already
/// aborted mock (deny_if_error would then deny every auth request).
fn patch_mock_port(port: u16) -> anyhow::Result<()> {
    let template = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("configs")
        .join("security-auth-http-placeholder")
        .join("plugins")
        .join("rmqtt-auth-http.toml");
    let pristine = std::fs::read_to_string(&template)?;
    let patched = pristine.replace(MOCK_PLACEHOLDER, &format!("127.0.0.1:{port}"));
    let plugin_cfg = crate::tests::fixture_config("security-auth-http-placeholder")
        .parent()
        .ok_or_else(|| anyhow::anyhow!("fixture config has no parent"))?
        .join("plugins")
        .join("rmqtt-auth-http.toml");
    std::fs::write(&plugin_cfg, patched)?;
    Ok(())
}

/// v5 CONNECT as `username` (any password; the mock ignores it).
async fn connect_v5(client_id: &str, username: &str) -> anyhow::Result<MqttV5Client> {
    MqttV5Client::connect_with_options(
        MQTT_ADDR,
        client_id,
        Duration::from_secs(5),
        true,
        60,
        None,
        Some(ByteString::from(username)),
        Some(Bytes::from(b"pw".to_vec())),
        None,
        None,
        None,
    )
    .await
}

/// Spawn the mock + patched fixture broker; both torn down on drop/abort.
async fn spawn_stack() -> anyhow::Result<(
    tokio::task::JoinHandle<()>,
    crate::tests::functional::cluster_session_restart::ClusterNode,
)> {
    let (mock, port) = spawn_mock().await?;
    let spawned = (|| -> anyhow::Result<_> {
        patch_mock_port(port)?;
        let config = crate::tests::fixture_config("security-auth-http-placeholder");
        spawn_broker(config, MQTT_ADDR, "security-auth-http-placeholder-node.log")
    })();
    match spawned {
        Ok(node) => Ok((mock, node)),
        Err(e) => {
            mock.abort();
            Err(e)
        }
    }
}

/// A `dev1%A` client must not be SUBSCRIBE-authorized under the `dev11`
/// identity.
pub struct SecurityAuthHttpPlaceholderSubscribeEscalationTest;

impl TestCase for SecurityAuthHttpPlaceholderSubscribeEscalationTest {
    fn name(&self) -> &str {
        "security_auth_http_placeholder_subscribe_escalation"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let (mock, mut _node) = spawn_stack().await?;
            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let mut client = connect_v5(&format!("sec-http-{uid}"), "dev1%A").await?;

                // The escalation: `dev11`'s blanket grant must not apply.
                let wildcard = v5_outcome(&client.subscribe("other/protected", QoS::AtLeastOnce).await?)?;
                let _ = client.disconnect().await;
                anyhow::Ok(wildcard)
            }
            .await;
            mock.abort();
            let wildcard = outcome?;

            if wildcard != Outcome::Refused {
                anyhow::bail!(
                    "client `dev1%A` was SUBSCRIBE-authorized as `dev11` ({wildcard:?}); the \
                     ACL request must carry the literal username, expanded in a single pass"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

/// A `dev1%A` client must not be PUBLISH-authorized under the `dev12`
/// identity (PUBACK 0x00 means the broker accepted the publish).
pub struct SecurityAuthHttpPlaceholderPublishEscalationTest;

impl TestCase for SecurityAuthHttpPlaceholderPublishEscalationTest {
    fn name(&self) -> &str {
        "security_auth_http_placeholder_publish_escalation"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let (mock, mut _node) = spawn_stack().await?;
            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let mut client = connect_v5(&format!("sec-http-{uid}"), "dev1%A").await?;

                client.publish("other/protected", b"payload", QoS::AtLeastOnce, false).await?;
                let ack = client.recv_puback_reason(Duration::from_secs(5)).await;
                let _ = client.disconnect().await;
                anyhow::Ok(ack)
            }
            .await;
            mock.abort();
            let ack = outcome?;

            match ack {
                Some((_, 0x00)) => anyhow::bail!(
                    "client `dev1%A` was PUBLISH-authorized as `dev12` (PUBACK Success); the \
                     publish ACL request must carry the literal username, expanded in a \
                     single pass"
                ),
                Some((_, reason)) if reason >= 0x80 => Ok(()), // refused: expectation
                other => anyhow::bail!("publish neither accepted nor explicitly refused: {other:?}"),
            }
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

/// Control: the real `dev11` service account keeps its blanket ACL grant.
pub struct SecurityAuthHttpLegitServiceAccountControlTest;

impl TestCase for SecurityAuthHttpLegitServiceAccountControlTest {
    fn name(&self) -> &str {
        "security_auth_http_legit_service_account_control"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let (mock, mut _node) = spawn_stack().await?;
            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let mut client = connect_v5(&format!("sec-http-{uid}"), "dev11").await?;
                let granted = v5_outcome(&client.subscribe("other/protected", QoS::AtLeastOnce).await?)?;
                let _ = client.disconnect().await;
                anyhow::Ok(granted)
            }
            .await;
            mock.abort();
            let granted = outcome?;

            if granted != Outcome::Granted {
                anyhow::bail!("control: the real `dev11` account lost its ACL grant ({granted:?})");
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

/// Control: the plain `dev1` account is denied by the ACL endpoint.
pub struct SecurityAuthHttpPlainUserDeniedControlTest;

impl TestCase for SecurityAuthHttpPlainUserDeniedControlTest {
    fn name(&self) -> &str {
        "security_auth_http_plain_user_denied_control"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let (mock, mut _node) = spawn_stack().await?;
            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let mut client = connect_v5(&format!("sec-http-{uid}"), "dev1").await?;
                let refused = v5_outcome(&client.subscribe("other/protected", QoS::AtLeastOnce).await?)?;
                let _ = client.disconnect().await;
                anyhow::Ok(refused)
            }
            .await;
            mock.abort();
            let refused = outcome?;

            if refused != Outcome::Refused {
                anyhow::bail!("control: the plain `dev1` account was not denied ({refused:?})");
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}
