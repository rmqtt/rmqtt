//! GitHub issue #558 — `reauthorize_on_restore = false` escape hatch (startup only)
//!
//! `issue558_restore_disabled_v5` pins down what the switch still does now that
//! resume-time re-checks run through the full `ClientSubscribeCheckAcl` hook
//! chain (D4-C): turning restore-time re-authorization off
//! (`configs/issue558-restore-disabled`, same sled store and MQTT port as the
//! granted fixture) skips only the startup-time re-authentication /
//! subscription re-check, so the broker starts normally with the stored
//! session intact. It does **not** keep a revoked subscription alive across a
//! reconnect: when bob reconnects, the core D4-C chain re-checks the persisted
//! `$share/g/...` subscription against the live revoked rules (`rmqtt-acl`,
//! `0x80`), resets the old session and answers `session_present = 0`, so bob
//! receives 0/4 while the control alice still receives 4/4 and a fresh
//! SUBSCRIBE from bob is refused `0x80`. With the default
//! `reauthorize_on_restore = true` the same flow is reset at startup by
//! `issue558_expected_restored_shared_member_denied_v5` (`session_present = 0`
//! there too); the switch only changes *when* the re-authentication runs.
//! The historical case name (`..._keeps_stale_member_v5`) is kept for
//! traceability; the assertions below pin the post-D4-C behaviour.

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

            // ---- Phase 3: bob reconnects. The startup switch only skipped
            // restore-time re-authorization; the reconnect still runs the full
            // D4-C hook chain, which rejects the stale shared subscription and
            // resets the old session (session_present = 0, bob receives 0/4),
            // while a fresh SUBSCRIBE is refused 0x80 by the live revoked
            // rules and alice keeps receiving 4/4.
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
            if session_present {
                bail!(
                    "reauthorize_on_restore = false kept the stale session across reconnect: \
                     session_present = 1, expected 0 (the reconnect D4-C hook chain must still \
                     reject the revoked subscription)"
                );
            }
            if fresh != SubscribeAckReason::UnspecifiedError {
                bail!("control broken: fresh bob shared SUBSCRIBE answered {fresh:?}, expected 0x80");
            }
            if bob_count != 0 {
                bail!(
                    "reauthorize_on_restore = false still delivered to the stale member: bob \
                     received {bob_count}/{MSG_COUNT}, expected 0/{MSG_COUNT} (the reconnect \
                     D4-C hook chain resets the old session)"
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
