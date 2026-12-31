//! GitHub issue #558 — unified-reset expectations (MQTT v5), parallel to the
//! restore reproduction cases.
//!
//! Unified reset semantics: any rejected restored subscription (or auth
//! failure) clears the entire offline session, so the reconnect answers
//! `session_present = 0`, old subscriptions/queues are not restored, and the
//! client must re-subscribe.
//!
//! Cases (same fixtures `configs/issue558-restore-granted` /
//! `configs/issue558-restore-revoked`, MQTT 127.0.0.1:1913, one sled store):
//!
//! 1. `issue558_expected_restored_shared_member_denied_v5` — Bob's persisted
//!    shared subscription is rejected on restore: alice keeps 4/4, Bob gets
//!    0/4, `session_present = 0`, and a fresh SUBSCRIBE is refused 0x80.
//! 2. `issue558_expected_revoked_member_stops_stealing_shared_load_v5` — with
//!    entitled Carol in the same group, Bob's clear leaves Carol with all 4
//!    copies (single-copy stream no longer split).
//! 3. `issue558_expected_revoked_offline_member_banks_nothing_v5` — Bob never
//!    reconnects during the publish phase; the cleared session banks 0 shared
//!    messages, and resume replays nothing (`session_present = 0`).
//! 4. `issue558_expected_restored_plain_subscription_denied_v5` — the same
//!    expectation for a plain (non-shared) persisted subscription: Bob gets
//!    0/4 and `session_present = 0`.
//! 5. `issue558_expected_mixed_session_denied_resets_session_v5` — unified
//!    reset: Bob's mixed session (revoked shared + still-allowed `public/#`)
//!    is cleared as a whole (`session_present = 0`), neither old stream is
//!    replayed (0/8), and re-subscribing `public/#` works.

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

