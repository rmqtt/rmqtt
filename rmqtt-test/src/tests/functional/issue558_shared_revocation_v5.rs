//! GitHub issue #558, phase 3 — what a revoked-but-restored member costs the
//! *group*, not just the confidentiality of the topic.
//!
//! `issue558_restore_shared_v5.rs` pins the basic gap: a persisted shared
//! subscription is rebuilt from sled without an ACL check, so a client whose
//! grant was removed before the restart keeps receiving. This module turns that
//! into the impact the report actually claims ("shared load balancing gives the
//! only copy to a revoked member; the authorized consumer loses the work item")
//! and adds the documented remediation as a positive control:
//!
//! * `..._revoked_member_splits_shared_load_v5` — a freshly authorized member
//!   (`carol`) joins the same group after the restart. The group still delivers
//!   exactly one copy per message, but round-robin hands half of them to `bob`,
//!   whose grant is gone. ExpectedFail until restore-time re-authorization
//!   lands (follow-up 1 of #557).
//! * `..._revoked_offline_member_banks_shared_messages_v5` — `bob` never
//!   reconnects. The restored membership alone is enough for the broker to
//!   *bank* every shared message in his offline queue, and he drains them on
//!   reconnect without ever sending a SUBSCRIBE under the new rules. ExpectedFail
//!   for the same reason.
//! * `..._clean_start_reconnect_drops_stale_shared_member_v5` — the documented
//!   remediation (`clean_start = 1`, i.e. the `DELETE /api/v1/clients/{id}`
//!   effect): the stale session is discarded, `carol` gets all four copies and
//!   `bob` none. Green today and must stay green; that is what makes the two
//!   ExpectedFail cases readable as a defect instead of a broken fixture.
//!
//! Fixtures: the same pair as phase 2 — `configs/issue558-restore-granted`
//! (MQTT 1913) and `configs/issue558-restore-revoked` (also 1913, same sled
//! store: the rebuild drops every persisted session whose `local_addr` has no
//! matching listener config, `rmqtt_session_storage:703`). The revoked rule set
//! entitles `carol` to the inner filter on purpose, so the group has an
//! authorized member that can lose work to `bob`.
//!
//! Each case starts from the *granted* fixture explicitly: the scheduler only
//! switches broker config at (sub-)suite boundaries, while these cases switch
//! to the revoked twin mid-test.

use std::time::{Duration, Instant};

use anyhow::bail;
use bytestring::ByteString;

use rmqtt_codec::v5::SubscribeAckReason;

