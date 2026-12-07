//! GitHub issue #558, phase 2 — a *persisted* shared subscription survives an
//! ACL revocation (MQTT v5)
//!
//! `issue558_acl_shared_v5.rs` covers the live path: since `770773ae`
//! (`rmqtt-acl` registered `immutable = true`) the reload endpoint answers 503,
//! so an operator can no longer reach the "revocation that silently does not
//! apply" state through the API. What remains open is the *restore* path:
//!
//! * `rmqtt-session-storage` rebuilds persisted subscriptions at startup with a
//!   direct `router.add(tf, id, opts)` (`rmqtt-plugins/rmqtt-session-storage/
//!   src/lib.rs`, the issue #475 fix) and never consults
//!   `client_subscribe_check_acl`;
//! * a client that reconnects with `clean_start = 0` sees
//!   `session_present = 1` and therefore never re-sends SUBSCRIBE, so the ACL
//!   is not asked a second time either.
//!
//! Net effect: a client whose grant was removed keeps its place in the shared
//! group across a restart, and - because shared delivery selects exactly one
//! member - it can still consume the only copy of a work item.
//!
//! This case reproduces that end to end:
//!
//! 1. `configs/issue558-restore-granted` (MQTT 1913): bob subscribes
//!    `$share/g/secret/shared/<uid>/#` with `clean_start = 0` and
//!    `session_expiry_interval = 3600`, then disconnects. The subscription is
//!    persisted to sled.
//! 2. The broker is restarted onto `configs/issue558-restore-revoked` - same
//!    node id, same listener address, **same sled directory** - where bob holds
//!    only `public/#`. (The address has to match: the rebuild drops every
//!    persisted session whose `local_addr` has no listener config.)
//! 3. bob reconnects with `clean_start = 0`: `session_present = 1`, no
//!    SUBSCRIBE. His fresh SUBSCRIBE on the same filter *is* refused (0x80),
//!    which proves the new rule set is live and that the delivery below is not
//!    a stale-config artefact.
//! 4. alice (allowed `#`) publishes 4 messages on the plain filter. She gets
//!    her own 4 copies; bob must get none.
//!
//! The last assertion is the expected-fail: until restore-time re-authorization
//! lands (follow-up 1 of #557) bob receives all 4. The case declares
//! `Expectation::ExpectedFail`, so the reproduction shows up as EXPECTED-FAIL
//! with its diagnostics in the log rather than as a suite failure, and turns
//! into UNEXPECTED-PASS the moment the fix is in - at which point this comment
//! and the expectation should be dropped.

use std::time::{Duration, Instant};

use anyhow::bail;
use bytestring::ByteString;

use rmqtt_codec::v5::SubscribeAckReason;

