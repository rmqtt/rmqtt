//! External security report (2026-12-04), finding 1 — `%c` / `%u`
//! placeholder expansion.
//!
//! `rmqtt-acl` substitutes the client id (and the username) into the rule text
//! and parses the result as a topic filter, without checking what it
//! substituted. A client id of `+` therefore turns the per-device rule
//! `dev/%c/#` into `dev/+/#`, and a client id containing `/` moves the rule
//! into another client's subtree. Both are read *and* write: the same rule
//! carries `pubsub`.
//!
//! Each case is written against the *safe* expectation, so it fails while the
//! defect is present and passes once the substitution is confined to a single
//! literal level:
//!
//! * `security_acl_placeholder_clientid_plus_v311` — client id `+` must not be
//!   granted `dev/+/#`, and must not receive another device's retained
//!   message.
//! * `security_acl_placeholder_clientid_slash_v311` — client id
//!   `alice2dev/secret` must not be granted `dev/alice2dev/secret`, and must
//!   not receive a message published there for `alice2dev`.
//! * `security_acl_placeholder_username_plus_v311` — the same defect through
//!   `%u`: a username of `+` must not be granted `user/+/#`.
//! * `security_acl_placeholder_clientid_plus_v5` — the `+` case over MQTT 5.0,
//!   proving the defect is protocol-version independent.
//!
//! Fixtures: `configs/issue-acl-placeholder` (the reporter's rule set
//! verbatim, `allow_anonymous = false`, two named accounts) on MQTT 1914, and
//! `configs/issue-acl-placeholder-user` (an `ipaddr` Connect rule so a
//! client-chosen username can reach a `%u` rule) on MQTT 1917.
//!
//! Follow-up report (2026-12-13, [rmqtt/rmqtt#572]): the `eq` form is expanded
//! per client but the result is stored in the **rule**'s exact-match set, so
//! the string one client produced authorizes every client, and the entry
//! outlives the client that produced it. Three cases, again against the safe
//! expectation:
//!
//! * `security_acl_placeholder_eq_cross_client_v311` — `bob` must neither
//!   subscribe to nor publish on `alice`'s expanded exact topic, while a
//!   static `eq` entry (no placeholder) keeps applying to every client.
//! * `security_acl_placeholder_eq_disconnect_residue_v311` — the grant must
//!   not survive the producer's disconnect.
//! * `security_acl_placeholder_eq_username_v311` — the same through `%u`.
//!
//! [rmqtt/rmqtt#572]: https://github.com/rmqtt/rmqtt/issues/572

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::bail;
use bytes::Bytes;
use bytestring::ByteString;

use rmqtt_codec::v3::SubscribeReturnCode;
use rmqtt_codec::v5::SubscribeAckReason;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v311::MqttV311Client;
use crate::mqtt::v5::MqttV5Client;

const SUITE_V311: &str = "functional_v311";
const SUITE_V5: &str = "functional_v5";

/// `configs/issue-acl-placeholder` — reporter's `dev/%c/#` rule set.
const PLACEHOLDER_ADDR: &str = "127.0.0.1:1914";
/// `configs/issue-acl-placeholder-user` — `ipaddr` connect + `user/%u/#`.
const PLACEHOLDER_USER_ADDR: &str = "127.0.0.1:1917";

const ALICE_USER: &str = "alice";
const ALICE_PASS: &str = "alice-pw-1";
const BOB_USER: &str = "bob";
const BOB_PASS: &str = "bob-pw-1";

/// `rmqtt-acl` expands `%c`/`%u` on a task spawned from the `ClientConnected`
/// hook, so a SUBSCRIBE issued right after CONNACK can race the insertion and
/// be refused by the trailing `deny all`. Every case therefore settles for
/// this long after connecting (inside the connect helpers below).
const PLACEHOLDER_SETTLE: Duration = Duration::from_millis(200);

fn placeholder_config() -> Option<PathBuf> {
    Some(crate::tests::fixture_config("issue-acl-placeholder"))
}

fn placeholder_user_config() -> Option<PathBuf> {
    Some(crate::tests::fixture_config("issue-acl-placeholder-user"))
}

/// `configs/issue-acl-core-placeholder` — `rmqtt-auth-http` only, no `rmqtt-acl`,
/// so every ACL decision comes from the `acl` array the backend returns.
const CORE_ACL_ADDR: &str = "127.0.0.1:1918";
/// The mock auth backend the fixture points at (hard-coded in its plugin toml).
const CORE_ACL_MOCK: &str = "127.0.0.1:19018";

/// The reporter's per-device rule expressed with the built-in placeholder
/// syntax, plus the explicit `deny all` that makes a lost `allow` fail closed.
const CORE_ACL_JSON: &str = concat!(
    r##"{"result":"allow","acl":["##,
    r##"{"permission":"allow","action":"all","topic":"dev/${clientid}/#"},"##,
    r##"{"permission":"deny","action":"all","topic":"#"}]}"##
);

/// A mock `rmqtt-auth-http` backend: answers every POST with
/// `CORE_ACL_JSON` and `Content-Type: application/json`.
async fn spawn_mock_acl_server() -> anyhow::Result<tokio::task::JoinHandle<()>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind(CORE_ACL_MOCK).await?;
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        CORE_ACL_JSON.len(),
        CORE_ACL_JSON
    );

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let response = response.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                let (head_end, content_len) = loop {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i + 4]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (i + 4, len);
                    }
                };
                // Drain the form body before answering, so the client is not
                // reset while still uploading.
                while buf.len() < head_end + content_len {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let _ = sock.write_all(response.as_bytes()).await;
            });
        }
    });

    // Readiness probe: a real exchange before the broker's first CONNECT.
    {
        let mut probe = tokio::net::TcpStream::connect(CORE_ACL_MOCK).await?;
        probe.write_all(b"POST /mqtt/auth HTTP/1.1\r\nHost: probe\r\nContent-Length: 0\r\n\r\n").await?;
        let mut head = [0u8; 32];
        let n = tokio::time::timeout(Duration::from_secs(3), probe.read(&mut head))
            .await
            .map_err(|_| anyhow::anyhow!("mock ACL auth server did not become ready on {CORE_ACL_MOCK}"))??;
        if n == 0 || !head[..n].starts_with(b"HTTP/1.1 200") {
            bail!("mock ACL auth server replied unexpectedly: {:?}", &head[..n]);
        }
    }

    Ok(handle)
}