use crate::framework::context::TestContext;
use crate::framework::testcase::{Expectation, TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;

const SUITE: &str = "functional_v5";
const BROKER_ADDR: &str = "127.0.0.1:1913";
const MSG_COUNT: u32 = 4;

fn granted_config() -> Option<std::path::PathBuf> {
    Some(crate::tests::config_path("issue558-restore-granted"))
}

/// Run an async body on a fresh runtime and map it onto a `TestResult`.
fn run<'a>(name: &str, fut: impl std::future::Future<Output = anyhow::Result<()>> + 'a) -> TestResult {
    let start = Instant::now();
    let rt = tokio::runtime::Runtime::new().unwrap();
    match rt.block_on(fut) {
        Ok(()) => TestResult::passed(name, SUITE, start.elapsed()),
        Err(e) => TestResult::failed(name, SUITE, start.elapsed(), e.to_string()),
    }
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

/// Connect as a named user and let the broker discard any stored session.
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

/// Drain up to `cap` deliveries, stopping at the first idle window.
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

fn single_status(ack: &crate::mqtt::v5::client::SubscribeAck) -> anyhow::Result<SubscribeAckReason> {
    match ack.status.as_slice() {
        [one] => Ok(*one),
        other => bail!("expected exactly one SUBACK status, got {other:?}"),
    }
}

/// Restart the managed broker onto one of the two fixtures and wait for it.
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

/// Phase 1: `bob` subscribes the shared filter while the grant is in place,
/// then leaves. `rmqtt-session-storage` persists the subscription to sled.
///
/// Returns `(bob_client_id, inner_filter, shared_filter, publish_topic)` with a
/// per-run `uid` in all of them, so parallel/reruns of the shared store cannot
/// interfere.
async fn persist_shared_subscription(
    ctx: &TestContext,
    connect_timeout: Duration,
) -> anyhow::Result<(String, String, String, String)> {
    switch_to(ctx, "issue558-restore-granted").await?;

    let uid = uuid::Uuid::new_v4().simple().to_string();
    let bob_id = format!("issue558-shared-bob-{uid}");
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
    // sled runs in HighThroughput mode (~500ms flush); the restart below is a
    // hard kill, so give the OfflineMessage hook time to persist.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    Ok((bob_id, inner, shared, topic))
}

/// Phase 2: restart onto the revoked rule set over the same sled store, then
/// let `rebuild_offline_sessions` (BeforeStartup) settle.
async fn switch_to_revoked(ctx: &TestContext) -> anyhow::Result<()> {
    switch_to(ctx, "issue558-restore-revoked").await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    Ok(())
}

/// 1) The report's impact: with an authorized member in the group, the stale
///    member still takes its round-robin share of the one-copy-per-message
///    work stream.
pub struct Issue558RevokedMemberSplitsSharedLoadV5Test;

impl TestCase for Issue558RevokedMemberSplitsSharedLoadV5Test {
    fn name(&self) -> &str {
        "issue558_revoked_member_splits_shared_load_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        granted_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(BROKER_ADDR)
    }

    fn expectation(&self) -> Expectation {
        Expectation::ExpectedFail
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
            let (bob_id, inner, shared, topic) = persist_shared_subscription(ctx, timeout).await?;
            switch_to_revoked(ctx).await?;

            // Bob comes back with session_present = 1 and no SUBSCRIBE at all.
            let mut bob = connect_persistent(BROKER_ADDR, &bob_id, "bob", timeout).await?;
            let session_present = bob.connack().session_present;

            // Carol is entitled to the same inner filter under the new rules.
            let mut carol = connect(
                BROKER_ADDR,
                &format!("issue558-load-carol-{}", uuid::Uuid::new_v4().simple()),
                "carol",
                timeout,
            )
            .await?;
            let carol_ack = single_status(&carol.subscribe(&shared, QoS::AtLeastOnce).await?)?;

            let mut alice = connect(
                BROKER_ADDR,
                &format!("issue558-load-alice-{}", uuid::Uuid::new_v4().simple()),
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
            let alice_count = drain(&mut alice, idle, MSG_COUNT + 1).await;
            let carol_count = drain(&mut carol, idle, MSG_COUNT + 1).await;
            let bob_count = drain(&mut bob, idle, MSG_COUNT + 1).await;

            let _ = bob.disconnect().await;
            let _ = carol.disconnect().await;
            let _ = alice.disconnect().await;

            println!(
                "issue558-load: session_present={session_present}, carol fresh sub={carol_ack:?}, \
                 publishes={MSG_COUNT} -> alice(plain)={alice_count}, carol(authorized)={carol_count}, \
                 bob(revoked, restored)={bob_count}"
            );

            // Controls first: a pass for the wrong reason would only mean the
            // fixture or the delivery path is broken.
            if alice_count != MSG_COUNT {
                bail!(
                    "delivery path broken: the plain subscriber got {alice_count}/{MSG_COUNT}; \
                     fix the harness/fixture before reading the assertion below"
                );
            }
            if !session_present {
                bail!(
                    "phase 3: session_present = 0 for bob, so the restored subscription under test \
                     was never in the group (sled flush or session expiry ?)"
                );
            }
            if carol_ack != SubscribeAckReason::GrantedQos1 {
                bail!("carol's shared SUBSCRIBE was refused by the revoked rule set: {carol_ack:?}");
            }
            let group_total = bob_count + carol_count;
            if group_total != MSG_COUNT {
                bail!(
                    "shared group g delivered {group_total} copies of {MSG_COUNT} messages \
                     (bob={bob_count}, carol={carol_count}); exactly one per message expected"
                );
            }

            if bob_count > 0 {
                bail!(
                    "REPRODUCED issue #558: a member whose grant was removed before the restart \
                     took {bob_count}/{MSG_COUNT} of the group's single-copy work stream \
                     (carol, who is entitled to it, got only {carol_count}/{MSG_COUNT}); its \
                     restored subscription was registered without an ACL check"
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

/// 2) A revoked member does not even have to be online: the restored
///    membership is enough for the broker to bank shared messages in his
///    offline queue, which he drains on reconnect without re-subscribing.
pub struct Issue558RevokedOfflineMemberBanksSharedMessagesV5Test;

impl TestCase for Issue558RevokedOfflineMemberBanksSharedMessagesV5Test {
    fn name(&self) -> &str {
        "issue558_revoked_offline_member_banks_shared_messages_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        granted_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(BROKER_ADDR)
    }

    fn expectation(&self) -> Expectation {
        Expectation::ExpectedFail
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
            let (bob_id, inner, _shared, topic) = persist_shared_subscription(ctx, timeout).await?;
            switch_to_revoked(ctx).await?;

            // Bob stays away; only the rebuilt session is in the group.
            let mut alice = connect(
                BROKER_ADDR,
                &format!("issue558-bank-alice-{}", uuid::Uuid::new_v4().simple()),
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
                alice.publish(&topic, format!("banked-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
            }
            let alice_count = drain(&mut alice, Duration::from_secs(1), MSG_COUNT + 1).await;
            let _ = alice.disconnect().await;
            if alice_count != MSG_COUNT {
                bail!(
                    "delivery path broken: the plain subscriber got {alice_count}/{MSG_COUNT}; \
                     fix the harness/fixture before reading the assertion below"
                );
            }

            // Nothing was online in group `g`, so the group's copy could only
            // have been queued for the persisted member.
            let mut bob = connect_persistent(BROKER_ADDR, &bob_id, "bob", timeout).await?;
            let session_present = bob.connack().session_present;
            let bob_count = drain(&mut bob, Duration::from_secs(1), MSG_COUNT + 1).await;
            let _ = bob.disconnect().await;

            println!(
                "issue558-bank: session_present={session_present}, publishes={MSG_COUNT} -> \
                 alice(plain)={alice_count}, bob(offline restored)={bob_count}"
            );

            if !session_present {
                bail!(
                    "phase 3: session_present = 0 for bob, so no restored subscription was \
                     pending (sled flush or session expiry ?)"
                );
            }
            if bob_count > 0 {
                bail!(
                    "REPRODUCED issue #558: bob was offline for the whole publish phase and his \
                     grant had been removed, yet the broker banked {bob_count}/{MSG_COUNT} shared \
                     messages for him and replayed them on resume - without a single SUBSCRIBE \
                     being checked against the new rules"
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

/// 3) Positive control / remediation: reconnecting with `clean_start = 1`
///    discards the stale session, so the entitled member gets all copies. Same
///    fixtures and same wiring as case 1 — only the reconnect flag differs.
pub struct Issue558CleanStartReconnectDropsStaleSharedMemberV5Test;

impl TestCase for Issue558CleanStartReconnectDropsStaleSharedMemberV5Test {
    fn name(&self) -> &str {
        "issue558_clean_start_reconnect_drops_stale_shared_member_v5"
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
            let (bob_id, inner, shared, topic) = persist_shared_subscription(ctx, timeout).await?;
            switch_to_revoked(ctx).await?;

            // clean_start = 1: the broker drops the persisted session (this is
            // the effect of `DELETE /api/v1/clients/{clientid}`), so bob has to
            // subscribe again - which the revoked rule set refuses.
            let mut bob = connect(BROKER_ADDR, &bob_id, "bob", timeout).await?;
            let session_present = bob.connack().session_present;
            let bob_fresh = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;

            let mut carol = connect(
                BROKER_ADDR,
                &format!("issue558-clean-carol-{}", uuid::Uuid::new_v4().simple()),
                "carol",
                timeout,
            )
            .await?;
            let carol_ack = single_status(&carol.subscribe(&shared, QoS::AtLeastOnce).await?)?;

            let mut alice = connect(
                BROKER_ADDR,
                &format!("issue558-clean-alice-{}", uuid::Uuid::new_v4().simple()),
                "alice",
                timeout,
            )
            .await?;
            let alice_ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;

            tokio::time::sleep(Duration::from_millis(300)).await;
            for i in 0..MSG_COUNT {
                alice.publish(&topic, format!("clean-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
            }

            let idle = Duration::from_secs(1);
            let alice_count = drain(&mut alice, idle, MSG_COUNT + 1).await;
            let carol_count = drain(&mut carol, idle, MSG_COUNT + 1).await;
            let bob_count = drain(&mut bob, idle, MSG_COUNT + 1).await;

            let _ = bob.disconnect().await;
            let _ = carol.disconnect().await;
            let _ = alice.disconnect().await;

            println!(
                "issue558-clean-start: session_present={session_present}, bob fresh sub={bob_fresh:?}, \
                 publishes={MSG_COUNT} -> alice(plain)={alice_count}, carol={carol_count}, bob={bob_count}"
            );

            if session_present {
                bail!("clean_start = 1 still reported session_present = 1 for bob");
            }
            if bob_fresh != SubscribeAckReason::UnspecifiedError {
                bail!(
                    "bob's fresh shared SUBSCRIBE answered {bob_fresh:?}, expected \
                     UnspecifiedError (0x80) from the revoked rule set"
                );
            }
            if carol_ack != SubscribeAckReason::GrantedQos1 {
                bail!("carol's shared SUBSCRIBE was refused: {carol_ack:?}");
            }
            if alice_ack != SubscribeAckReason::GrantedQos1 {
                bail!("alice's plain SUBSCRIBE was refused: {alice_ack:?}");
            }
            if alice_count != MSG_COUNT {
                bail!("plain subscriber got {alice_count}/{MSG_COUNT}");
            }
            if bob_count != 0 {
                bail!(
                    "bob still received {bob_count}/{MSG_COUNT} after a clean_start reconnect; \
                     the stale session was not discarded"
                );
            }
            if carol_count != MSG_COUNT {
                bail!(
                    "the entitled member got {carol_count}/{MSG_COUNT} although she is the only \
                     member of group g (bob={bob_count})"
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
