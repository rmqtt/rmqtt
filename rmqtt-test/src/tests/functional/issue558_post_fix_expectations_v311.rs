//! GitHub issue #558 — unified-reset expectation for MQTT 3.1.1, parallel to
//! the `issue558_restored_shared_member_survives_revocation_v311` case.
//!
//! After the broker restarts onto the revoked rule set with the same sled
//! store, a `CleanSession = 0` client whose grant was removed gets the whole
//! session cleared (`session_present = 0`) and receives **0/4** shared
//! messages, while Alice still receives her 4 plain copies.
//!
//! Fixtures: `configs/issue558-restore-granted` / `configs/issue558-restore-
//! revoked` (MQTT 127.0.0.1:1913, one sled store).

use std::time::{Duration, Instant};

use anyhow::bail;
use bytestring::ByteString;

use rmqtt_codec::v3::SubscribeReturnCode;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v311::MqttV311Client;

const SUITE: &str = "functional_v311";
const BROKER_ADDR: &str = "127.0.0.1:1913";
const MSG_COUNT: u32 = 4;

fn granted_config() -> Option<std::path::PathBuf> {
    Some(crate::tests::config_path("issue558-restore-granted"))
}

fn revoked_config() -> Option<std::path::PathBuf> {
    Some(crate::tests::config_path("issue558-restore-revoked"))
}

async fn connect_v311(
    addr: &str,
    client_id: &str,
    username: &str,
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
        None,
    )
    .await
}

async fn drain(client: &mut MqttV311Client, idle: Duration, cap: u32) -> u32 {
    let mut count = 0;
    while count < cap {
        if client.recv_message_timeout(idle).await.is_none() {
            break;
        }
        count += 1;
    }
    count
}

async fn switch_to(ctx: &TestContext, config: Option<std::path::PathBuf>, name: &str) -> anyhow::Result<()> {
    let target = config.ok_or_else(|| anyhow::anyhow!("missing fixture config for {name}"))?;
    ctx.ensure_broker_config(&target, Some(BROKER_ADDR))?;
    if !ctx.broker_healthy() {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if !ctx.broker_healthy() {
            bail!("broker not healthy after switching to {name}");
        }
    }
    Ok(())
}

pub struct Issue558ExpectedRestoredSharedMemberDeniedV311Test;

impl TestCase for Issue558ExpectedRestoredSharedMemberDeniedV311Test {
    fn name(&self) -> &str {
        "issue558_expected_restored_shared_member_denied_v311"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        granted_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(BROKER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        if !ctx.has_broker() {
            return TestResult::skipped(
                self.name(),
                SUITE,
                start.elapsed(),
                "no broker managed by this context (--no-broker mode)",
            );
        }

        let rt = tokio::runtime::Runtime::new().unwrap();
        let outcome = rt.block_on(async {
            let timeout = ctx.config.connect_timeout;
            switch_to(ctx, granted_config(), "issue558-restore-granted").await?;

            let uid = uuid::Uuid::new_v4().simple().to_string();
            let bob_id = format!("issue558-exp-v311-bob-{uid}");
            let inner = format!("secret/shared/{uid}/#");
            let shared = format!("$share/g/{inner}");
            let topic = format!("secret/shared/{uid}/canary");

            // ---- Phase 1: CleanSession=0 shared subscription while granted.
            let mut bob = connect_v311(BROKER_ADDR, &bob_id, "bob", false, timeout).await?;
            if bob.connack().session_present {
                bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
            }
            let ack = bob.subscribe(&shared, QoS::AtLeastOnce).await?;
            if !matches!(ack.status.as_slice(), [SubscribeReturnCode::Success(_)]) {
                bail!("phase 1: bob's shared SUBSCRIBE was not granted: {:?}", ack.status);
            }
            bob.disconnect().await?;
            tokio::time::sleep(Duration::from_millis(1500)).await;

            // ---- Phase 2: restart onto the revoked rule set, same sled store.
            switch_to(ctx, revoked_config(), "issue558-restore-revoked").await?;
            tokio::time::sleep(Duration::from_millis(500)).await;

            // ---- Phase 3: Bob resumes; the rejected restored subscription
            // resets the whole session; a fresh shared SUBSCRIBE is refused.
            let mut bob2 = connect_v311(BROKER_ADDR, &bob_id, "bob", false, timeout).await?;
            let session_present = bob2.connack().session_present;
            let fresh = bob2.subscribe(&shared, QoS::AtLeastOnce).await?;
            if !matches!(fresh.status.as_slice(), [SubscribeReturnCode::Failure]) {
                bail!(
                    "control broken: fresh bob shared SUBSCRIBE answered {:?}, expected Failure (0x80)",
                    fresh.status
                );
            }

            let alice_id = format!("issue558-exp-v311-alice-{}", uuid::Uuid::new_v4().simple());
            let mut alice = connect_v311(BROKER_ADDR, &alice_id, "alice", true, timeout).await?;
            let alice_ack = alice.subscribe(&inner, QoS::AtLeastOnce).await?;
            if !matches!(alice_ack.status.as_slice(), [SubscribeReturnCode::Success(_)]) {
                bail!("control: alice's plain SUBSCRIBE was not granted: {:?}", alice_ack.status);
            }

            tokio::time::sleep(Duration::from_millis(300)).await;
            for i in 0..MSG_COUNT {
                alice.publish(&topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
            }
            let idle = Duration::from_secs(1);
            let alice_count = drain(&mut alice, idle, MSG_COUNT + 1).await;
            let bob_count = drain(&mut bob2, idle, MSG_COUNT + 1).await;

            let _ = bob2.disconnect().await;
            let _ = alice.disconnect().await;

            println!(
                "issue558-expected-v311: session_present={session_present}, \
                 publishes={MSG_COUNT} -> alice={alice_count}, bob={bob_count}"
            );

            if alice_count != MSG_COUNT {
                bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
            }
            if session_present {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET (MQTT 3.1.1): session_present = 1 after \
                     restore; a revoked CleanSession=0 subscription must clear the whole session \
                     (bob={bob_count})"
                );
            }
            if bob_count != 0 {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET (MQTT 3.1.1): a CleanSession=0 client whose \
                     grant was removed still received {bob_count}/{MSG_COUNT} shared messages; \
                     expected 0/4"
                );
            }
            Ok(())
        });

        match outcome {
            Ok(()) => TestResult::passed(self.name(), SUITE, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}