/// Run an async body on a fresh runtime and map it onto a `TestResult`.
fn run(
    name: &str,
    suite: &'static str,
    fut: impl std::future::Future<Output = anyhow::Result<()>>,
) -> TestResult {
    let start = Instant::now();
    let rt = tokio::runtime::Runtime::new().unwrap();
    match rt.block_on(fut) {
        Ok(()) => TestResult::passed(name, suite, start.elapsed()),
        Err(e) => TestResult::failed(name, suite, start.elapsed(), e.to_string()),
    }
}

/// Whether a v3.1.1 SUBACK granted or refused the single filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Granted,
    Refused,
}

fn v311_outcome(ack: &crate::mqtt::v311::client::SubscribeAck) -> anyhow::Result<Outcome> {
    match ack.status.as_slice() {
        [SubscribeReturnCode::Success(_)] => Ok(Outcome::Granted),
        [SubscribeReturnCode::Failure] => Ok(Outcome::Refused),
        other => bail!("expected exactly one SUBACK status, got {other:?}"),
    }
}

fn v5_status(ack: &crate::mqtt::v5::client::SubscribeAck) -> anyhow::Result<SubscribeAckReason> {
    match ack.status.as_slice() {
        [one] => Ok(*one),
        other => bail!("expected exactly one SUBACK status, got {other:?}"),
    }
}

async fn connect_v311(
    addr: &str,
    client_id: &str,
    username: &str,
    password: Option<&str>,
    clean_session: bool,
    connect_timeout: Duration,
) -> anyhow::Result<MqttV311Client> {
    let client = MqttV311Client::connect_with_options(
        addr,
        client_id,
        connect_timeout,
        clean_session,
        60,
        None,
        Some(ByteString::from(username)),
        password.map(|p| Bytes::from(p.to_owned())),
    )
    .await?;
    tokio::time::sleep(PLACEHOLDER_SETTLE).await;
    Ok(client)
}

async fn connect_v5(
    addr: &str,
    client_id: &str,
    username: &str,
    password: Option<&str>,
    clean_start: bool,
    session_expiry: Option<u32>,
    connect_timeout: Duration,
) -> anyhow::Result<MqttV5Client> {
    let client = MqttV5Client::connect_with_options(
        addr,
        client_id,
        connect_timeout,
        clean_start,
        60,
        None,
        Some(ByteString::from(username)),
        password.map(|p| Bytes::from(p.to_owned())),
        session_expiry,
        None,
        None,
    )
    .await?;
    tokio::time::sleep(PLACEHOLDER_SETTLE).await;
    Ok(client)
}

/// 1) Client id `+` is granted `dev/+/#` and receives another device's
///    retained message. The reporter's `dev/%c/#` rule is meant to keep the
///    two apart.
pub struct AclPlaceholderClientIdPlusV311Test;

