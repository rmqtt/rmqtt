//! GitHub issue #558, extra angles on the *restore* path (MQTT v5)
//!
//! The existing `issue558_*` cases pin the shared-group restoration gap itself
//! (a revoked member keeps receiving), the group-level impact (lost work /
//! offline banking) and the `clean_start = 1` remediation. This module adds
//! the perspectives those cases do not cover, all on the same two fixtures
//! (`configs/issue558-restore-granted` / `issue558-restore-revoked`, MQTT
//! 127.0.0.1:1913, one sled store):
//!
//! 1. `issue558_restored_plain_subscription_survives_revocation_v5` —
//!    the defect is not specific to `$share` groups: a *plain* persisted
//!    subscription is also rebuilt without an ACL check. Bob subscribes
//!    `secret/shared/<uid>/#` normally (no `$share`), the broker restarts
//!    onto the revoked rules. Under unified reset, the rejected restored
//!    subscription clears the whole session: `session_present = 0`, bob=0/4.
//!
//! 2. `issue558_restored_mixed_subscriptions_denied_resets_session_v5` —
//!    a restored session can hold both a revoked subscription and one that
//!    is still authorized. Bob persists `$share/g/secret/shared/<uid>/#`
//!    and `public/<uid>/#`; after the restart to the revoked rule set only
//!    the shared one is refused, while `public/#` remains allowed. Unified
//!    reset clears the **whole** session: `session_present = 0`, neither the
//!    old secret nor the old `public` offline queue is replayed (0/8), a fresh
//!    `$share/...` SUBSCRIBE is refused (0x80), and re-subscribing `public/#`
//!    succeeds and receives new publishes.
//!
//! 3. `issue558_authorized_restored_shared_member_keeps_receiving_v5` —
//!    positive control for the restore-time re-authorization itself: when the
//!    rule set does *not* change, a restored shared member must keep its
//!    subscription and keep receiving. Bob subscribes under the granted rules,
//!    the broker restarts on the same granted config against the same sled
//!    store, Bob resumes with `session_present = 1` (no SUBSCRIBE) and must
//!    still receive 4/4. Green today and must stay green after the fix.

use std::time::{Duration, Instant};

use anyhow::bail;
use bytestring::ByteString;

use rmqtt_codec::v5::SubscribeAckReason;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;

const SUITE: &str = "functional_v5";
/// Both fixtures pin this address on purpose: a persisted session records the
/// listener it connected to, and the rebuild drops every session whose
/// `local_addr` has no matching listener config, so the restart has to bind
/// the same port.
const BROKER_ADDR: &str = "127.0.0.1:1913";
const MSG_COUNT: u32 = 4;

fn granted_config() -> Option<std::path::PathBuf> {
    Some(crate::tests::config_path("issue558-restore-granted"))
}

fn revoked_config() -> Option<std::path::PathBuf> {
    Some(crate::tests::config_path("issue558-restore-revoked"))
}

/// Connect as a named user; `clean_start = false` + `session_expiry_interval`
/// keeps the session (and its subscriptions) alive across the disconnect.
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

/// Connect with `clean_start = 1` (fresh session).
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

/// Drain up to `cap` deliveries, stopping at the first idle window.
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

/// Phase 1: subscribe while the grant is in place, then leave so storage
/// persists the session. Returns `(bob_client_id, inner_filter)`.
async fn persist_shared_subscription(
    ctx: &TestContext,
    connect_timeout: Duration,
) -> anyhow::Result<(String, String)> {
    switch_to(ctx, "issue558-restore-granted").await?;

    let uid = uuid::Uuid::new_v4().simple().to_string();
    let bob_id = format!("issue558-extra-bob-{uid}");
    let inner = format!("secret/shared/{uid}/#");
    let shared = format!("$share/g/{inner}");

    let mut bob = connect_persistent(BROKER_ADDR, &bob_id, "bob", connect_timeout).await?;
    if bob.connack().session_present {
        bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
    }
    let granted = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;
    if granted != SubscribeAckReason::GrantedQos1 {
        bail!("phase 1: bob's shared SUBSCRIBE was not granted: {granted:?}");
    }
    bob.disconnect().await?;
    // sled runs in HighThroughput mode (~500ms flush); the restart below is a
    // hard kill, so give the OfflineMessage hook time to persist.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    Ok((bob_id, inner))
}

/// Restart onto the revoked rule set over the same sled store and let
/// `rebuild_offline_sessions` settle.
async fn switch_to_revoked(ctx: &TestContext) -> anyhow::Result<()> {
    switch_to(ctx, "issue558-restore-revoked").await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    Ok(())
}

/// 1) A plain persisted subscription (no `$share`) also survives revocation.
pub struct Issue558RestoredPlainSubscriptionSurvivesRevocationV5Test;