fn revoked_config() -> Option<std::path::PathBuf> {
    Some(crate::tests::config_path("issue558-restore-revoked"))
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

async fn drain(client: &mut MqttV5Client, idle: Duration, cap: u32) -> Vec<String> {
    let mut payloads = Vec::new();
    while (payloads.len() as u32) < cap {
        match client.recv_message_timeout(idle).await {
            Some(m) => payloads.push(String::from_utf8_lossy(&m.payload).to_string()),
            None => break,
        }
    }
    payloads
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

async fn switch_to_revoked(ctx: &TestContext) -> anyhow::Result<()> {
    switch_to(ctx, "issue558-restore-revoked").await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    Ok(())
}

/// Phase 1 shared subscription under the granted rules, disconnect, then
/// restart onto the revoked rules over the same sled store. Returns
/// `(bob_client_id, inner_filter, shared_filter, publish_topic)`.
async fn persist_shared_and_revoke(
    ctx: &TestContext,
    connect_timeout: Duration,
) -> anyhow::Result<(String, String, String, String)> {
    switch_to(ctx, "issue558-restore-granted").await?;

    let uid = uuid::Uuid::new_v4().simple().to_string();
    let bob_id = format!("issue558-exp-bob-{uid}");
    let inner = format!("secret/shared/{uid}/#");
    let shared = format!("$share/g/{inner}");
    let topic = format!("secret/shared/{uid}/canary");

    let mut bob = connect_persistent(BROKER_ADDR, &bob_id, "bob", connect_timeout).await?;
    if bob.connack().session_present {
        bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
    }
    let granted = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;
    if granted != SubscribeAckReason::GrantedQos1 {
        bail!("phase 1: bob's shared SUBSCRIBE was not granted: {granted:?}");
    }
    bob.disconnect().await?;
    tokio::time::sleep(Duration::from_millis(1500)).await;

    switch_to_revoked(ctx).await?;
    Ok((bob_id, inner, shared, topic))
}

/// 1) The restored shared member is pruned: Bob receives 0/4.
pub struct Issue558ExpectedRestoredSharedMemberDeniedV5Test;

impl TestCase for Issue558ExpectedRestoredSharedMemberDeniedV5Test {
    fn name(&self) -> &str {
        "issue558_expected_restored_shared_member_denied_v5"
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
            let (bob_id, inner, shared, topic) = persist_shared_and_revoke(ctx, timeout).await?;

            let mut bob2 = connect_persistent(BROKER_ADDR, &bob_id, "bob", timeout).await?;
            let session_present = bob2.connack().session_present;
            let refused = single_status(&bob2.subscribe(&shared, QoS::AtLeastOnce).await?)?;

            let mut alice = connect(
                BROKER_ADDR,
                &format!("issue558-exp-alice-{}", uuid::Uuid::new_v4().simple()),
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
            let alice_count = drain(&mut alice, idle, MSG_COUNT + 1).await.len() as u32;
            let bob_payloads = drain(&mut bob2, idle, MSG_COUNT + 1).await;
            let bob_count = bob_payloads.len() as u32;

            let _ = bob2.disconnect().await;
            let _ = alice.disconnect().await;

            println!(
                "issue558-expected(restored-shared): session_present={session_present}, \
                 fresh sub={refused:?}, publishes={MSG_COUNT} -> alice={alice_count}, bob={bob_count}"
            );

            if alice_count != MSG_COUNT {
                bail!("control broken: alice got {alice_count}/{MSG_COUNT}; fix the fixture first");
            }
            if refused != SubscribeAckReason::UnspecifiedError {
                bail!("control broken: fresh bob shared SUBSCRIBE answered {refused:?}, expected 0x80");
            }
            if session_present {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET: session_present = 1 after restore; a \
                     rejected restored subscription must clear the whole session (bob={bob_count})"
                );
            }
            if bob_count != 0 {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET: bob's revoked shared subscription was \
                     restored and delivered {bob_count}/{MSG_COUNT} messages (payloads={bob_payloads:?}); \
                     expected 0/4 after restore-time re-authorization"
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

/// 2) With an entitled peer in the group, Bob gets 0 and Carol takes 4/4.
pub struct Issue558ExpectedRevokedMemberStopsStealingSharedLoadV5Test;

impl TestCase for Issue558ExpectedRevokedMemberStopsStealingSharedLoadV5Test {
    fn name(&self) -> &str {
        "issue558_expected_revoked_member_stops_stealing_shared_load_v5"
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
            let (bob_id, inner, shared, topic) = persist_shared_and_revoke(ctx, timeout).await?;

            let mut bob = connect_persistent(BROKER_ADDR, &bob_id, "bob", timeout).await?;
            let session_present = bob.connack().session_present;

            let mut carol = connect(
                BROKER_ADDR,
                &format!("issue558-exp-carol-{}", uuid::Uuid::new_v4().simple()),
                "carol",
                timeout,
            )
            .await?;
            let carol_ack = single_status(&carol.subscribe(&shared, QoS::AtLeastOnce).await?)?;
            if carol_ack != SubscribeAckReason::GrantedQos1 {
                bail!("control: carol's shared SUBSCRIBE was not granted: {carol_ack:?}");
            }

            let mut alice = connect(
                BROKER_ADDR,
                &format!("issue558-exp-alice-{}", uuid::Uuid::new_v4().simple()),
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
                alice.publish(&topic, format!("load-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
            }
            let idle = Duration::from_secs(1);
            let alice_count = drain(&mut alice, idle, MSG_COUNT + 1).await.len() as u32;
            let bob_count = drain(&mut bob, idle, MSG_COUNT + 1).await.len() as u32;
            let carol_count = drain(&mut carol, idle, MSG_COUNT + 1).await.len() as u32;

            let _ = bob.disconnect().await;
            let _ = carol.disconnect().await;
            let _ = alice.disconnect().await;

            println!(
                "issue558-expected(shared-load): session_present={session_present}, \
                 publishes={MSG_COUNT} -> alice={alice_count}, carol={carol_count}, bob={bob_count}"
            );

            if alice_count != MSG_COUNT {
                bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
            }
            if session_present {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET: session_present = 1 for bob; a rejected \
                     restored subscription must clear the whole session \
                     (bob={bob_count}, carol={carol_count})"
                );
            }
            if bob_count != 0 || carol_count != MSG_COUNT {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET: the single-copy stream was split as \
                     bob(revoked)={bob_count}, carol(authorized)={carol_count} out of {MSG_COUNT}; \
                     expected bob=0, carol=4"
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

/// 3) The offline revoked member banks 0 messages and replays 0 on resume.
pub struct Issue558ExpectedRevokedOfflineMemberBanksNothingV5Test;

impl TestCase for Issue558ExpectedRevokedOfflineMemberBanksNothingV5Test {
    fn name(&self) -> &str {
        "issue558_expected_revoked_offline_member_banks_nothing_v5"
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
            let (bob_id, inner, _shared, topic) = persist_shared_and_revoke(ctx, timeout).await?;

            // Bob stays offline while Alice publishes.
            let mut alice = connect(
                BROKER_ADDR,
                &format!("issue558-exp-bank-alice-{}", uuid::Uuid::new_v4().simple()),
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
                alice.publish(&topic, format!("banked-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
            }
            let alice_count = drain(&mut alice, Duration::from_secs(1), MSG_COUNT + 1).await.len() as u32;
            let _ = alice.disconnect().await;
            if alice_count != MSG_COUNT {
                bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
            }

            // Bob reconnects after the publishes: resume must replay 0.
            let mut bob = connect_persistent(BROKER_ADDR, &bob_id, "bob", timeout).await?;
            let session_present = bob.connack().session_present;
            let bob_payloads = drain(&mut bob, Duration::from_secs(1), MSG_COUNT + 1).await;
            let bob_count = bob_payloads.len() as u32;
            let _ = bob.disconnect().await;

            println!(
                "issue558-expected(offline-bank): session_present={session_present}, \
                 publishes={MSG_COUNT} -> alice={alice_count}, bob={bob_count}"
            );

            if session_present {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET: session_present = 1 for bob after the \
                     publish phase; the revoked restored session must have been cleared"
                );
            }
            if bob_count != 0 {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET: the broker banked and replayed \
                     {bob_count}/{MSG_COUNT} shared messages for the offline revoked member \
                     (payloads={bob_payloads:?}); expected 0/4"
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

/// 4) A plain (non-shared) persisted subscription is pruned: Bob gets 0/4.
pub struct Issue558ExpectedRestoredPlainSubscriptionDeniedV5Test;

impl TestCase for Issue558ExpectedRestoredPlainSubscriptionDeniedV5Test {
    fn name(&self) -> &str {
        "issue558_expected_restored_plain_subscription_denied_v5"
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
            let bob_id = format!("issue558-exp-plain-bob-{uid}");
            let inner = format!("secret/shared/{uid}/#");
            let topic = format!("secret/shared/{uid}/canary");

            let mut bob = connect_persistent(BROKER_ADDR, &bob_id, "bob", timeout).await?;
            if bob.connack().session_present {
                bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
            }
            let granted = single_status(&bob.subscribe(&inner, QoS::AtLeastOnce).await?)?;
            if granted != SubscribeAckReason::GrantedQos1 {
                bail!("phase 1: bob's plain SUBSCRIBE was not granted: {granted:?}");
            }
            bob.disconnect().await?;
            tokio::time::sleep(Duration::from_millis(1500)).await;
            switch_to_revoked(ctx).await?;

            let mut bob2 = connect_persistent(BROKER_ADDR, &bob_id, "bob", timeout).await?;
            let session_present = bob2.connack().session_present;
            let refused = single_status(&bob2.subscribe(&inner, QoS::AtLeastOnce).await?)?;

            let mut alice = connect(
                BROKER_ADDR,
                &format!("issue558-exp-plain-alice-{}", uuid::Uuid::new_v4().simple()),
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
                alice.publish(&topic, format!("plain-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
            }
            let idle = Duration::from_secs(1);
            let alice_count = drain(&mut alice, idle, MSG_COUNT + 1).await.len() as u32;
            let bob_payloads = drain(&mut bob2, idle, MSG_COUNT + 1).await;
            let bob_count = bob_payloads.len() as u32;

            let _ = bob2.disconnect().await;
            let _ = alice.disconnect().await;

            println!(
                "issue558-expected(restored-plain): session_present={session_present}, \
                 fresh sub={refused:?}, publishes={MSG_COUNT} -> alice={alice_count}, bob={bob_count}"
            );

            if alice_count != MSG_COUNT {
                bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
            }
            if refused != SubscribeAckReason::UnspecifiedError {
                bail!("control broken: fresh bob plain SUBSCRIBE answered {refused:?}, expected 0x80");
            }
            if session_present {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET: session_present = 1 after restore; a \
                     revoked restored subscription must clear the whole session (bob={bob_count})"
                );
            }
            if bob_count != 0 {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET: bob's revoked *plain* subscription was \
                     restored and delivered {bob_count}/{MSG_COUNT} messages \
                     (payloads={bob_payloads:?}); expected 0/4"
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

/// 5) Mixed session under unified reset: the whole session (subscriptions and
///    offline queue) is cleared; re-subscribing `public/#` works.
pub struct Issue558ExpectedMixedSessionDeniedResetsSessionV5Test;

impl TestCase for Issue558ExpectedMixedSessionDeniedResetsSessionV5Test {
    fn name(&self) -> &str {
        "issue558_expected_mixed_session_denied_resets_session_v5"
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
            let bob_id = format!("issue558-exp-mixed-bob-{uid}");
            let inner = format!("secret/shared/{uid}/#");
            let shared = format!("$share/g/{inner}");
            let public_filter = format!("public/{uid}/#");
            let secret_topic = format!("secret/shared/{uid}/canary");
            let public_topic = format!("public/{uid}/canary");

            let mut bob = connect_persistent(BROKER_ADDR, &bob_id, "bob", timeout).await?;
            if bob.connack().session_present {
                bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
            }
            let grant_shared = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;
            if grant_shared != SubscribeAckReason::GrantedQos1 {
                bail!("phase 1: bob's shared SUBSCRIBE was not granted: {grant_shared:?}");
            }
            let grant_public = single_status(&bob.subscribe(&public_filter, QoS::AtLeastOnce).await?)?;
            if grant_public != SubscribeAckReason::GrantedQos1 {
                bail!("phase 1: bob's public SUBSCRIBE was not granted: {grant_public:?}");
            }
            bob.disconnect().await?;
            tokio::time::sleep(Duration::from_millis(1500)).await;
            switch_to_revoked(ctx).await?;

            // Alice publishes both streams while Bob is still offline; the
            // cleared session must not bank/replay any of it.
            let mut alice = connect(
                BROKER_ADDR,
                &format!("issue558-exp-mixed-alice-{}", uuid::Uuid::new_v4().simple()),
                "alice",
                timeout,
            )
            .await?;
            for filter in [&inner, &public_filter] {
                let ack = single_status(&alice.subscribe(filter, QoS::AtLeastOnce).await?)?;
                if ack != SubscribeAckReason::GrantedQos1 {
                    bail!("control: alice's SUBSCRIBE to {filter} was refused: {ack:?}");
                }
            }

            tokio::time::sleep(Duration::from_millis(300)).await;
            for i in 0..MSG_COUNT {
                alice
                    .publish(&secret_topic, format!("secret-{i}").as_bytes(), QoS::AtLeastOnce, false)
                    .await?;
                alice
                    .publish(&public_topic, format!("public-{i}").as_bytes(), QoS::AtLeastOnce, false)
                    .await?;
            }

            let idle = Duration::from_secs(1);
            let alice_payloads = drain(&mut alice, idle, MSG_COUNT * 2 + 1).await;

            let mut bob2 = connect_persistent(BROKER_ADDR, &bob_id, "bob", timeout).await?;
            let session_present = bob2.connack().session_present;
            let bob_old_payloads = drain(&mut bob2, idle, MSG_COUNT * 2 + 1).await;

            let refused = single_status(&bob2.subscribe(&shared, QoS::AtLeastOnce).await?)?;
            if refused != SubscribeAckReason::UnspecifiedError {
                bail!("control broken: fresh bob shared SUBSCRIBE answered {refused:?}, expected 0x80");
            }
            let regranted = single_status(&bob2.subscribe(&public_filter, QoS::AtLeastOnce).await?)?;
            if regranted != SubscribeAckReason::GrantedQos1 {
                bail!("re-subscribing `public/{uid}/#` after the reset was refused: {regranted:?}");
            }
            alice.publish(&public_topic, b"public-after-0".as_slice(), QoS::AtLeastOnce, false).await?;
            let bob_new_payloads = drain(&mut bob2, idle, 2).await;

            let _ = bob2.disconnect().await;
            let _ = alice.disconnect().await;

            let alice_secret = alice_payloads.iter().filter(|p| p.starts_with("secret-")).count() as u32;
            let alice_public = alice_payloads.iter().filter(|p| p.starts_with("public-")).count() as u32;
            let bob_old_secret = bob_old_payloads.iter().filter(|p| p.starts_with("secret-")).count() as u32;
            let bob_old_public = bob_old_payloads.iter().filter(|p| p.starts_with("public-")).count() as u32;

            println!(
                "issue558-expected(mixed): session_present={session_present}, \
                 publishes={MSG_COUNT}x2 -> alice(secret={alice_secret}, public={alice_public}), \
                 bob(old secret={bob_old_secret}, old public={bob_old_public}), \
                 bob new={bob_new_payloads:?}"
            );

            if alice_secret != MSG_COUNT || alice_public != MSG_COUNT {
                bail!(
                    "control broken: alice got secret={alice_secret}/{MSG_COUNT}, \
                     public={alice_public}/{MSG_COUNT}"
                );
            }
            if session_present {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET (mixed): session_present = 1 for bob; a \
                     rejected restored subscription must clear the whole session"
                );
            }
            if bob_old_secret != 0 || bob_old_public != 0 {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET (mixed): old queued payloads were replayed \
                     (secret={bob_old_secret}, public={bob_old_public}); expected 0/8"
                );
            }
            if !bob_new_payloads.iter().any(|p| p == "public-after-0") {
                bail!(
                    "after re-subscribing `public/#` on the reset session, bob did not receive \
                     the new publish (payloads={bob_new_payloads:?})"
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