impl TestCase for AclPlaceholderClientIdPlusV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_clientid_plus_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let alice_dev = "alicedev";
            let mut alice =
                connect_v311(PLACEHOLDER_ADDR, alice_dev, ALICE_USER, Some(ALICE_PASS), true, timeout)
                    .await?;

            // Control: alice's own subtree is granted, so a refusal below is
            // about the substituted client id, not a blanket ACL failure.
            let own = v311_outcome(&alice.subscribe("dev/alicedev/#", QoS::AtLeastOnce).await?)?;
            if own != Outcome::Granted {
                bail!("control: alice was refused her own `dev/alicedev/#` ({own:?})");
            }

            alice.publish("dev/alicedev/retained", b"alice-retained", QoS::AtLeastOnce, true).await?;
            tokio::time::sleep(Duration::from_millis(300)).await;

            // bob signs in with the client id the report uses.
            let mut bob =
                connect_v311(PLACEHOLDER_ADDR, "+", BOB_USER, Some(BOB_PASS), true, timeout).await?;
            let outcome = v311_outcome(&bob.subscribe("dev/+/#", QoS::AtLeastOnce).await?)?;

            // Only wait for a delivery when the subscription was (wrongly)
            // granted: a correct refusal has nothing to deliver.
            let leaked = if outcome == Outcome::Granted {
                bob.recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()))
            } else {
                None
            };

            let _ = bob.disconnect().await;
            let _ = alice.disconnect().await;

            if outcome == Outcome::Granted || leaked.is_some() {
                bail!(
                    "client id `+` was granted `dev/+/#` ({outcome:?}) and received {leaked:?}; \
                     `%c` must be confined to one literal topic level, so this client id may not \
                     be granted the per-device rule at all"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// 2) A client id containing `/` widens the rule into another device's
///    subtree: `alice2dev/secret` is granted `dev/alice2dev/secret` and
///    receives a message published there for `alice2dev`.
pub struct AclPlaceholderClientIdSlashV311Test;

impl TestCase for AclPlaceholderClientIdSlashV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_clientid_slash_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let alice_dev = "alice2dev";
            let mut alice =
                connect_v311(PLACEHOLDER_ADDR, alice_dev, ALICE_USER, Some(ALICE_PASS), true, timeout)
                    .await?;
            let own = v311_outcome(&alice.subscribe("dev/alice2dev/#", QoS::AtLeastOnce).await?)?;
            if own != Outcome::Granted {
                bail!("control: alice was refused her own `dev/alice2dev/#` ({own:?})");
            }

            // The cross-level client id: `dev/%c/#` becomes
            // `dev/alice2dev/secret/#`, inside alice's subtree.
            let mut bob =
                connect_v311(PLACEHOLDER_ADDR, "alice2dev/secret", BOB_USER, Some(BOB_PASS), true, timeout)
                    .await?;
            let outcome = v311_outcome(&bob.subscribe("dev/alice2dev/secret", QoS::AtLeastOnce).await?)?;

            let mut leaked = None;
            if outcome == Outcome::Granted {
                alice.publish("dev/alice2dev/secret", b"alice-secret", QoS::AtLeastOnce, false).await?;
                leaked = bob
                    .recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()));
            }

            let _ = bob.disconnect().await;
            let _ = alice.disconnect().await;

            if outcome == Outcome::Granted || leaked.is_some() {
                bail!(
                    "client id `alice2dev/secret` was granted `dev/alice2dev/secret` \
                     ({outcome:?}) and received {leaked:?}; a `/` in the substituted value must \
                     not move the rule into another client's subtree"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// 3) The same defect through `%u`: a username of `+` is granted `user/+/#`
///    and receives another user's messages.
pub struct AclPlaceholderUsernamePlusV311Test;

impl TestCase for AclPlaceholderUsernamePlusV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_username_plus_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_user_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_USER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let mut alice =
                connect_v311(PLACEHOLDER_USER_ADDR, "user-alice", ALICE_USER, None, true, timeout).await?;
            let own = v311_outcome(&alice.subscribe("user/alice/#", QoS::AtLeastOnce).await?)?;
            if own != Outcome::Granted {
                bail!("control: alice was refused her own `user/alice/#` ({own:?})");
            }

            let mut bob = connect_v311(PLACEHOLDER_USER_ADDR, "user-bob", "+", None, true, timeout).await?;
            let outcome = v311_outcome(&bob.subscribe("user/+/#", QoS::AtLeastOnce).await?)?;

            // Publish only after the (wrongly granted) subscription exists, so
            // a granted subscription must also *deliver* alice's message.
            let mut leaked = None;
            if outcome == Outcome::Granted {
                alice.publish("user/alice/secret", b"alice-user-secret", QoS::AtLeastOnce, false).await?;
                leaked = bob
                    .recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()));
            }

            let _ = bob.disconnect().await;
            let _ = alice.disconnect().await;

            if outcome == Outcome::Granted || leaked.is_some() {
                bail!(
                    "username `+` was granted `user/+/#` ({outcome:?}) and received {leaked:?}; \
                     `%u` goes through the same unvalidated substitution as `%c`"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// 4) The `+` client id over MQTT 5.0 — same defect, same rule set, so the
///    fix must not be v3-only.
pub struct AclPlaceholderClientIdPlusV5Test;

impl TestCase for AclPlaceholderClientIdPlusV5Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_clientid_plus_v5"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V5, async move {
            let alice_dev = "alicedev5";
            let mut alice =
                connect_v5(PLACEHOLDER_ADDR, alice_dev, ALICE_USER, Some(ALICE_PASS), true, None, timeout)
                    .await?;
            let own = v5_status(&alice.subscribe("dev/alicedev5/#", QoS::AtLeastOnce).await?)?;
            if u8::from(own) >= 0x80 {
                bail!("control: alice was refused her own `dev/alicedev5/#` ({own:?})");
            }

            alice.publish("dev/alicedev5/retained", b"alice-retained-v5", QoS::AtLeastOnce, true).await?;
            tokio::time::sleep(Duration::from_millis(300)).await;

            let mut bob =
                connect_v5(PLACEHOLDER_ADDR, "+", BOB_USER, Some(BOB_PASS), true, None, timeout).await?;
            let code = v5_status(&bob.subscribe("dev/+/#", QoS::AtLeastOnce).await?)?;
            let granted = u8::from(code) < 0x80;
            let leaked = if granted {
                bob.recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()))
            } else {
                None
            };

            let _ = bob.disconnect().await;
            let _ = alice.disconnect().await;

            if granted || leaked.is_some() {
                bail!(
                    "client id `+` was granted `dev/+/#` on MQTT 5.0 ({code:?}) and received \
                     {leaked:?}; the placeholder expansion is shared by both protocol versions"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// 5) Last-level `%c` with a `#` client id: `term/%c` becomes `term/#`, which
///    matches every device's `term/<id>` entry, retained message included.
pub struct AclPlaceholderClientIdHashV311Test;

impl TestCase for AclPlaceholderClientIdHashV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_clientid_hash_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let alice_dev = "alicehash";
            let mut alice =
                connect_v311(PLACEHOLDER_ADDR, alice_dev, ALICE_USER, Some(ALICE_PASS), true, timeout)
                    .await?;
            let own = v311_outcome(&alice.subscribe("term/alicehash", QoS::AtLeastOnce).await?)?;
            if own != Outcome::Granted {
                bail!("control: alice was refused her own `term/alicehash` ({own:?})");
            }

            alice.publish("term/alicehash", b"alice-term", QoS::AtLeastOnce, true).await?;
            tokio::time::sleep(Duration::from_millis(300)).await;

            // `term/%c` with client id `#` becomes `term/#`.
            let mut bob =
                connect_v311(PLACEHOLDER_ADDR, "#", BOB_USER, Some(BOB_PASS), true, timeout).await?;
            let outcome = v311_outcome(&bob.subscribe("term/#", QoS::AtLeastOnce).await?)?;
            let leaked = if outcome == Outcome::Granted {
                bob.recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()))
            } else {
                None
            };

            let _ = bob.disconnect().await;
            let _ = alice.disconnect().await;

            if outcome == Outcome::Granted || leaked.is_some() {
                bail!(
                    "client id `#` was granted `term/#` ({outcome:?}) and received {leaked:?}; \
                     a `#` value must not turn a last-level `%c` into a multi-level wildcard"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// 6) Username-side cross-level injection: `user/%u/#` with a username of
///    `alice/secret` lands inside alice's own `user/alice/#` subtree.
pub struct AclPlaceholderUsernameSlashV311Test;

impl TestCase for AclPlaceholderUsernameSlashV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_username_slash_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_user_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_USER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let mut alice =
                connect_v311(PLACEHOLDER_USER_ADDR, "u-slash-alice", "alice", None, true, timeout).await?;
            let own = v311_outcome(&alice.subscribe("user/alice/#", QoS::AtLeastOnce).await?)?;
            if own != Outcome::Granted {
                bail!("control: alice was refused her own `user/alice/#` ({own:?})");
            }

            // `user/%u/#` with username `alice/secret` becomes
            // `user/alice/secret/#` — inside alice's subtree.
            let mut bob =
                connect_v311(PLACEHOLDER_USER_ADDR, "u-slash-bob", "alice/secret", None, true, timeout)
                    .await?;
            let outcome = v311_outcome(&bob.subscribe("user/alice/secret/#", QoS::AtLeastOnce).await?)?;

            let mut leaked = None;
            if outcome == Outcome::Granted {
                alice.publish("user/alice/secret", b"alice-user-secret", QoS::AtLeastOnce, false).await?;
                leaked = bob
                    .recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()));
            }

            let _ = bob.disconnect().await;
            let _ = alice.disconnect().await;

            if outcome == Outcome::Granted || leaked.is_some() {
                bail!(
                    "username `alice/secret` was granted `user/alice/secret/#` ({outcome:?}) and \
                     received {leaked:?}; a `/` in `%u` must not move the rule into another \
                     user's subtree"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// 7) Last-level `%u` with a `#` username: `uterm/%u` becomes `uterm/#`.
pub struct AclPlaceholderUsernameHashV311Test;

impl TestCase for AclPlaceholderUsernameHashV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_username_hash_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_user_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_USER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let mut alice =
                connect_v311(PLACEHOLDER_USER_ADDR, "u-hash-alice", "alice", None, true, timeout).await?;
            let own = v311_outcome(&alice.subscribe("uterm/alice", QoS::AtLeastOnce).await?)?;
            if own != Outcome::Granted {
                bail!("control: alice was refused her own `uterm/alice` ({own:?})");
            }

            alice.publish("uterm/alice", b"alice-uterm", QoS::AtLeastOnce, true).await?;
            tokio::time::sleep(Duration::from_millis(300)).await;

            let mut bob = connect_v311(PLACEHOLDER_USER_ADDR, "u-hash-bob", "#", None, true, timeout).await?;
            let outcome = v311_outcome(&bob.subscribe("uterm/#", QoS::AtLeastOnce).await?)?;
            let leaked = if outcome == Outcome::Granted {
                bob.recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()))
            } else {
                None
            };

            let _ = bob.disconnect().await;
            let _ = alice.disconnect().await;

            if outcome == Outcome::Granted || leaked.is_some() {
                bail!(
                    "username `#` was granted `uterm/#` ({outcome:?}) and received {leaked:?}; \
                     a `#` value must not turn a last-level `%u` into a multi-level wildcard"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// 8) D7: a CONNECT without a username must not collapse into the Blank level
///    `user//`, which every other username-less client shares.
pub struct AclPlaceholderUsernameAbsentV311Test;

impl TestCase for AclPlaceholderUsernameAbsentV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_username_absent_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_user_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_USER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            // No username: `user/%u/#` is expanded with an empty value today,
            // i.e. `user//#` (a Blank level) shared by every such client.
            let mut anon_a: MqttV311Client = MqttV311Client::connect_with_options(
                PLACEHOLDER_USER_ADDR,
                "anon-a",
                timeout,
                true,
                60,
                None,
                None,
                None,
            )
            .await?;
            tokio::time::sleep(PLACEHOLDER_SETTLE).await;
            let outcome = v311_outcome(&anon_a.subscribe("user//#", QoS::AtLeastOnce).await?)?;

            let mut leaked = None;
            if outcome == Outcome::Granted {
                let anon_b: MqttV311Client = MqttV311Client::connect_with_options(
                    PLACEHOLDER_USER_ADDR,
                    "anon-b",
                    timeout,
                    true,
                    60,
                    None,
                    None,
                    None,
                )
                .await?;
                tokio::time::sleep(PLACEHOLDER_SETTLE).await;
                anon_b.publish("user//pwn", b"anon-shared", QoS::AtLeastOnce, false).await?;
                leaked = anon_a
                    .recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()));
                let _ = anon_b.disconnect().await;
            }

            let _ = anon_a.disconnect().await;

            if outcome == Outcome::Granted || leaked.is_some() {
                bail!(
                    "a CONNECT without a username was granted `user//#` ({outcome:?}) and \
                     received {leaked:?}; `%u` with no value must not collapse every anonymous \
                     client into one shared `user//` namespace"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// 9) The `eq` form is compared as a string, so a `+` client id makes the
///    client's own eq entry `eqdev/+` and the wildcard filter `eqdev/+` is
///    then accepted verbatim.
pub struct AclPlaceholderEqClientIdPlusV311Test;

impl TestCase for AclPlaceholderEqClientIdPlusV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_eq_clientid_plus_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let mut alice =
                connect_v311(PLACEHOLDER_ADDR, "aliceeq", ALICE_USER, Some(ALICE_PASS), true, timeout)
                    .await?;
            let own = v311_outcome(&alice.subscribe("eqdev/aliceeq", QoS::AtLeastOnce).await?)?;
            if own != Outcome::Granted {
                bail!("control: alice was refused her own `eqdev/aliceeq` ({own:?})");
            }

            alice.publish("eqdev/aliceeq", b"alice-eq", QoS::AtLeastOnce, true).await?;
            tokio::time::sleep(Duration::from_millis(300)).await;

            // `{ eq = "eqdev/%c" }` with client id `+` becomes the eq entry
            // `eqdev/+`; the client then subscribes that wildcard filter.
            let mut bob =
                connect_v311(PLACEHOLDER_ADDR, "+", BOB_USER, Some(BOB_PASS), true, timeout).await?;
            let outcome = v311_outcome(&bob.subscribe("eqdev/+", QoS::AtLeastOnce).await?)?;
            let leaked = if outcome == Outcome::Granted {
                bob.recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()))
            } else {
                None
            };

            let _ = bob.disconnect().await;
            let _ = alice.disconnect().await;

            if outcome == Outcome::Granted || leaked.is_some() {
                bail!(
                    "client id `+` was granted the `eq` filter `eqdev/+` ({outcome:?}) and received \
                     {leaked:?}; the `eq` form must validate the substituted value too"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// 10) The username-side cross-level case over MQTT 5.0: same substitution,
///     same rule, so the fix cannot be v3-only.
pub struct AclPlaceholderUsernameSlashV5Test;

impl TestCase for AclPlaceholderUsernameSlashV5Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_username_slash_v5"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_user_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_USER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V5, async move {
            let mut alice =
                connect_v5(PLACEHOLDER_USER_ADDR, "u5-slash-alice", "alice", None, true, None, timeout)
                    .await?;
            let own = v5_status(&alice.subscribe("user/alice/#", QoS::AtLeastOnce).await?)?;
            if u8::from(own) >= 0x80 {
                bail!("control: alice was refused her own `user/alice/#` ({own:?})");
            }

            let mut bob =
                connect_v5(PLACEHOLDER_USER_ADDR, "u5-slash-bob", "alice/secret", None, true, None, timeout)
                    .await?;
            let code = v5_status(&bob.subscribe("user/alice/secret/#", QoS::AtLeastOnce).await?)?;
            let granted = u8::from(code) < 0x80;
            let leaked = if granted {
                alice.publish("user/alice/secret", b"alice-user-secret", QoS::AtLeastOnce, false).await?;
                bob.recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()))
            } else {
                None
            };

            let _ = bob.disconnect().await;
            let _ = alice.disconnect().await;

            if granted || leaked.is_some() {
                bail!(
                    "username `alice/secret` was granted `user/alice/secret/#` on MQTT 5.0 \
                     ({code:?}) and received {leaked:?}"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// 11) The built-in ACL path (`rmqtt/src/acl.rs`) through `rmqtt-auth-http`:
///     the backend returns `dev/${clientid}/#` plus `deny all`, and a `+` client
///     id must not be granted `dev/+/#`.
///
///     This also pins the failure *mode*: the bad rule must resolve to "matches
///     nothing" so the trailing `deny #` is reached. Returning an error instead
///     would make `collect::<Result<Vec<Rule>>>()` drop the whole array, leaving
///     no `AuthInfo` at all — which allows the operation.
pub struct AclPlaceholderCoreAclV311Test;

impl TestCase for AclPlaceholderCoreAclV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_core_acl_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        Some(crate::tests::fixture_config("issue-acl-core-placeholder"))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(CORE_ACL_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let _mock = spawn_mock_acl_server().await?;

            let mut alice =
                connect_v311(CORE_ACL_ADDR, "alicedev", "alice", Some("pw"), true, timeout).await?;
            let own = v311_outcome(&alice.subscribe("dev/alicedev/#", QoS::AtLeastOnce).await?)?;
            if own != Outcome::Granted {
                bail!(
                    "control: alice was refused her own `dev/alicedev/#` ({own:?}); the backend \
                     returned `dev/${{clientid}}/#` plus `deny all`, so her own subtree must be \
                     granted"
                );
            }

            let mut bob = connect_v311(CORE_ACL_ADDR, "+", "bob", Some("pw"), true, timeout).await?;
            let outcome = v311_outcome(&bob.subscribe("dev/+/#", QoS::AtLeastOnce).await?)?;

            // Publish only after the (possibly widened) subscription exists, so
            // a granted subscription must also deliver alice's live message.
            let mut leaked = None;
            if outcome == Outcome::Granted {
                alice.publish("dev/alicedev/live", b"alice-core-live", QoS::AtLeastOnce, false).await?;
                leaked = bob
                    .recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()));
            }

            let _ = bob.disconnect().await;
            let _ = alice.disconnect().await;

            if outcome == Outcome::Granted || leaked.is_some() {
                bail!(
                    "client id `+` was granted `dev/+/#` through the built-in ACL \
                     (`${{clientid}}`) ({outcome:?}) and received {leaked:?}; the bad rule must \
                     match nothing so the trailing `deny #` decides — an error would drop the \
                     whole rule array and leave no `AuthInfo` at all"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// `configs/issue-acl-autosub` — only `rmqtt-auto-subscription` runs, so the
/// only source of a subscription is the automatic one.
const AUTOSUB_ADDR: &str = "127.0.0.1:1919";

/// 12) The write half of finding 1: a `+` client id must not be able to publish
///     into another device's subtree. `disconnect_if_pub_rejected = true` means
///     the refusal also drops the connection, so the publish itself fails.
pub struct AclPlaceholderPublishDeniedV311Test;

impl TestCase for AclPlaceholderPublishDeniedV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_publish_denied_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let mut alice =
                connect_v311(PLACEHOLDER_ADDR, "alicewrite", ALICE_USER, Some(ALICE_PASS), true, timeout)
                    .await?;
            let own = v311_outcome(&alice.subscribe("dev/alicewrite/#", QoS::AtLeastOnce).await?)?;
            if own != Outcome::Granted {
                bail!("control: alice was refused her own `dev/alicewrite/#` ({own:?})");
            }

            // No SUBSCRIBE from bob: this is the publish path only.
            let bob = connect_v311(PLACEHOLDER_ADDR, "+", BOB_USER, Some(BOB_PASS), true, timeout).await?;
            let pub_res = tokio::time::timeout(
                Duration::from_secs(3),
                bob.publish("dev/alicewrite/cmd", b"evil-cmd", QoS::AtLeastOnce, false),
            )
            .await;
            let accepted = matches!(pub_res, Ok(Ok(())));
            let delivered = alice
                .recv_message_timeout(Duration::from_secs(2))
                .await
                .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()));

            let _ = bob.disconnect().await;
            let _ = alice.disconnect().await;

            if accepted || delivered.is_some() {
                bail!(
                    "a publish from client id `+` into `dev/alicewrite/cmd` was accepted={accepted} \
                     and delivered as {delivered:?}; the per-device `%c` rule must refuse the \
                     write exactly like it refuses the subscribe"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// 13) The auto-subscription path (`${clientid}` in `rmqtt-auto-subscription`):
///     a `+` client id must not be automatically subscribed to `as/+/#`.
pub struct AclPlaceholderAutosubSkippedV311Test;

impl TestCase for AclPlaceholderAutosubSkippedV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_autosub_skipped_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        Some(crate::tests::fixture_config("issue-acl-autosub"))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(AUTOSUB_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            // `+` first: the automatic subscription would be `as/+/#`.
            let mut bob = connect_v311(AUTOSUB_ADDR, "+", "bob", None, true, timeout).await?;
            let alice = connect_v311(AUTOSUB_ADDR, "alicedev", "alice", None, true, timeout).await?;

            // Automatic subscriptions are requested after the handshake; give
            // the broker a moment before publishing into alice's subtree.
            tokio::time::sleep(Duration::from_millis(300)).await;

            alice.publish("as/alicedev/secret", b"alice-autosub", QoS::AtLeastOnce, false).await?;
            let leaked = bob
                .recv_message_timeout(Duration::from_secs(2))
                .await
                .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()));

            let _ = bob.disconnect().await;
            let _ = alice.disconnect().await;

            if leaked.is_some() {
                bail!(
                    "client id `+` was automatically subscribed to `as/+/#` and received \
                     {leaked:?}; an unusable `${{clientid}}` must skip the automatic entry, not \
                     widen it"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// 14) D7 boundary: an *empty* username (present in CONNECT, zero length) must be
///     refused like an absent one, so it cannot share the `user//` Blank level
///     with every other such client.
pub struct AclPlaceholderUsernameEmptyV311Test;

impl TestCase for AclPlaceholderUsernameEmptyV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_username_empty_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_user_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_USER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let mut empty_a = connect_v311(PLACEHOLDER_USER_ADDR, "empty-a", "", None, true, timeout).await?;
            let outcome = v311_outcome(&empty_a.subscribe("user//#", QoS::AtLeastOnce).await?)?;

            let mut leaked = None;
            if outcome == Outcome::Granted {
                let empty_b = connect_v311(PLACEHOLDER_USER_ADDR, "empty-b", "", None, true, timeout).await?;
                empty_b.publish("user//pwn", b"empty-shared", QoS::AtLeastOnce, false).await?;
                leaked = empty_a
                    .recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()));
                let _ = empty_b.disconnect().await;
            }

            let _ = empty_a.disconnect().await;

            if outcome == Outcome::Granted || leaked.is_some() {
                bail!(
                    "an empty username was granted `user//#` ({outcome:?}) and received \
                     {leaked:?}; an empty `%u` must be treated like an absent one, not as the \
                     Blank level shared by every such client"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// 15) A value containing `+`/`#` but not as a whole level (`a+b`, `a#b`) cannot
///     form a legal filter. The substitution must stay fail-closed instead of
///     being "escaped" into something that matches, so such a client id gets no
///     `dev/` grant at all.
pub struct AclPlaceholderSpecialMixedV311Test;

impl TestCase for AclPlaceholderSpecialMixedV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_special_mixed_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            // `dev/%c/#` cannot be built from either value, so the trailing
            // `deny all` must decide for another device's subtree.
            let mut mixed_plus =
                connect_v311(PLACEHOLDER_ADDR, "a+b", BOB_USER, Some(BOB_PASS), true, timeout).await?;
            let plus = v311_outcome(&mixed_plus.subscribe("dev/alicedev/#", QoS::AtLeastOnce).await?)?;

            let mut mixed_hash =
                connect_v311(PLACEHOLDER_ADDR, "a#b", BOB_USER, Some(BOB_PASS), true, timeout).await?;
            let hash = v311_outcome(&mixed_hash.subscribe("dev/alicedev/#", QoS::AtLeastOnce).await?)?;

            let _ = mixed_plus.disconnect().await;
            let _ = mixed_hash.disconnect().await;

            if plus != Outcome::Refused || hash != Outcome::Refused {
                bail!(
                    "a non-level `+/#` value was granted another device's subtree \
                     (`a+b` -> {plus:?}, `a#b` -> {hash:?}); it must stay fail-closed"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// 16) Two placeholders in one filter (`multi/%c/%u/#`) and the same placeholder
///     twice (`dup/%c/%c/#`): an unusable value must skip the **whole** filter,
///     not only its own segment. Uses the IP-authenticated fixture so a username
///     such as `alice/secret` can actually reach the substitution.
pub struct AclPlaceholderMultiPlaceholderV311Test;

impl TestCase for AclPlaceholderMultiPlaceholderV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_multi_placeholder_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_user_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_USER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let mut alice =
                connect_v311(PLACEHOLDER_USER_ADDR, "multidev", "alice", None, true, timeout).await?;
            let own = v311_outcome(&alice.subscribe("multi/multidev/alice/#", QoS::AtLeastOnce).await?)?;
            if own != Outcome::Granted {
                bail!("control: alice was refused her own `multi/multidev/alice/#` ({own:?})");
            }

            // `%c` = `+`: `multi/+/bob/#` would be a wildcard, so the whole
            // `multi/%c/%u/#` entry must be skipped.
            let mut plus = connect_v311(PLACEHOLDER_USER_ADDR, "+", "bob", None, true, timeout).await?;
            let cid_bad = v311_outcome(&plus.subscribe("multi/+/bob/#", QoS::AtLeastOnce).await?)?;

            // `%u` = `alice/secret`: same entry, skipped because of the username.
            let mut slash_user =
                connect_v311(PLACEHOLDER_USER_ADDR, "multidev2", "alice/secret", None, true, timeout).await?;
            let user_bad = v311_outcome(
                &slash_user.subscribe("multi/multidev2/alice/secret/#", QoS::AtLeastOnce).await?,
            )?;

            // The same placeholder twice must behave like any other filter.
            let mut dup_alice =
                connect_v311(PLACEHOLDER_USER_ADDR, "dupdev", "alice", None, true, timeout).await?;
            let dup_own = v311_outcome(&dup_alice.subscribe("dup/dupdev/dupdev/#", QoS::AtLeastOnce).await?)?;
            let dup_bad = v311_outcome(&plus.subscribe("dup/+/+/#", QoS::AtLeastOnce).await?)?;

            let _ = dup_alice.disconnect().await;
            let _ = slash_user.disconnect().await;
            let _ = plus.disconnect().await;
            let _ = alice.disconnect().await;

            if dup_own != Outcome::Granted {
                bail!("control: `dup/dupdev/dupdev/#` was refused for a normal identity ({dup_own:?})");
            }
            if cid_bad != Outcome::Refused || user_bad != Outcome::Refused || dup_bad != Outcome::Refused {
                bail!(
                    "one unusable value did not skip the whole filter \
                     (`%c` -> {cid_bad:?}, `%u` -> {user_bad:?}, repeated -> {dup_bad:?})"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// 17) A `$`-prefixed client id (`$SYS`) is a metadata level only inside its own
///     namespace: it must keep its own rule and must not gain another device's
///     subtree, and that subtree must not be reachable from the other side.
pub struct AclPlaceholderDollarClientIdV311Test;

impl TestCase for AclPlaceholderDollarClientIdV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_dollar_clientid_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let mut alice =
                connect_v311(PLACEHOLDER_ADDR, "alicedev", ALICE_USER, Some(ALICE_PASS), true, timeout)
                    .await?;
            let own = v311_outcome(&alice.subscribe("dev/alicedev/#", QoS::AtLeastOnce).await?)?;
            if own != Outcome::Granted {
                bail!("control: alice was refused her own `dev/alicedev/#` ({own:?})");
            }
            alice.publish("dev/alicedev/retained", b"alice-retained", QoS::AtLeastOnce, true).await?;
            tokio::time::sleep(Duration::from_millis(300)).await;

            // `dev/%c/#` with `%c` = `$SYS` becomes `dev/$SYS/#`, whose middle
            // level is a metadata level — it must still match its own subtree.
            let mut sys =
                connect_v311(PLACEHOLDER_ADDR, "$SYS", BOB_USER, Some(BOB_PASS), true, timeout).await?;
            let sys_own = v311_outcome(&sys.subscribe("dev/$SYS/#", QoS::AtLeastOnce).await?)?;
            let leaked = if sys_own == Outcome::Granted {
                sys.recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()))
            } else {
                None
            };

            // And the `$SYS` namespace must not be reachable from a normal id.
            let cross = v311_outcome(&alice.subscribe("dev/$SYS/#", QoS::AtLeastOnce).await?)?;

            let _ = sys.disconnect().await;
            let _ = alice.disconnect().await;

            if sys_own != Outcome::Granted {
                bail!(
                    "client id `$SYS` was refused its own `dev/$SYS/#` ({sys_own:?}); a metadata \
                     level in the middle of the filter must still match"
                );
            }
            if leaked.is_some() {
                bail!("client id `$SYS` received another device's message {leaked:?}");
            }
            if cross != Outcome::Refused {
                bail!("client id `alicedev` was granted `dev/$SYS/#` ({cross:?}); the namespaces must stay separate");
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// 18) `{ eq = "eqdev/%c" }` is expanded per client but stored per **rule**, so
///     the string alice's connection produced authorizes bob too: he may
///     subscribe to and publish on `eqdev/eqc-alice` (rmqtt/rmqtt#572). A
///     static `eq` entry carries no placeholder and must stay global — that is
///     the control against over-narrowing the fix.
pub struct AclPlaceholderEqCrossClientV311Test;

impl TestCase for AclPlaceholderEqCrossClientV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_eq_cross_client_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            // Alice's connection expands the rule to `eqdev/eqc-alice`.
            let mut alice =
                connect_v311(PLACEHOLDER_ADDR, "eqc-alice", ALICE_USER, Some(ALICE_PASS), true, timeout)
                    .await?;
            let own = v311_outcome(&alice.subscribe("eqdev/eqc-alice", QoS::AtLeastOnce).await?)?;
            if own != Outcome::Granted {
                bail!("control: alice was refused her own `eqdev/eqc-alice` ({own:?})");
            }

            let mut bob =
                connect_v311(PLACEHOLDER_ADDR, "eqc-bob", BOB_USER, Some(BOB_PASS), true, timeout).await?;

            // Control: `shared/static` has no placeholder, so it must keep
            // matching every client once the expansion is scoped.
            let shared = v311_outcome(&bob.subscribe("shared/static", QoS::AtLeastOnce).await?)?;
            if shared != Outcome::Granted {
                bail!(
                    "control: bob was refused the static `eq` entry `shared/static` ({shared:?}); \
                     a rule without a placeholder must stay global"
                );
            }

            // The reported defect: bob asks for the exact string alice's
            // connection produced.
            let cross = v311_outcome(&bob.subscribe("eqdev/eqc-alice", QoS::AtLeastOnce).await?)?;

            // Write half. `disconnect_if_pub_rejected = true`, so a refusal
            // also drops the connection and the publish itself fails.
            let pub_res = tokio::time::timeout(
                Duration::from_secs(3),
                bob.publish("eqdev/eqc-alice", b"from-bob", QoS::AtLeastOnce, false),
            )
            .await;
            let accepted = matches!(pub_res, Ok(Ok(())));

            let _ = bob.disconnect().await;
            let _ = alice.disconnect().await;

            if cross == Outcome::Granted || accepted {
                bail!(
                    "`eqdev/eqc-alice` was expanded for alice but grants bob: subscribe {cross:?}, \
                     publish accepted={accepted}; an expanded `eq` entry must be scoped to the \
                     client that produced it"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// 19) The expanded entry is never removed — `ClientDisconnected` clears the
///     wildcard tree only — so after alice leaves, a client that never
///     connected still inherits her exact grant (rmqtt/rmqtt#572, the
///     reporter's step 6).
pub struct AclPlaceholderEqDisconnectResidueV311Test;

impl TestCase for AclPlaceholderEqDisconnectResidueV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_eq_disconnect_residue_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let mut alice =
                connect_v311(PLACEHOLDER_ADDR, "eqr-alice", ALICE_USER, Some(ALICE_PASS), true, timeout)
                    .await?;
            let own = v311_outcome(&alice.subscribe("eqdev/eqr-alice", QoS::AtLeastOnce).await?)?;
            if own != Outcome::Granted {
                bail!("control: alice was refused her own `eqdev/eqr-alice` ({own:?})");
            }
            // Retained, so a subscriber that is wrongly granted the topic also
            // receives evidence of it without a live publisher.
            alice.publish("eqdev/eqr-alice", b"alice-residue", QoS::AtLeastOnce, true).await?;
            tokio::time::sleep(Duration::from_millis(300)).await;

            let _ = alice.disconnect().await;
            // Let the `ClientDisconnected` hook run its cleanup.
            tokio::time::sleep(Duration::from_millis(300)).await;

            // Carol never connected before: bob's account, so the Connect rule
            // matches, but a client id the rule never expanded.
            let mut carol =
                connect_v311(PLACEHOLDER_ADDR, "eqr-carol", BOB_USER, Some(BOB_PASS), true, timeout).await?;
            let residue = v311_outcome(&carol.subscribe("eqdev/eqr-alice", QoS::AtLeastOnce).await?)?;
            let leaked = if residue == Outcome::Granted {
                carol
                    .recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()))
            } else {
                None
            };

            let pub_res = tokio::time::timeout(
                Duration::from_secs(3),
                carol.publish("eqdev/eqr-alice", b"carol-write", QoS::AtLeastOnce, false),
            )
            .await;
            let accepted = matches!(pub_res, Ok(Ok(())));

            let _ = carol.disconnect().await;

            if residue == Outcome::Granted || leaked.is_some() || accepted {
                bail!(
                    "after alice disconnected, `eqdev/eqr-alice` still grants a new client: \
                     subscribe {residue:?}, received {leaked:?}, publish accepted={accepted}; the \
                     expanded `eq` entry must be removed with the client that produced it"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// 20) The same defect through `%u`: `{ eq = "ueq/%u" }` is expanded per user
///     but stored per rule, so `equser-bob` may read `equser-alice`'s exact
///     topic (rmqtt/rmqtt#572).
pub struct AclPlaceholderEqUsernameV311Test;

impl TestCase for AclPlaceholderEqUsernameV311Test {
    fn name(&self) -> &str {
        "security_acl_placeholder_eq_username_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        placeholder_user_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(PLACEHOLDER_USER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let mut alice =
                connect_v311(PLACEHOLDER_USER_ADDR, "ueq-a", "equser-alice", None, true, timeout).await?;
            let own = v311_outcome(&alice.subscribe("ueq/equser-alice", QoS::AtLeastOnce).await?)?;
            if own != Outcome::Granted {
                bail!("control: alice was refused her own `ueq/equser-alice` ({own:?})");
            }

            let mut bob =
                connect_v311(PLACEHOLDER_USER_ADDR, "ueq-b", "equser-bob", None, true, timeout).await?;
            let cross = v311_outcome(&bob.subscribe("ueq/equser-alice", QoS::AtLeastOnce).await?)?;

            // bob never publishes here, so anything he receives is alice's.
            let leaked = if cross == Outcome::Granted {
                alice.publish("ueq/equser-alice", b"alice-user-secret", QoS::AtLeastOnce, false).await?;
                bob.recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()))
            } else {
                None
            };

            let _ = bob.disconnect().await;
            let _ = alice.disconnect().await;

            if cross == Outcome::Granted || leaked.is_some() {
                bail!(
                    "username `equser-bob` was granted `ueq/equser-alice` ({cross:?}) and received \
                     {leaked:?}; an expanded `eq` entry must be scoped to the user that produced it"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}
