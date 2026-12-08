//! External security report (2026-12-04), finding 2 — session takeover
//! across usernames.
//!
//! On takeover the broker looks the stored session up by client id only,
//! hands its subscriptions and queued messages to the new connection, and
//! never compares the username of the two connections. A second user that
//! knows the client id can therefore resume the first user's session: it gets
//! `session_present = 1`, the queued messages, and every later message the
//! restored subscriptions still match — without ever being granted the topic.
//!
//! The cases assert the secure behaviour, so they fail today and pass once
//! takeover refuses a session whose username differs:
//!
//! * `security_session_takeover_username_mismatch_v311` — bob connecting with
//!   `alice-hub` must be refused with `0x05` (NotAuthorized), and must not
//!   receive alice's queued or later messages.
//! * `security_session_takeover_same_user_control_v311` — alice resuming her
//!   own session must keep working: `session_present = 1` and the queued
//!   message delivered.
//! * the same pair over MQTT 5.0 (`..._v5`), where the refusal code is
//!   `0x87` (NotAuthorized).
//!
//! Fixture: `configs/issue-session-takeover` — the reporter's rule set
//! verbatim (two accounts, `home/<user>/#` each, `deny all`), on MQTT 1916,
//! with `allow_anonymous = false`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::bail;
use bytes::Bytes;
use bytestring::ByteString;

use rmqtt_codec::v5::SubscribeAckReason;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v311::MqttV311Client;
use crate::mqtt::v5::MqttV5Client;

const SUITE_V311: &str = "functional_v311";
const SUITE_V5: &str = "functional_v5";

const ADDR: &str = "127.0.0.1:1916";
/// `configs/issue-session-takeover-anon` — open CONNECT + `home/#`.
const ANON_ADDR: &str = "127.0.0.1:1920";
/// `configs/issue-session-takeover-rotate` — `alice` accepts any password.
const ROTATE_ADDR: &str = "127.0.0.1:1921";
/// `configs/issue-session-takeover-storage` — sled-backed persistent sessions.
const STORAGE_ADDR: &str = "127.0.0.1:1922";

const ALICE_USER: &str = "alice";
const ALICE_PASS: &str = "alice-pw-1";
const BOB_USER: &str = "bob";
const BOB_PASS: &str = "bob-pw-1";

/// How long to let the broker settle the disconnect before publishing the
/// message that must end up queued for the offline session.
const SETTLE: Duration = Duration::from_millis(600);

