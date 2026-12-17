//! GitHub issue #575 — MQTT 3.1.1: a stray QoS 1 PUBACK completes an in-flight
//! QoS 2 exchange (v3.1.1 branch).
//!
//! <https://github.com/rmqtt/rmqtt/issues/575>
//!
//! ## Defect
//!
//! `rmqtt/src/session.rs` has separate per-version handlers, and the
//! `Packet::V3(v3::Packet::PublishAck { packet_id })` handler unconditionally
//! removes `packet_id` from `out_inflight` without checking the tracked
//! message's QoS / status. When a subscriber receives an outbound QoS 2
//! PUBLISH and answers with a stray QoS 1 PUBACK for the same Packet
//! Identifier instead of PUBREC, the QoS 2 entry is dropped from tracking:
//!
//! - the broker never retransmits the unacknowledged QoS 2 PUBLISH
//!   (MQTT-4.3.3-3 / MQTT-4.4.0-1), and
//! - the exchange is silently treated as complete (the `message_acked` hook
//!   fires).
//!
//! MQTT 3.1.1 has no Receive Maximum quota, so the defect is observed
//! through the persistent-session resume path: a QoS 2 PUBLISH that never
//! received PUBREC must still be in flight and be resent with DUP=1 and the
//! same Packet Identifier when a Clean Session 0 client reconnects
//! [MQTT-4.4.0-1]. With the stray PUBACK mis-handled, the entry is already
//! gone and nothing is resent.
//!
//! ## Tests in this module
//!
//! - `issue575_stray_puback_resume_control_v311`: positive control. With no
//!   stray PUBACK (exchange still at WAIT_PUBREC), resuming the Clean Session
//!   0 session resends the QoS 2 PUBLISH with DUP=1 and the original packet
//!   id; PASSES on the unfixed broker.
//! - `issue575_stray_puback_does_not_complete_qos2_v311`: defect arm. After a
//!   stray QoS 1 PUBACK for the in-flight QoS 2 PUBLISH, the resumed session
//!   must still resend that PUBLISH (or, under a protocol-error policy, the
//!   connection must be closed while the session keeps the exchange). FAILS
//!   on the unfixed broker (nothing is resent), PASSES after the fix.

use std::num::NonZeroU16;
use std::time::{Duration, Instant};

use rmqtt_codec::v3::SubscribeReturnCode;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoSTest;
use crate::mqtt::v311::client::IncomingMessage;
use crate::mqtt::v311::MqttV311Client;

const SUITE: &str = "functional_v311";

fn unique_suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Observation of the resumed session: session_present plus the first
/// incoming QoS 2 PUBLISH after the reconnect.
struct ResumeOutcome {
    session_present: bool,
    resent: Option<IncomingMessage>,
}

