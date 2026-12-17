//! GitHub issue #575 — MQTT 5.0: a stray QoS 1 PUBACK completes an in-flight
//! QoS 2 exchange and replenishes the Receive Maximum quota.
//!
//! <https://github.com/rmqtt/rmqtt/issues/575>
//!
//! ## Defect
//!
//! A subscriber that advertises `Receive Maximum = 1` gets one outbound QoS 2
//! PUBLISH (`pid=1`). If it answers with a QoS 1 PUBACK for that Packet
//! Identifier instead of a PUBREC, RMQTT removes the QoS 2 outbound inflight
//! entry, restoring send credit, and immediately transmits the next queued
//! QoS 2 PUBLISH (`pid=2`) even though the first exchange never received a
//! PUBREC / PUBCOMP.
//!
//! Specification:
//!
//! - **[MQTT-3.3.4-9]** The Server MUST NOT send more than Receive Maximum
//!   QoS 1 and QoS 2 PUBLISH packets for which it has not received PUBACK,
//!   PUBCOMP, or PUBREC with a Reason Code >= 0x80.
//! - **[MQTT-4.3.3-3]** A QoS 2 PUBLISH MUST be treated as unacknowledged
//!   until the corresponding PUBREC is received.
//! - **Table 3-3 / §4.3.3** The QoS 2 exchange is advanced only by
//!   PUBREC/PUBCOMP; PUBACK belongs to QoS 1.
//!
//! Current broker code (`rmqtt/src/session.rs`, `Packet::V5(PublishAck)`)
//! unconditionally removes the entry for `ack.packet_id` from `out_inflight`
//! without checking the tracked message's QoS / status. Because
//! `OutInflight::has_credit()` is `cap - len > 0`, the delivery loop then
//! releases the next queued PUBLISH.
//!
//! ## Tests in this module
//!
//! - `issue575_stray_puback_no_ack_control_v5`: positive control. With
//!   Receive Maximum = 1 and no acknowledgement, only the first QoS 2
//!   PUBLISH is delivered within the observation window; PASSES on the
//!   unfixed broker.
//! - `issue575_stray_puback_does_not_complete_qos2_v5`: defect arm. After a
//!   stray QoS 1 PUBACK for the first QoS 2 PUBLISH, no further QoS > 0
//!   PUBLISH may be sent within the observation window. FAILS on the unfixed
//!   broker (the next PUBLISH `pid=2` arrives), PASSES after the fix.

use std::num::NonZeroU16;
use std::time::{Duration, Instant};

use rmqtt_codec::v5::SubscribeAckReason;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;

const SUITE: &str = "functional_v5";

/// Observation window after the first delivery / stray PUBACK, mirroring the
/// issue's reproducer (0.7 s).
const WINDOW: Duration = Duration::from_millis(700);

fn unique_suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

async fn connect_v5_subscriber(
    addr: &str,
    client_id: &str,
    timeout: Duration,
    receive_max: NonZeroU16,
) -> anyhow::Result<MqttV5Client> {
    MqttV5Client::connect_with_options(
        addr,
        client_id,
        timeout,
        true,
        60,
        None,
        None,
        None,
        None,
        Some(receive_max),
        None,
    )
    .await
}

/// Publish one QoS 2 message and complete the publisher -> broker handshake
/// up to PUBREL, without waiting for the subscriber side.
async fn publish_qos2_from_publisher(
    publisher: &mut MqttV5Client,
    topic: &str,
    payload: &[u8],
    label: &str,
) -> anyhow::Result<()> {
    publisher.publish(topic, payload, QoS::ExactlyOnce, false).await?;
    let (pub_pid, _reason) = publisher
        .recv_pubrec_reason(Duration::from_secs(5))
        .await
        .ok_or_else(|| anyhow::anyhow!("{label}: publisher received no PUBREC from broker"))?;
    publisher.send_pubrel(pub_pid).await?;
    Ok(())
}