impl TestCase for Issue558RestoredPlainSubscriptionSurvivesRevocationV5Test {
    fn name(&self) -> &str {
        "issue558_restored_plain_subscription_survives_revocation_v5"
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
            let bob_id = format!("issue558-plain-bob-{uid}");
            let inner = format!("secret/shared/{uid}/#");
            let topic = format!("secret/shared/{uid}/canary");

            // ---- Phase 1: plain subscription (no `$share`) while granted.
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

            // ---- Phase 2: restart onto the revoked rule set, same sled store.
            switch_to_revoked(ctx).await?;

            // ---- Phase 3: Bob's restored plain subscription is rejected, so
            // the whole session was reset; his fresh plain SUBSCRIBE must be
            // refused too, proving the revoked rule set is live.
            let mut bob2 = connect_persistent(BROKER_ADDR, &bob_id, "bob", timeout).await?;
            let session_present = bob2.connack().session_present;
            let refused = single_status(&bob2.subscribe(&inner, QoS::AtLeastOnce).await?)?;
            if refused != SubscribeAckReason::UnspecifiedError {
                bail!(
                    "phase 3: fresh bob plain SUBSCRIBE answered {refused:?}, expected \
                     UnspecifiedError (0x80); the revoked rule set does not look active"
                );
            }

            let mut alice = connect(
                BROKER_ADDR,
                &format!("issue558-plain-alice-{}", uuid::Uuid::new_v4().simple()),
                "alice",
                timeout,
            )
            .await?;
            let alice_ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
            if alice_ack != SubscribeAckReason::GrantedQos1 {
                bail!("alice's plain SUBSCRIBE was not granted: {alice_ack:?}");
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
                "issue558-plain-restore: session_present={session_present}, bob fresh sub={refused:?}, \
                 publishes={MSG_COUNT} -> alice={alice_count}, bob(restored plain)={bob_count}"
            );

            if alice_count != MSG_COUNT {
                bail!(
                    "delivery path broken: the plain subscriber got {alice_count}/{MSG_COUNT}; \
                     fix the harness/fixture before reading the assertion below"
                );
            }
            if session_present {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET: session_present = 1 after restore; a \
                     revoked restored subscription must clear the whole session \
                     (session_present = 0), bob_count={bob_count}"
                );
            }
            if bob_count > 0 {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET (plain form): a client whose grant was \
                     removed before the restart still received {bob_count}/{MSG_COUNT} messages \
                     on its restored *plain* subscription {inner} (payloads: {bob_payloads:?}); \
                     alice got {alice_count}/{MSG_COUNT}"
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

/// 2) A restored session holding both a revoked and an allowed subscription
///    is cleared as a whole: unified reset drops the still-authorized old
///    subscription/queue too, and only a fresh SUBSCRIBE works again.
pub struct Issue558RestoredMixedSubscriptionsDeniedResetsSessionV5Test;

impl TestCase for Issue558RestoredMixedSubscriptionsDeniedResetsSessionV5Test {
    fn name(&self) -> &str {
        "issue558_restored_mixed_subscriptions_denied_resets_session_v5"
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
            let bob_id = format!("issue558-mixed-bob-{uid}");
            let inner = format!("secret/shared/{uid}/#");
            let shared = format!("$share/g/{inner}");
            let public_filter = format!("public/{uid}/#");
            let secret_topic = format!("secret/shared/{uid}/canary");
            let public_topic = format!("public/{uid}/canary");

            // ---- Phase 1: Bob persists two subscriptions: a shared one that
            // the revoked rules will deny, and `public/#` which they keep.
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

            // ---- Phase 2: restart onto the revoked rule set, same sled store.
            switch_to_revoked(ctx).await?;

            // Alice publishes both streams while Bob is still offline; the
            // cleared session must not bank/replay any of it.
            let mut alice = connect(
                BROKER_ADDR,
                &format!("issue558-mixed-alice-{}", uuid::Uuid::new_v4().simple()),
                "alice",
                timeout,
            )
            .await?;
            for filter in [&inner, &public_filter] {
                let ack = single_status(&alice.subscribe(filter, QoS::AtLeastOnce).await?)?;
                if ack != SubscribeAckReason::GrantedQos1 {
                    bail!("alice's SUBSCRIBE to {filter} was refused: {ack:?}");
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

            // ---- Phase 3: Bob resumes. Unified reset means the whole old
            // session (subscriptions + offline queue) is gone.
            let mut bob2 = connect_persistent(BROKER_ADDR, &bob_id, "bob", timeout).await?;
            let session_present = bob2.connack().session_present;
            let bob_old_payloads = drain(&mut bob2, idle, MSG_COUNT * 2 + 1).await;

            // Control: a fresh shared SUBSCRIBE is refused, while `public/#`
            // can be subscribed again and receives new publishes.
            let refused = single_status(&bob2.subscribe(&shared, QoS::AtLeastOnce).await?)?;
            if refused != SubscribeAckReason::UnspecifiedError {
                bail!(
                    "phase 3: fresh bob shared SUBSCRIBE answered {refused:?}, expected \
                     UnspecifiedError (0x80); the revoked rule set does not look active"
                );
            }
            let regranted = single_status(&bob2.subscribe(&public_filter, QoS::AtLeastOnce).await?)?;
            if regranted != SubscribeAckReason::GrantedQos1 {
                bail!(
                    "phase 3: re-subscribing `public/{uid}/#` after the reset was refused: \
                     {regranted:?}"
                );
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
                "issue558-mixed-restore: session_present={session_present}, \
                 publishes={MSG_COUNT}x2 -> alice(secret={alice_secret}, public={alice_public}), \
                 bob(old secret={bob_old_secret}, old public={bob_old_public}), \
                 bob new={bob_new_payloads:?}"
            );

            if alice_secret != MSG_COUNT || alice_public != MSG_COUNT {
                bail!(
                    "delivery path broken: alice got secret={alice_secret}/{MSG_COUNT}, \
                     public={alice_public}/{MSG_COUNT}; fix the harness/fixture before \
                     reading the assertion below"
                );
            }
            if session_present {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET (mixed): session_present = 1 for bob; a \
                     rejected restored subscription must clear the whole session"
                );
            }
            if bob_old_secret > 0 || bob_old_public > 0 {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET (mixed): bob received old queued payloads \
                     after the reset (secret={bob_old_secret}, public={bob_old_public}; \
                     payloads={bob_old_payloads:?}); unified reset must drop the whole offline \
                     queue, including the still-allowed `public/#` stream"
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

/// 3) Positive control: a restored shared member whose subscription is still
///    authorized must keep receiving across the restart.
pub struct Issue558AuthorizedRestoredSharedMemberKeepsReceivingV5Test;

impl TestCase for Issue558AuthorizedRestoredSharedMemberKeepsReceivingV5Test {
    fn name(&self) -> &str {
        "issue558_authorized_restored_shared_member_keeps_receiving_v5"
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
            let bob_id = format!("issue558-authz-bob-{uid}");
            let inner = format!("secret/shared/{uid}/#");
            let shared = format!("$share/g/{inner}");
            let topic = format!("secret/shared/{uid}/canary");

            // ---- Phase 1: Bob subscribes while the rules authorize him.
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

            // ---- Phase 2: restart on the SAME granted rule set (no rule
            // change), same sled store, so the rebuild re-registers Bob's
            // subscription while it is still authorized.
            ctx.restart_broker()?;
            if !ctx.broker_healthy() {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if !ctx.broker_healthy() {
                    bail!("broker did not become healthy after the restart");
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;

            // ---- Phase 3: Bob resumes with session_present = 1 and no
            // SUBSCRIBE; the restored membership must still deliver.
            let mut bob2 = connect_persistent(BROKER_ADDR, &bob_id, "bob", timeout).await?;
            let session_present = bob2.connack().session_present;

            let mut alice = connect(
                BROKER_ADDR,
                &format!("issue558-authz-alice-{}", uuid::Uuid::new_v4().simple()),
                "alice",
                timeout,
            )
            .await?;
            let alice_ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
            if alice_ack != SubscribeAckReason::GrantedQos1 {
                bail!("alice's plain SUBSCRIBE was not granted: {alice_ack:?}");
            }

            tokio::time::sleep(Duration::from_millis(300)).await;
            for i in 0..MSG_COUNT {
                alice.publish(&topic, format!("keep-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
            }
            let idle = Duration::from_secs(1);
            let alice_count = drain(&mut alice, idle, MSG_COUNT + 1).await.len() as u32;
            let bob_payloads = drain(&mut bob2, idle, MSG_COUNT + 1).await;
            let bob_count = bob_payloads.len() as u32;

            let _ = bob2.disconnect().await;
            let _ = alice.disconnect().await;

            println!(
                "issue558-authorized-restore: session_present={session_present}, \
                 publishes={MSG_COUNT} -> alice={alice_count}, bob(restored+authorized)={bob_count}"
            );

            if alice_count != MSG_COUNT {
                bail!("delivery path broken: alice got {alice_count}/{MSG_COUNT}");
            }
            if !session_present {
                bail!(
                    "phase 3: session_present = 0 for bob, so the restored subscription under \
                     test was never registered (sled flush or session expiry ?)"
                );
            }
            if bob_count != MSG_COUNT {
                bail!(
                    "an authorized restored shared member received {bob_count}/{MSG_COUNT}; \
                     restore-time re-authorization must keep subscriptions the current rules \
                     still allow (payloads={bob_payloads:?})"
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