/// Run the shared scenario. `stray_puback` controls whether the subscriber
/// answers the broker's QoS 2 PUBLISH with a stray QoS 1 PUBACK before the
/// connection is aborted.
async fn run_arm(
    addr: &str,
    timeout: Duration,
    uid: &str,
    label: &str,
    stray_puback: bool,
) -> anyhow::Result<()> {
    let topic = format!("issue575/v311/{uid}/{label}");
    let cid = format!("issue575-v311-{uid}-sub-{label}");
    let pub_cid = format!("issue575-v311-{uid}-pub-{label}");
    let payload = format!("m0-{uid}");

    // Persistent session (clean_session = false) so the exchange survives the
    // reconnect.
    let mut subscriber =
        MqttV311Client::connect_with_options(addr, &cid, timeout, false, 60, None, None, None).await?;
    // Manual QoS 2 acks only: leave the broker->client exchange at
    // WAIT_PUBREC (no PUBREC), so only the stray PUBACK can end it.
    subscriber.set_auto_pubrec(false);
    subscriber.set_auto_pubcomp(false);

    let ack = subscriber.subscribe(&topic, QoSTest::ExactlyOnce).await?;
    if !matches!(ack.status.first(), Some(SubscribeReturnCode::Success(QoSTest::ExactlyOnce))) {
        return Err(anyhow::anyhow!("{label}: QoS 2 subscription was not granted: {:?}", ack.status));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    let publisher = MqttV311Client::connect(addr, &pub_cid, timeout).await?;
    publisher
        .publish_with_packet_id(
            &topic,
            payload.as_bytes(),
            QoSTest::ExactlyOnce,
            false,
            false,
            NonZeroU16::new(1).expect("1 is non-zero"),
        )
        .await?;

    let first = subscriber
        .recv_message_timeout(Duration::from_secs(5))
        .await
        .ok_or_else(|| anyhow::anyhow!("{label}: no QoS 2 PUBLISH delivered"))?;
    if first.qos != QoSTest::ExactlyOnce || first.payload.as_ref() != payload.as_bytes() {
        return Err(anyhow::anyhow!(
            "{label}: unexpected first delivery qos={:?} payload={:?}",
            first.qos,
            first.payload
        ));
    }
    if first.dup {
        return Err(anyhow::anyhow!("{label}: first delivery must have DUP=0"));
    }
    let broker_pid = first
        .packet_id
        .and_then(NonZeroU16::new)
        .ok_or_else(|| anyhow::anyhow!("{label}: QoS 2 PUBLISH carries no packet id"))?;

    if stray_puback {
        // Stray QoS 1 PUBACK for the in-flight QoS 2 PUBLISH.
        subscriber.send_puback(broker_pid).await?;
        // Let the broker process it (and, under a protocol-error policy,
        // close the connection) before tearing the connection down.
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    // Drop the connection, keeping the persistent session on the broker.
    let _ = subscriber.abort_connection().await;
    let _ = publisher.disconnect().await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Resume the Clean Session 0 session with the same client id.
    let mut resumed =
        MqttV311Client::connect_with_options(addr, &cid, timeout, false, 60, None, None, None).await?;
    resumed.set_auto_pubrec(false);
    resumed.set_auto_pubcomp(false);
    let session_present = resumed.connack().session_present;
    let resent = resumed.recv_message_timeout(Duration::from_secs(5)).await;
    let _ = resumed.disconnect().await;

    let outcome = ResumeOutcome { session_present, resent };
    if !outcome.session_present {
        return Err(anyhow::anyhow!("{label}: session not resumed (session_present=0)"));
    }
    match outcome.resent {
        Some(m)
            if m.payload.as_ref() == payload.as_bytes() && m.dup && m.packet_id == Some(broker_pid.get()) =>
        {
            Ok(())
        }
        Some(m) => Err(anyhow::anyhow!(
            "{label}: resumed delivery mismatch: payload={:?} qos={:?} dup={} packet_id={:?}, \
             expected payload={:?} qos=ExactlyOnce dup=true packet_id=Some({})",
            m.payload,
            m.qos,
            m.dup,
            m.packet_id,
            payload,
            broker_pid
        )),
        None => Err(anyhow::anyhow!(
            "{label}: resumed session did not resend the unacknowledged QoS 2 PUBLISH \
             (packet_id {broker_pid}) [MQTT-4.3.3-3] [MQTT-4.4.0-1]"
        )),
    }
}

/// Positive control: without a stray PUBACK the QoS 2 PUBLISH is still
/// unacknowledged at resume and MUST be resent with DUP=1 and the original
/// packet id.
pub struct Issue575StrayPubackResumeControlV311Test;

impl TestCase for Issue575StrayPubackResumeControlV311Test {
    fn name(&self) -> &str {
        "issue575_stray_puback_resume_control_v311"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let result: anyhow::Result<()> = rt.block_on(async {
            let uid = unique_suffix();
            run_arm(&ctx.config.broker_addr, ctx.config.connect_timeout, &uid, "control", false).await
        });

        match result {
            Ok(()) => TestResult::passed(self.name(), SUITE, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// Defect arm: a stray QoS 1 PUBACK must not complete the QoS 2 exchange; the
/// resumed session must still resend the unacknowledged QoS 2 PUBLISH.
pub struct Issue575StrayPubackDoesNotCompleteQos2V311Test;

impl TestCase for Issue575StrayPubackDoesNotCompleteQos2V311Test {
    fn name(&self) -> &str {
        "issue575_stray_puback_does_not_complete_qos2_v311"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let result: anyhow::Result<()> = rt.block_on(async {
            let uid = unique_suffix();
            run_arm(&ctx.config.broker_addr, ctx.config.connect_timeout, &uid, "stray", true).await.map_err(
                |e| {
                    anyhow::anyhow!(
                        "BUG REPRODUCED [issue #575 / v3.1.1]: a stray QoS 1 PUBACK was allowed \
                         to complete an in-flight QoS 2 exchange and the broker dropped the \
                         QoS 2 PUBLISH from its inflight state ({e})"
                    )
                },
            )
        });

        match result {
            Ok(()) => TestResult::passed(self.name(), SUITE, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}