use crate::framework::context::TestContext;
use crate::framework::testcase::{Expectation, TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;

const SUITE: &str = "functional_v5";
/// Both fixtures pin this address on purpose: a persisted session records the
/// listener it connected to, and the rebuild drops every session whose
/// `local_addr` has no matching listener config (`rmqtt_session_storage:703`),
/// so phase 2 has to bind the *same* port as phase 1.
const BROKER_ADDR: &str = "127.0.0.1:1913";
const MSG_COUNT: u32 = 4;

fn granted_config() -> Option<std::path::PathBuf> {
    Some(crate::tests::config_path("issue558-restore-granted"))
}

fn revoked_config() -> std::path::PathBuf {
    crate::tests::config_path("issue558-restore-revoked")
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

async fn connect(
    addr: &str,
    client_id: &str,
    username: &str,
    timeout: Duration,
) -> anyhow::Result<MqttV5Client> {
    MqttV5Client::connect_with_options(
        addr,
        client_id,
        timeout,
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

pub struct Issue558RestoredSharedMemberSurvivesRevocationV5Test;

impl TestCase for Issue558RestoredSharedMemberSurvivesRevocationV5Test {
    fn name(&self) -> &str {
        "issue558_restored_shared_member_survives_revocation_v5"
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
        // Restarting the broker is the whole point: without a managed broker
        // (`--no-broker`) there is nothing to restart.
        if !ctx.has_broker() {
            return TestResult::skipped(
                self.name(),
                SUITE,
                start.elapsed(),
                "no broker managed by this context (--no-broker mode)",
            );
        }

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(async {
            // The scheduler only switches broker config at (sub-)suite
            // boundaries, and `issue558_shared_revocation_v5` leaves the broker
            // on the revoked twin: make sure phase 1 starts from the granted
            // rule set no matter what ran before this case.
            if let Some(granted) = granted_config() {
                ctx.ensure_broker_config(&granted, Some(BROKER_ADDR))?;
                if !ctx.broker_healthy() {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if !ctx.broker_healthy() {
                        bail!("broker not healthy after switching to the granted fixture");
                    }
                }
            }

            let timeout = ctx.config.connect_timeout;
            let uid = uuid::Uuid::new_v4().simple().to_string();
            let bob_id = format!("issue558-restore-bob-{uid}");
            let inner = format!("secret/shared/{uid}/#");
            let shared = format!("$share/g/{inner}");
            let topic = format!("secret/shared/{uid}/canary");

            // ---- Phase 1: subscribe while the grant is in place, then leave.
            let mut bob = connect_persistent(BROKER_ADDR, &bob_id, "bob", timeout).await?;
            if bob.connack().session_present {
                bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
            }
            let granted = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;
            if granted != SubscribeAckReason::GrantedQos1 {
                bail!("phase 1: bob's shared SUBSCRIBE was not granted: {granted:?}");
            }
            bob.disconnect().await?;
            // sled runs in HighThroughput mode (~500ms flush); the restart below
            // is a hard kill, so give the OfflineMessage hook time to persist.
            tokio::time::sleep(Duration::from_millis(1500)).await;

            // ---- Phase 2: restart onto the revoked rule set, same sled store.
            ctx.ensure_broker_config(&revoked_config(), Some(BROKER_ADDR))?;
            if !ctx.broker_healthy() {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if !ctx.broker_healthy() {
                    bail!("broker not healthy after switching to the revoked config");
                }
            }
            // Let `rebuild_offline_sessions` (BeforeStartup) settle.
            tokio::time::sleep(Duration::from_millis(500)).await;

            // ---- Phase 3: the revoked client comes back without re-subscribing.
            let mut bob2 = connect_persistent(BROKER_ADDR, &bob_id, "bob", timeout).await?;
            let session_present = bob2.connack().session_present;
            // The new rule set is live: a fresh SUBSCRIBE on the same filter is
            // refused. Anything else means the fixture did not switch, and the
            // delivery check below would prove nothing.
            let refused = single_status(&bob2.subscribe(&shared, QoS::AtLeastOnce).await?)?;
            if refused != SubscribeAckReason::UnspecifiedError {
                bail!(
                    "phase 3: a fresh bob shared SUBSCRIBE answered {refused:?}, expected \
                     UnspecifiedError (0x80); the revoked rule set does not look active"
                );
            }

            let mut alice =
                connect(BROKER_ADDR, &format!("issue558-restore-alice-{uid}"), "alice", timeout).await?;
            let alice_ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
            if alice_ack != SubscribeAckReason::GrantedQos1 {
                bail!("phase 3: alice's plain SUBSCRIBE was not granted: {alice_ack:?}");
            }

            tokio::time::sleep(Duration::from_millis(300)).await;
            for i in 0..MSG_COUNT {
                alice.publish(&topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
            }
            let alice_count = drain(&mut alice, Duration::from_secs(1), MSG_COUNT + 1).await;
            let bob_count = drain(&mut bob2, Duration::from_secs(1), MSG_COUNT + 1).await;

            let _ = bob2.disconnect().await;
            let _ = alice.disconnect().await;

            println!(
                "issue558-restore: session_present={session_present}, bob fresh sub={refused:?}, \
                 publishes={MSG_COUNT} -> alice(plain)={alice_count}, bob(restored shared)={bob_count}"
            );

            // Control first: the delivery path itself has to work, otherwise
            // "bob received nothing" would look like a pass for the wrong reason.
            if alice_count != MSG_COUNT {
                bail!(
                    "delivery path broken: the plain subscriber got {alice_count}/{MSG_COUNT} \
                     (bob={bob_count}); fix the harness/fixture before reading the assertion below"
                );
            }
            if !session_present {
                bail!(
                    "phase 3: session_present = 0 - the session was not restored, so the \
                     restore path under test never ran (sled flush or session expiry ?)"
                );
            }
            if bob_count > 0 {
                bail!(
                    "REPRODUCED issue #558: a client whose grant was removed before the restart \
                     still received {bob_count}/{MSG_COUNT} shared messages \
                     (its restored subscription was registered without an ACL check, and it \
                     re-subscribed with session_present = 1); alice got {alice_count}/{MSG_COUNT}"
                );
            }
            Ok(())
        });

        match result {
            Ok(()) => TestResult::passed(self.name(), SUITE, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}
