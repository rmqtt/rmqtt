//! External security report (2026-12-04), finding 2 — a session **rebuilt from
//! `rmqtt-session-storage`** must carry its username.
//!
//! The other takeover cases create the session in the same broker process, so
//! they exercise a session the process itself built. This one restarts the
//! broker: the persistent session is written to sled, `rebuild_offline_sessions`
//! reconstructs it on the next start, and only then does a different account try
//! to claim the client id. If the rebuilt session lost its username, the check
//! would either let bob in (username `None`) or refuse alice as well.
//!
//! Steps:
//!
//! 1. alice connects with `clean_session = 0`, subscribes `home/alice/#`, leaves.
//! 2. the broker is restarted (same sled store) and the session is rebuilt;
//! 3. a message is published to `home/alice/secret` while alice is offline;
//! 4. bob connects with the same client id + `clean_session = 0` → must be
//!    refused with `0x05` (NotAuthorized);
//! 5. alice reconnects → `session_present = 1` and the queued message arrives.
//!
//! Fixture: `configs/issue-session-takeover-storage/` — MQTT 1922 / gRPC 5422,
//! `rmqtt-acl` + `rmqtt-session-storage` (sled under `target/test-fixtures/`).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::bail;
use bytes::Bytes;
use bytestring::ByteString;

use rmqtt_codec::v3::SubscribeReturnCode;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v311::MqttV311Client;

const SUITE_V311: &str = "functional_v311";
/// `configs/issue-session-takeover-storage` — sled-backed persistent sessions.
const STORAGE_ADDR: &str = "127.0.0.1:1922";
const ALICE_USER: &str = "alice";
const ALICE_PASS: &str = "alice-pw-1";
const BOB_USER: &str = "bob";
const BOB_PASS: &str = "bob-pw-1";

/// Grace after a disconnect / publish before the next step observes it.
const SETTLE: Duration = Duration::from_millis(300);

fn run(name: &str, fut: impl std::future::Future<Output = anyhow::Result<()>>) -> TestResult {
    let start = Instant::now();
    let rt = tokio::runtime::Runtime::new().unwrap();
    match rt.block_on(fut) {
        Ok(()) => TestResult::passed(name, SUITE_V311, start.elapsed()),
        Err(e) => TestResult::failed(name, SUITE_V311, start.elapsed(), e.to_string()),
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

fn payload(msg: Option<crate::mqtt::v311::client::IncomingMessage>) -> Option<String> {
    msg.map(|m| String::from_utf8_lossy(&m.payload).to_string())
}

/// A session rebuilt from storage must be attributed to the account that
/// created it, and a refused takeover must leave it usable.
pub struct SessionTakeoverStorageRebuildV311Test;

impl TestCase for SessionTakeoverStorageRebuildV311Test {
    fn name(&self) -> &str {
        "security_session_takeover_storage_rebuild_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        Some(crate::tests::fixture_config("issue-session-takeover-storage"))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(STORAGE_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        if !ctx.has_broker() {
            return TestResult::skipped(
                self.name(),
                SUITE_V311,
                Duration::ZERO,
                "a broker restart is required, but --no-broker was given",
            );
        }

        let timeout = ctx.config.connect_timeout;
        // The store lives under `target/` and survives between harness runs;
        // a per-run client id keeps an earlier run's session out of the way.
        let now = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_millis(),
            Err(e) => return TestResult::failed(self.name(), SUITE_V311, Duration::ZERO, e.to_string()),
        };
        let client_id = format!("as{now}");
        let publisher_id = format!("{client_id}p");

        run(self.name(), async move {
            // 1) Create the persistent session and let storage flush it.
            let mut alice =
                connect_v311_at(STORAGE_ADDR, &client_id, ALICE_USER, ALICE_PASS, false, timeout).await?;
            let ack = alice.subscribe("home/alice/#", QoS::AtLeastOnce).await?;
            if matches!(ack.status.as_slice(), [SubscribeReturnCode::Failure]) {
                bail!("control: alice was refused her own `home/alice/#`");
            }
            alice.disconnect().await?;
            tokio::time::sleep(Duration::from_secs(1)).await;

            // 2) Restart: the session is rebuilt from sled by
            //    `rebuild_offline_sessions` during startup.
            ctx.restart_broker()?;
            if !ctx.broker_healthy() {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if !ctx.broker_healthy() {
                    bail!("broker did not become healthy after the restart");
                }
            }
            tokio::time::sleep(Duration::from_millis(800)).await;

            // 3) Queue a message for the offline (rebuilt) session.
            let publisher =
                connect_v311_at(STORAGE_ADDR, &publisher_id, ALICE_USER, ALICE_PASS, true, timeout).await?;
            publisher.publish("home/alice/secret", b"storage-queued", QoS::AtLeastOnce, false).await?;
            publisher.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            // 4) A different account must not resume the rebuilt session.
            let takeover =
                connect_v311_at(STORAGE_ADDR, &client_id, BOB_USER, BOB_PASS, false, timeout).await;
            let refused = matches!(&takeover, Err(e) if e.to_string().contains("NotAuthorized"));
            if let Ok(client) = &takeover {
                let _ = client.disconnect().await;
            }
            if !refused {
                bail!(
                    "bob resumed `{client_id}` rebuilt from session storage; a rebuilt session \
                     must keep its username so the takeover check still refuses another account"
                );
            }

            // 5) The refusal must not have consumed the rebuilt session.
            let mut resumed =
                connect_v311_at(STORAGE_ADDR, &client_id, ALICE_USER, ALICE_PASS, false, timeout).await?;
            let session_present = resumed.connack().session_present;
            let queued = payload(resumed.recv_message_timeout(Duration::from_secs(3)).await);
            let _ = resumed.disconnect().await;

            if !session_present {
                bail!(
                    "after the refused takeover, resuming `{client_id}` answered session_present=0; \
                     the rebuilt session must still be there"
                );
            }
            match queued.as_deref() {
                Some("storage-queued") => Ok(()),
                other => bail!(
                    "after the restart, resuming `{client_id}` delivered {other:?} instead of the \
                     queued message; the rebuilt subscription must still route"
                ),
            }
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(90)
    }
}