/// Shared scenario for both arms. Returns the observed first delivery's
/// packet id and, when `send_stray_puback` is set, any QoS > 0 PUBLISH that
/// the broker sends in the observation window afterwards.
async fn run_arm(
    addr: &str,
    timeout: Duration,
    uid: &str,
    label: &str,
    send_stray_puback: bool,
) -> anyhow::Result<(NonZeroU16, Option<(QoS, Option<NonZeroU16>, Vec<u8>)>)> {
    let topic = format!("issue575/{uid}/{label}");
    let receive_max = NonZeroU16::new(1).expect("1 is non-zero");

    let mut subscriber =
        connect_v5_subscriber(addr, &format!("issue575-{uid}-sub-{label}"), timeout, receive_max).await?;
    // Manual acks only: neither the QoS 2 PUBREC nor the stray QoS 1 PUBACK
    // may be sent automatically behind the assertion's back.
    subscriber.set_auto_pubrec(false);
    subscriber.set_auto_puback(false);
    subscriber.set_auto_pubcomp(false);

    let ack = subscriber.subscribe(&topic, QoS::ExactlyOnce).await?;
    if !matches!(ack.status.first(), Some(SubscribeAckReason::GrantedQos2)) {
        return Err(anyhow::anyhow!("{label}: QoS 2 subscription was not granted: {:?}", ack.status));
    }
    tokio::time::sleep(Duration::from_millis(150)).await;

    let mut publisher = MqttV5Client::connect(addr, &format!("issue575-{uid}-pub-{label}"), timeout).await?;
    for (i, payload) in [b"m0", b"m1", b"m2"].iter().enumerate() {
        publish_qos2_from_publisher(&mut publisher, &topic, *payload, &format!("{label} message {i}"))
            .await?;
    }

    let first = subscriber
        .recv_message_timeout(Duration::from_secs(5))
        .await
        .ok_or_else(|| anyhow::anyhow!("{label}: subscriber received no QoS 2 PUBLISH"))?;
    if first.qos != QoS::ExactlyOnce || first.payload.as_ref() != b"m0" {
        return Err(anyhow::anyhow!(
            "{label}: unexpected first delivery qos={:?} payload={:?}",
            first.qos,
            first.payload
        ));
    }
    let pid = first
        .packet_id
        .ok_or_else(|| anyhow::anyhow!("{label}: first QoS 2 PUBLISH carries no packet id"))?;

    if send_stray_puback {
        // The stray QoS 1 acknowledgement for the in-flight QoS 2 packet.
        subscriber.send_puback(pid).await?;
    }

    // Collect any QoS > 0 PUBLISH the broker sends inside the window. A
    // conforming broker sends nothing (the QoS 2 exchange is still awaiting
    // PUBREC and Receive Maximum = 1 is exhausted).
    let mut extra = None;
    if let Some(msg) = subscriber.recv_message_timeout(WINDOW).await {
        if msg.qos != QoS::AtMostOnce {
            extra = Some((msg.qos, msg.packet_id, msg.payload.to_vec()));
        }
    }

    let _ = publisher.disconnect().await;
    let _ = subscriber.disconnect().await;
    Ok((pid, extra))
}

/// Positive control: with Receive Maximum = 1 and no acknowledgement at all,
/// the broker must deliver only the first QoS 2 PUBLISH within the window.
pub struct Issue575StrayPubackNoAckControlV5Test;

impl TestCase for Issue575StrayPubackNoAckControlV5Test {
    fn name(&self) -> &str {
        "issue575_stray_puback_no_ack_control_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let result: anyhow::Result<()> = rt.block_on(async {
            let uid = unique_suffix();
            let addr = ctx.config.broker_addr.clone();
            let timeout = ctx.config.connect_timeout;

            let (_pid, extra) = run_arm(&addr, timeout, &uid, "control", false).await?;
            if let Some((qos, pid, payload)) = extra {
                return Err(anyhow::anyhow!(
                    "control (no ack): broker sent an extra QoS {qos:?} PUBLISH \
                     (pid={pid:?}, payload={:?}) while Receive Maximum = 1 was exhausted \
                     [MQTT-3.3.4-9]",
                    String::from_utf8_lossy(&payload)
                ));
            }
            Ok(())
        });

        match result {
            Ok(()) => TestResult::passed(self.name(), SUITE, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// Defect arm: a stray QoS 1 PUBACK for the in-flight QoS 2 PUBLISH must not
/// complete the QoS 2 exchange, must not replenish the Receive Maximum quota,
/// and therefore must not trigger the next queued PUBLISH.
pub struct Issue575StrayPubackDoesNotCompleteQos2V5Test;

impl TestCase for Issue575StrayPubackDoesNotCompleteQos2V5Test {
    fn name(&self) -> &str {
        "issue575_stray_puback_does_not_complete_qos2_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let result: anyhow::Result<()> = rt.block_on(async {
            let uid = unique_suffix();
            let addr = ctx.config.broker_addr.clone();
            let timeout = ctx.config.connect_timeout;

            let (pid, extra) = run_arm(&addr, timeout, &uid, "stray", true).await?;
            if let Some((qos, extra_pid, payload)) = extra {
                return Err(anyhow::anyhow!(
                    "BUG REPRODUCED [issue #575]: after stray QoS 1 PUBACK pid={pid} for an \
                     in-flight QoS 2 PUBLISH, broker sent the next QoS {qos:?} PUBLISH \
                     (pid={extra_pid:?}, payload={:?}) inside the {WINDOW:?} window; the QoS 2 \
                     exchange was never answered with PUBREC/PUBCOMP and the Receive Maximum \
                     quota must not be replenished [MQTT-3.3.4-9] [MQTT-4.3.3-3]",
                    String::from_utf8_lossy(&payload)
                ));
            }
            Ok(())
        });

        match result {
            Ok(()) => TestResult::passed(self.name(), SUITE, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}