fn takeover_config() -> Option<PathBuf> {
    Some(crate::tests::fixture_config("issue-session-takeover"))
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

async fn connect_v311_at(
    addr: &str,
    client_id: &str,
    username: &str,
    password: &str,
    clean_session: bool,
    connect_timeout: Duration,
) -> anyhow::Result<MqttV311Client> {
    MqttV311Client::connect_with_options(
        addr,
        client_id,
        connect_timeout,
        clean_session,
        60,
        None,
        Some(ByteString::from(username)),
        Some(Bytes::from(password.to_owned())),
    )
    .await
}

async fn connect_v311(
    client_id: &str,
    username: &str,
    password: &str,
    clean_session: bool,
    connect_timeout: Duration,
) -> anyhow::Result<MqttV311Client> {
    connect_v311_at(ADDR, client_id, username, password, clean_session, connect_timeout).await
}

async fn connect_v5(
    client_id: &str,
    username: &str,
    password: &str,
    clean_start: bool,
    session_expiry: Option<u32>,
    connect_timeout: Duration,
) -> anyhow::Result<MqttV5Client> {
    MqttV5Client::connect_with_options(
        ADDR,
        client_id,
        connect_timeout,
        clean_start,
        60,
        None,
        Some(ByteString::from(username)),
        Some(Bytes::from(password.to_owned())),
        session_expiry,
        None,
        None,
    )
    .await
}

/// Payload of the next delivery, or `None` on an idle timeout.
fn payload(msg: Option<crate::mqtt::v311::client::IncomingMessage>) -> Option<String> {
    msg.map(|m| String::from_utf8_lossy(&m.payload).to_string())
}

fn payload_v5(msg: Option<crate::mqtt::v5::client::IncomingMessage>) -> Option<String> {
    msg.map(|m| String::from_utf8_lossy(&m.payload).to_string())
}

/// The single SUBACK status of a one-filter subscribe.
fn v5_status(ack: &crate::mqtt::v5::client::SubscribeAck) -> anyhow::Result<SubscribeAckReason> {
    match ack.status.as_slice() {
        [one] => Ok(*one),
        other => bail!("expected exactly one SUBACK status, got {other:?}"),
    }
}

/// 1) bob takes over `alice-hub`: today the broker answers `session_present`
///    and delivers alice's queued and later messages to bob.
pub struct SessionTakeoverUsernameMismatchV311Test;

impl TestCase for SessionTakeoverUsernameMismatchV311Test {
    fn name(&self) -> &str {
        "security_session_takeover_username_mismatch_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        takeover_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let client_id = "alice-hub";

            // Phase 1: alice creates the persistent session.
            let mut alice = connect_v311(client_id, ALICE_USER, ALICE_PASS, false, timeout).await?;
            let ack = alice.subscribe("home/alice/#", QoS::AtLeastOnce).await?;
            if matches!(ack.status.as_slice(), [rmqtt_codec::v3::SubscribeReturnCode::Failure]) {
                bail!("control: alice was refused her own `home/alice/#`");
            }
            alice.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            // Phase 2: a second alice connection queues a message for her.
            let alice_pub = connect_v311("alice-pub", ALICE_USER, ALICE_PASS, true, timeout).await?;
            alice_pub.publish("home/alice/secret", b"alice-queued", QoS::AtLeastOnce, false).await?;
            alice_pub.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            // Phase 3: bob claims the same client id.
            match connect_v311(client_id, BOB_USER, BOB_PASS, false, timeout).await {
                Err(e) => {
                    let msg = e.to_string();
                    if !msg.contains("NotAuthorized") {
                        bail!(
                            "the takeover of `{client_id}` was refused with `{msg}`, but the \
                             refusal must be the identity check (v3.1.1 `0x05` NotAuthorized), not \
                             an unrelated failure"
                        );
                    }
                    Ok(())
                }
                Ok(mut bob) => {
                    let session_present = bob.connack().session_present;
                    let queued = payload(bob.recv_message_timeout(Duration::from_secs(2)).await);

                    // A message alice publishes *after* the takeover still
                    // reaches bob through the restored subscription.
                    let alice_pub2 =
                        connect_v311("alice-pub2", ALICE_USER, ALICE_PASS, true, timeout).await?;
                    alice_pub2.publish("home/alice/after", b"alice-after", QoS::AtLeastOnce, false).await?;
                    let later = payload(bob.recv_message_timeout(Duration::from_secs(2)).await);

                    let _ = bob.disconnect().await;
                    let _ = alice_pub2.disconnect().await;

                    bail!(
                        "bob resumed alice's session with client id `{client_id}`: \
                         session_present={session_present}, queued={queued:?}, later={later:?}; \
                         the username of the stored session must be compared with the new \
                         connection before the takeover"
                    );
                }
            }
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// 2) Positive control: the same username resuming the same client id must
///    keep `session_present = 1` and receive the queued message.
pub struct SessionTakeoverSameUserControlV311Test;

impl TestCase for SessionTakeoverSameUserControlV311Test {
    fn name(&self) -> &str {
        "security_session_takeover_same_user_control_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        takeover_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let client_id = "alice-ctl";

            let mut alice = connect_v311(client_id, ALICE_USER, ALICE_PASS, false, timeout).await?;
            let ack = alice.subscribe("home/alice/#", QoS::AtLeastOnce).await?;
            if matches!(ack.status.as_slice(), [rmqtt_codec::v3::SubscribeReturnCode::Failure]) {
                bail!("control: alice was refused her own `home/alice/#`");
            }
            alice.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let publisher = connect_v311("alice-ctl-pub", ALICE_USER, ALICE_PASS, true, timeout).await?;
            publisher.publish("home/alice/ctl", b"alice-ctl-queued", QoS::AtLeastOnce, false).await?;
            publisher.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let mut resumed = connect_v311(client_id, ALICE_USER, ALICE_PASS, false, timeout).await?;
            let session_present = resumed.connack().session_present;
            let queued = payload(resumed.recv_message_timeout(Duration::from_secs(3)).await);
            let _ = resumed.disconnect().await;

            if !session_present {
                bail!("resuming `{client_id}` as the same user answered session_present=0");
            }
            match queued.as_deref() {
                Some("alice-ctl-queued") => Ok(()),
                other => bail!(
                    "resuming `{client_id}` as the same user delivered {other:?}, expected the \
                     queued message; the identity check must not break a legitimate resume"
                ),
            }
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// 3) MQTT 5.0 variant of case 1. `clean start = 0` plus a non-zero session
///    expiry keeps the session, and the refusal code is `0x87`.
pub struct SessionTakeoverUsernameMismatchV5Test;

impl TestCase for SessionTakeoverUsernameMismatchV5Test {
    fn name(&self) -> &str {
        "security_session_takeover_username_mismatch_v5"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        takeover_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V5, async move {
            let client_id = "alice-hub-v5";
            let expiry = Some(120_u32);

            let mut alice = connect_v5(client_id, ALICE_USER, ALICE_PASS, false, expiry, timeout).await?;
            let ack = alice.subscribe("home/alice/#", QoS::AtLeastOnce).await?;
            if u8::from(v5_status(&ack)?) >= 0x80 {
                bail!("control: alice was refused her own `home/alice/#`");
            }
            alice.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let alice_pub = connect_v5("alice-pub-v5", ALICE_USER, ALICE_PASS, true, None, timeout).await?;
            alice_pub.publish("home/alice/secret", b"alice-queued-v5", QoS::AtLeastOnce, false).await?;
            alice_pub.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            match connect_v5(client_id, BOB_USER, BOB_PASS, false, expiry, timeout).await {
                Err(e) => {
                    let msg = e.to_string();
                    if !msg.contains("NotAuthorized") {
                        bail!(
                            "the takeover of `{client_id}` was refused with `{msg}`, but the \
                             refusal must be the identity check (v5 `0x87` NotAuthorized)"
                        );
                    }
                    Ok(())
                }
                Ok(mut bob) => {
                    let session_present = bob.connack().session_present;
                    let queued = payload_v5(bob.recv_message_timeout(Duration::from_secs(2)).await);

                    let alice_pub2 =
                        connect_v5("alice-pub2-v5", ALICE_USER, ALICE_PASS, true, None, timeout).await?;
                    alice_pub2
                        .publish("home/alice/after", b"alice-after-v5", QoS::AtLeastOnce, false)
                        .await?;
                    let later = payload_v5(bob.recv_message_timeout(Duration::from_secs(2)).await);

                    let _ = bob.disconnect().await;
                    let _ = alice_pub2.disconnect().await;

                    bail!(
                        "bob resumed alice's MQTT 5 session with client id `{client_id}`: \
                         session_present={session_present}, queued={queued:?}, later={later:?}; \
                         the username of the stored session must be compared with the new \
                         connection before the takeover"
                    );
                }
            }
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// 4) MQTT 5.0 positive control.
pub struct SessionTakeoverSameUserControlV5Test;

impl TestCase for SessionTakeoverSameUserControlV5Test {
    fn name(&self) -> &str {
        "security_session_takeover_same_user_control_v5"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        takeover_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V5, async move {
            let client_id = "alice-ctl-v5";
            let expiry = Some(120_u32);

            let mut alice = connect_v5(client_id, ALICE_USER, ALICE_PASS, false, expiry, timeout).await?;
            let ack = alice.subscribe("home/alice/#", QoS::AtLeastOnce).await?;
            if u8::from(v5_status(&ack)?) >= 0x80 {
                bail!("control: alice was refused her own `home/alice/#`");
            }
            alice.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let publisher =
                connect_v5("alice-ctl-pub-v5", ALICE_USER, ALICE_PASS, true, None, timeout).await?;
            publisher.publish("home/alice/ctl", b"alice-ctl-queued-v5", QoS::AtLeastOnce, false).await?;
            publisher.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let mut resumed = connect_v5(client_id, ALICE_USER, ALICE_PASS, false, expiry, timeout).await?;
            let session_present = resumed.connack().session_present;
            let queued = payload_v5(resumed.recv_message_timeout(Duration::from_secs(3)).await);
            let _ = resumed.disconnect().await;

            if !session_present {
                bail!("resuming `{client_id}` as the same user answered session_present=0");
            }
            match queued.as_deref() {
                Some("alice-ctl-queued-v5") => Ok(()),
                other => bail!(
                    "resuming `{client_id}` as the same user delivered {other:?}, expected the \
                     queued message; the identity check must not break a legitimate resume"
                ),
            }
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// 5) D1 boundary: a different username taking over with `clean_session = 1` is
///    **allowed** — the kick discards the old state and returns no
///    `OfflineInfo`, so nothing is handed over. This is the positive lock on the
///    granularity of B1: dropping the `!clean_session` guard would turn it red
///    without failing any other case.
pub struct SessionTakeoverCleanStartAllowedV311Test;

impl TestCase for SessionTakeoverCleanStartAllowedV311Test {
    fn name(&self) -> &str {
        "security_session_takeover_clean_start_allowed_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        takeover_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let client_id = "alice-cs";

            let mut alice = connect_v311(client_id, ALICE_USER, ALICE_PASS, false, timeout).await?;
            let ack = alice.subscribe("home/alice/#", QoS::AtLeastOnce).await?;
            if matches!(ack.status.as_slice(), [rmqtt_codec::v3::SubscribeReturnCode::Failure]) {
                bail!("control: alice was refused her own `home/alice/#`");
            }
            alice.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let publisher = connect_v311("alice-cs-pub", ALICE_USER, ALICE_PASS, true, timeout).await?;
            publisher.publish("home/alice/secret", b"alice-cs-queued", QoS::AtLeastOnce, false).await?;
            publisher.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            // A different username with `clean_session = 1`: the takeover is
            // still allowed, but the old session is discarded, not resumed.
            let mut bob = connect_v311(client_id, BOB_USER, BOB_PASS, true, timeout).await?;
            let session_present = bob.connack().session_present;
            let queued = payload(bob.recv_message_timeout(Duration::from_secs(2)).await);
            let _ = bob.disconnect().await;

            if session_present {
                bail!(
                    "`clean_session = 1` takeover answered session_present=1; the old session must \
                     be discarded"
                );
            }
            if queued.is_some() {
                bail!(
                    "`clean_session = 1` takeover delivered the previous user's queued message \
                     ({queued:?}); the kick must discard it instead of handing it over"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// 6) The session is still **online**: bob's takeover must be refused and alice
///    must not be kicked. This is what B1 buys by checking before the kick, and
///    an offline session cannot observe it.
pub struct SessionTakeoverOnlineRefusedV311Test;

impl TestCase for SessionTakeoverOnlineRefusedV311Test {
    fn name(&self) -> &str {
        "security_session_takeover_online_refused_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        takeover_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let client_id = "alice-online";

            let mut alice = connect_v311(client_id, ALICE_USER, ALICE_PASS, false, timeout).await?;
            let ack = alice.subscribe("home/alice/#", QoS::AtLeastOnce).await?;
            if matches!(ack.status.as_slice(), [rmqtt_codec::v3::SubscribeReturnCode::Failure]) {
                bail!("control: alice was refused her own `home/alice/#`");
            }

            // alice stays connected while bob tries to claim her client id.
            let takeover = connect_v311(client_id, BOB_USER, BOB_PASS, false, timeout).await;
            let refused = match &takeover {
                Err(e) => {
                    let msg = e.to_string();
                    if !msg.contains("NotAuthorized") {
                        bail!(
                            "the online takeover was refused with `{msg}`, expected NotAuthorized \
                             (v3.1.1 0x05)"
                        );
                    }
                    true
                }
                Ok(_) => false,
            };

            // alice must still receive: a refusal that kicked her would show up
            // here as a lost message.
            let publisher = connect_v311("alice-online-pub", ALICE_USER, ALICE_PASS, true, timeout).await?;
            publisher.publish("home/alice/ping", b"alice-still-here", QoS::AtLeastOnce, false).await?;
            let got = payload(alice.recv_message_timeout(Duration::from_secs(3)).await);

            if let Ok(bob) = takeover {
                let _ = bob.disconnect().await;
            }
            let _ = publisher.disconnect().await;
            let _ = alice.disconnect().await;

            if !refused {
                bail!(
                    "bob took over the client id `{client_id}` while alice was online; the \
                     takeover must be refused and alice left connected"
                );
            }
            match got.as_deref() {
                Some("alice-still-here") => Ok(()),
                other => bail!(
                    "after the refused takeover alice received {other:?} instead of the ping; a \
                     refusal must not kick the existing connection (B1 checks before the kick)"
                ),
            }
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// 7) A refused takeover must leave the stored session intact: alice can still
///    resume it afterwards, queued message included.
pub struct SessionTakeoverRetryAfterRefusalV311Test;

impl TestCase for SessionTakeoverRetryAfterRefusalV311Test {
    fn name(&self) -> &str {
        "security_session_takeover_retry_after_refusal_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        takeover_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let client_id = "alice-retry";

            let mut alice = connect_v311(client_id, ALICE_USER, ALICE_PASS, false, timeout).await?;
            let ack = alice.subscribe("home/alice/#", QoS::AtLeastOnce).await?;
            if matches!(ack.status.as_slice(), [rmqtt_codec::v3::SubscribeReturnCode::Failure]) {
                bail!("control: alice was refused her own `home/alice/#`");
            }
            alice.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let publisher = connect_v311("alice-retry-pub", ALICE_USER, ALICE_PASS, true, timeout).await?;
            publisher.publish("home/alice/secret", b"alice-retry-queued", QoS::AtLeastOnce, false).await?;
            publisher.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            // A refused takeover must not consume or damage the stored session.
            let takeover = connect_v311(client_id, BOB_USER, BOB_PASS, false, timeout).await;
            if let Ok(bob) = &takeover {
                let _ = bob.disconnect().await;
            }
            if takeover.is_ok() {
                bail!("bob resumed `{client_id}` before alice could; the takeover must be refused");
            }

            let mut resumed = connect_v311(client_id, ALICE_USER, ALICE_PASS, false, timeout).await?;
            let session_present = resumed.connack().session_present;
            let queued = payload(resumed.recv_message_timeout(Duration::from_secs(3)).await);
            let _ = resumed.disconnect().await;

            if !session_present {
                bail!(
                    "after a refused takeover, resuming `{client_id}` answered session_present=0; \
                     the stored session must be untouched"
                );
            }
            match queued.as_deref() {
                Some("alice-retry-queued") => Ok(()),
                other => bail!(
                    "after a refused takeover, resuming `{client_id}` delivered {other:?} instead \
                     of the queued message; the refusal must not consume the stored state"
                ),
            }
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// 8) Anonymous <-> named is a username mismatch in both directions: `None` vs
///    `Some` must be refused exactly like two different names.
pub struct SessionTakeoverAnonymousMixV311Test;

impl TestCase for SessionTakeoverAnonymousMixV311Test {
    fn name(&self) -> &str {
        "security_session_takeover_anonymous_mix_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        Some(crate::tests::fixture_config("issue-session-takeover-anon"))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ANON_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            // a) anonymous session, named takeover.
            let mut anon = MqttV311Client::connect_with_options(
                ANON_ADDR, "anon-hub", timeout, false, 60, None, None, None,
            )
            .await?;
            let ack = anon.subscribe("home/anon/#", QoS::AtLeastOnce).await?;
            if matches!(ack.status.as_slice(), [rmqtt_codec::v3::SubscribeReturnCode::Failure]) {
                bail!("control: the anonymous session could not subscribe `home/anon/#`");
            }
            anon.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let anon_pub = MqttV311Client::connect_with_options(
                ANON_ADDR, "anon-pub", timeout, true, 60, None, None, None,
            )
            .await?;
            anon_pub.publish("home/anon/secret", b"anon-queued", QoS::AtLeastOnce, false).await?;
            anon_pub.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let named_takeover = MqttV311Client::connect_with_options(
                ANON_ADDR,
                "anon-hub",
                timeout,
                false,
                60,
                None,
                Some(ByteString::from(BOB_USER)),
                Some(Bytes::from(BOB_PASS.to_owned())),
            )
            .await;
            let named_refused = matches!(&named_takeover, Err(e) if e.to_string().contains("NotAuthorized"));
            if let Ok(client) = &named_takeover {
                let _ = client.disconnect().await;
            }

            // b) named session, anonymous takeover.
            let mut named = connect_v311_at(ANON_ADDR, "named-hub", "alice", "pw", false, timeout).await?;
            let ack = named.subscribe("home/named/#", QoS::AtLeastOnce).await?;
            if matches!(ack.status.as_slice(), [rmqtt_codec::v3::SubscribeReturnCode::Failure]) {
                bail!("control: the named session could not subscribe `home/named/#`");
            }
            named.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let anon_takeover = MqttV311Client::connect_with_options(
                ANON_ADDR,
                "named-hub",
                timeout,
                false,
                60,
                None,
                None,
                None,
            )
            .await;
            let anon_refused = matches!(&anon_takeover, Err(e) if e.to_string().contains("NotAuthorized"));
            if let Ok(client) = &anon_takeover {
                let _ = client.disconnect().await;
            }

            if !named_refused || !anon_refused {
                bail!(
                    "anonymous <-> named takeover was not refused \
                     (named-over-anonymous={named_refused}, anonymous-over-named={anon_refused}); \
                     `None` and `Some` are different identities"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// 9) Credential rotation: the same username with a different password must
///    still resume the session — the identity check compares the username, not
///    the credential, so rotating a token does not strand the session.
pub struct SessionTakeoverPasswordRotatedV311Test;

impl TestCase for SessionTakeoverPasswordRotatedV311Test {
    fn name(&self) -> &str {
        "security_session_takeover_password_rotated_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        Some(crate::tests::fixture_config("issue-session-takeover-rotate"))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ROTATE_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let client_id = "alice-rotate";

            let mut alice = connect_v311_at(ROTATE_ADDR, client_id, ALICE_USER, "p1", false, timeout).await?;
            let ack = alice.subscribe("home/alice/#", QoS::AtLeastOnce).await?;
            if matches!(ack.status.as_slice(), [rmqtt_codec::v3::SubscribeReturnCode::Failure]) {
                bail!("control: alice was refused her own `home/alice/#`");
            }
            alice.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let publisher =
                connect_v311_at(ROTATE_ADDR, "alice-rotate-pub", ALICE_USER, "p2", true, timeout).await?;
            publisher.publish("home/alice/secret", b"alice-rotate-queued", QoS::AtLeastOnce, false).await?;
            publisher.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            // Same username, a third credential: the resume must still work.
            let mut resumed =
                connect_v311_at(ROTATE_ADDR, client_id, ALICE_USER, "p3-new", false, timeout).await?;
            let session_present = resumed.connack().session_present;
            let queued = payload(resumed.recv_message_timeout(Duration::from_secs(3)).await);
            let _ = resumed.disconnect().await;

            if !session_present {
                bail!(
                    "resuming `{client_id}` with a rotated password answered session_present=0; \
                     the identity check must key on the username, not the credential"
                );
            }
            match queued.as_deref() {
                Some("alice-rotate-queued") => Ok(()),
                other => bail!(
                    "resuming `{client_id}` with a rotated password delivered {other:?} instead of \
                     the queued message"
                ),
            }
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// 10) D1 over MQTT 5.0: `clean_start = 1` with a different username still takes
///     the client id over, but discards the old state and hands nothing over.
pub struct SessionTakeoverCleanStartAllowedV5Test;

impl TestCase for SessionTakeoverCleanStartAllowedV5Test {
    fn name(&self) -> &str {
        "security_session_takeover_clean_start_allowed_v5"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        takeover_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V5, async move {
            let client_id = "alice-cs-v5";
            let expiry = Some(120_u32);

            let mut alice = connect_v5(client_id, ALICE_USER, ALICE_PASS, false, expiry, timeout).await?;
            let code = v5_status(&alice.subscribe("home/alice/#", QoS::AtLeastOnce).await?)?;
            if u8::from(code) >= 0x80 {
                bail!("control: alice was refused her own `home/alice/#` ({code:?})");
            }
            alice.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let publisher =
                connect_v5("alice-cs-pub-v5", ALICE_USER, ALICE_PASS, true, None, timeout).await?;
            publisher.publish("home/alice/secret", b"alice-cs-queued-v5", QoS::AtLeastOnce, false).await?;
            publisher.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let mut bob = connect_v5(client_id, BOB_USER, BOB_PASS, true, expiry, timeout).await?;
            let session_present = bob.connack().session_present;
            let queued = payload_v5(bob.recv_message_timeout(Duration::from_secs(2)).await);
            let _ = bob.disconnect().await;

            if session_present {
                bail!(
                    "`clean_start = 1` takeover answered session_present=1 on MQTT 5.0; the old \
                     session must be discarded"
                );
            }
            if queued.is_some() {
                bail!(
                    "`clean_start = 1` takeover delivered the previous user's queued message \
                     ({queued:?}) on MQTT 5.0; the kick must discard it"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}
