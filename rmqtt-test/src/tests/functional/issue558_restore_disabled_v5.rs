//! GitHub issue #558 — `reauthorize_on_restore = false` escape hatch
//!
//! `issue558_restore_disabled_v5` verifies that turning restore-time
//! re-authorization off (`configs/issue558-restore-disabled`, same sled store
//! and MQTT port as the granted fixture) really restores the legacy behavior:
//! a persisted shared subscription whose grant was removed before the restart
//! still receives 4/4, while the revoked rule set is live (fresh SUBSCRIBE
//! answered 0x80). With the default `reauthorize_on_restore = true` the same
//! flow is pinned to 0/4 by `issue558_expected_restored_shared_member_denied_v5`.

use std::time::{Duration, Instant};

use anyhow::bail;
use bytestring::ByteString;

use rmqtt_codec::v5::SubscribeAckReason;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;

const SUITE: &str = "functional_v5";
const BROKER_ADDR: &str = "127.0.0.1:1913";
const MSG_COUNT: u32 = 4;

fn granted_config() -> Option<std::path::PathBuf> {
    Some(crate::tests::config_path("issue558-restore-granted"))
}

fn disabled_config() -> Option<std::path::PathBuf> {
    Some(crate::tests::config_path("issue558-restore-disabled"))
}

async fn connect_persistent(
    addr: &str,
    client_id: &str,
    username: &str,
    connect_timeout: Duration,
) -> anyhow::Result<MqttV5Client> {
    MqttV5Client::connect_with_options(
        addr,
        client_id,
        connect_timeout,
        false,
        60,
        None,
        Some(ByteString::from(username)),
        None,
        Some(3600),
        None,
        None,
    )
    .await
}

async fn connect(
    addr: &str,
    client_id: &str,
    username: &str,
    connect_timeout: Duration,
) -> anyhow::Result<MqttV5Client> {
    MqttV5Client::connect_with_options(
        addr,
        client_id,
        connect_timeout,
        true,
        60,
        None,
        Some(ByteString::from(username)),
        None,
        None,
        None,
        None,
    )
    .await
}

fn single_status(ack: &crate::mqtt::v5::client::SubscribeAck) -> anyhow::Result<SubscribeAckReason> {
    match ack.status.as_slice() {
        [one] => Ok(*one),
        other => bail!("expected exactly one SUBACK status, got {other:?}"),
    }
}

async fn drain(client: &mut MqttV5Client, idle: Duration, cap: u32) -> u32 {
    let mut count = 0;
    while count < cap {
        if client.recv_message_timeout(idle).await.is_none() {
            break;
        }
        count += 1;
    }
    count
}

async fn switch_to(ctx: &TestContext, fixture: &str) -> anyhow::Result<()> {
    let target = crate::tests::config_path(fixture);
    ctx.ensure_broker_config(&target, Some(BROKER_ADDR))?;
    if !ctx.broker_healthy() {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if !ctx.broker_healthy() {
            bail!("broker not healthy after switching to {fixture}");
        }
    }
    Ok(())
}

pub struct Issue558ReauthDisabledKeepsStaleMemberV5Test;

impl TestCase for Issue558ReauthDisabledKeepsStaleMemberV5Test {
    fn name(&self) -> &str {
        "issue558_reauth_disabled_keeps_stale_member_v5"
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
            switch_to(ctx, "issue558-restore-granted").await?;

            let uid = uuid::Uuid::new_v4().simple().to_string();
            let bob_id = format!("issue558-disabled-bob-{uid}");
            let inner = format!("secret/shared/{uid}/#");
            let shared = format!("$share/g/{inner}");
            let topic = format!("secret/shared/{uid}/canary");

            // ---- Phase 1: persist bob's shared subscription under the grant.
            let mut bob = connect_persistent(BROKER_ADDR, &bob_id, "bob", timeout).await?;
            if bob.connack().session_present {
                bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
            }
            let granted = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;
            if granted != SubscribeAckReason::GrantedQos1 {
                bail!("phase 1: bob's shared SUBSCRIBE was not granted: {granted:?}");
            }
            bob.disconnect().await?;
            tokio::time::sleep(Duration::from_millis(1500)).await;

            // ---- Phase 2: restart onto the revoked rules with
            // `reauthorize_on_restore = false`, same sled store and port.
            switch_to(ctx, "issue558-restore-disabled").await?;
            tokio::time::sleep(Duration::from_millis(500)).await;

            // ---- Phase 3: bob resumes with session_present = 1; fresh
            // SUBSCRIBE is refused (rules are live), but the stale restored
            // subscription must still deliver because the switch is off.
            let mut bob2 = connect_persistent(BROKER_ADDR, &bob_id, "bob", timeout).await?;
            let session_present = bob2.connack().session_present;
            let fresh = single_status(&bob2.subscribe(&shared, QoS::AtLeastOnce).await?)?;

            let mut alice = connect(
                BROKER_ADDR,
                &format!("issue558-disabled-alice-{}", uuid::Uuid::new_v4().simple()),
                "alice",
                timeout,
            )
            .await?;
            let alice_ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
            if alice_ack != SubscribeAckReason::GrantedQos1 {
                bail!("control: alice's SUBSCRIBE was not granted: {alice_ack:?}");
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
                "issue558-reauth-disabled: session_present={session_present}, fresh sub={fresh:?}, \
                 publishes={MSG_COUNT} -> alice={alice_count}, bob={bob_count}"
            );

            if alice_count != MSG_COUNT {
                bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
            }
            if !session_present {
                bail!("control broken: session_present = 0, the restore path never ran");
            }
            if fresh != SubscribeAckReason::UnspecifiedError {
                bail!("control broken: fresh bob shared SUBSCRIBE answered {fresh:?}, expected 0x80");
            }
            if bob_count != MSG_COUNT {
                bail!(
                    "reauthorize_on_restore = false did not restore legacy behavior: bob received \
                     {bob_count}/{MSG_COUNT}, expected {MSG_COUNT}/{MSG_COUNT} with pruning disabled"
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
