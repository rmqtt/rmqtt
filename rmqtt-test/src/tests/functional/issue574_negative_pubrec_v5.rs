//! GitHub issue #574 — MQTT 5.0: broker sends PUBREL after receiving a PUBREC
//! with a Reason Code >= 0x80.
//!
//! <https://github.com/rmqtt/rmqtt/issues/574>
//!
//! ## Defect
//!
//! When a subscriber rejects a broker-delivered QoS 2 PUBLISH by replying with
//! a PUBREC carrying a Reason Code >= 0x80 (e.g. 0x80 Unspecified error), the
//! broker still answers with PUBREL for that Packet Identifier.
//!
//! Specification:
//!
//! - **[MQTT-4.3.3-4]** The sender sends PUBREL only after a PUBREC with a
//!   Reason Code *less than 0x80*.
//! - **[MQTT-4.3.3-9]** A receiver that sent a PUBREC >= 0x80 treats a later
//!   PUBLISH with that Packet Identifier as a new Application Message, so the
//!   Packet Identifier is already free on its side.
//! - **[MQTT-4.4.0-2]** A PUBREC with a Reason Code >= 0x80 means the PUBLISH
//!   is treated as acknowledged and MUST NOT be retransmitted.
//!
//! Current broker code (`rmqtt/src/session.rs` `Packet::V5(PublishReceived)`)
//! ignores `ack.reason_code`, marks the outbound inflight entry `UnComplete`
//! and always sends PUBREL. The entry is never removed, so with a client
//! `Receive Maximum = 1` the broker's outbound window stays full and stops
//! delivering any further QoS > 0 messages to that session.
//!
//! ## Tests in this module
//!
//! - `issue574_pubrec_below_0x80_control_v5`: positive controls. PUBREC 0x00
//!   and 0x10 (No matching subscribers, also < 0x80) MUST still produce PUBREL.
//! - `issue574_negative_pubrec_no_pubrel_v5`: defect arm. PUBREC 0x80 MUST NOT
//!   produce PUBREL. FAILS on the unfixed broker, PASSES after the fix.
//! - `issue574_negative_pubrec_releases_inflight_v5`: defect arm. With
//!   Receive Maximum = 1, after a PUBREC 0x80 the next QoS 2 PUBLISH must
//!   still be delivered. FAILS on the unfixed broker (slot leak), PASSES after
//!   the fix.

use std::num::NonZeroU16;
use std::time::{Duration, Instant};

use rmqtt_codec::v5::{PublishAckReason, SubscribeAckReason};

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;

const SUITE: &str = "functional_v5";

fn unique_suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

async fn connect_v5_subscriber(
    addr: &str,
    client_id: &str,
    timeout: Duration,
    receive_max: Option<NonZeroU16>,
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
        receive_max,
        None,
    )
    .await
}

/// Publish one QoS 2 message from `publisher` to `subscriber`, completing the
/// publisher -> broker handshake and returning the broker's outbound Packet
/// Identifier observed on the subscriber side (the `PUBLISH` packet id).
async fn publish_qos2_delivery(
    publisher: &mut MqttV5Client,
    subscriber: &mut MqttV5Client,
    topic: &str,
    payload: &[u8],
    label: &str,
) -> anyhow::Result<NonZeroU16> {
    publisher.publish(topic, payload, QoS::ExactlyOnce, false).await?;
    let (pub_pid, _reason) = publisher
        .recv_pubrec_reason(Duration::from_secs(5))
        .await
        .ok_or_else(|| anyhow::anyhow!("{label}: publisher received no PUBREC from broker"))?;
    publisher.send_pubrel(pub_pid).await?;

    let msg = subscriber
        .recv_message_timeout(Duration::from_secs(5))
        .await
        .ok_or_else(|| anyhow::anyhow!("{label}: subscriber received no QoS 2 PUBLISH"))?;
    if msg.payload.as_ref() != payload {
        return Err(anyhow::anyhow!("{label}: unexpected payload {:?}", msg.payload));
    }
    if msg.qos != QoS::ExactlyOnce {
        return Err(anyhow::anyhow!("{label}: delivered QoS {:?}, expected QoS 2", msg.qos));
    }
    msg.packet_id.ok_or_else(|| anyhow::anyhow!("{label}: QoS 2 delivery carries no packet id"))
}

/// Positive control: PUBREC Reason Codes below 0x80 (0x00 Success and 0x10
/// No matching subscribers) MUST still be answered with PUBREL [MQTT-4.3.3-4].
pub struct Issue574PubrecBelow0x80ControlV5Test;

impl TestCase for Issue574PubrecBelow0x80ControlV5Test {
    fn name(&self) -> &str {
        "issue574_pubrec_below_0x80_control_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let result: anyhow::Result<()> = rt.block_on(async {
            let uid = unique_suffix();
            let addr = ctx.config.broker_addr.clone();
            let timeout = ctx.config.connect_timeout;

            for (label, reason) in [
                ("PUBREC 0x00 Success", PublishAckReason::Success),
                ("PUBREC 0x10 NoMatchingSubscribers", PublishAckReason::NoMatchingSubscribers),
            ] {
                let code = u8::from(reason);
                let topic = format!("issue574/control/{uid}/{code:02x}");
                let payload = format!("control-{code:02x}");

                let mut subscriber = connect_v5_subscriber(
                    &addr,
                    &format!("issue574-ctrl-sub-{uid}-{code:02x}"),
                    timeout,
                    None,
                )
                .await?;
                subscriber.set_auto_pubrec(false);
                let ack = subscriber.subscribe(&topic, QoS::ExactlyOnce).await?;
                if !matches!(ack.status.first(), Some(SubscribeAckReason::GrantedQos2)) {
                    return Err(anyhow::anyhow!(
                        "{label}: QoS 2 subscription was not granted: {:?}",
                        ack.status
                    ));
                }
                tokio::time::sleep(Duration::from_millis(150)).await;

                let mut publisher =
                    MqttV5Client::connect(&addr, &format!("issue574-ctrl-pub-{uid}-{code:02x}"), timeout)
                        .await?;

                let pid =
                    publish_qos2_delivery(&mut publisher, &mut subscriber, &topic, payload.as_bytes(), label)
                        .await?;

                subscriber.send_pubrec(pid, reason).await?;
                let pubrel = subscriber.recv_pubrel_timeout(Duration::from_secs(3)).await;
                if pubrel != Some(pid.get()) {
                    return Err(anyhow::anyhow!(
                        "{label}: broker did not answer PUBREC with PUBREL for packet id {pid} \
                         (got {pubrel:?}) [MQTT-4.3.3-4]"
                    ));
                }

                let _ = publisher.disconnect().await;
                let _ = subscriber.disconnect().await;
            }
            Ok(())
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

/// Defect arm: a PUBREC with Reason Code >= 0x80 (here 0x80 Unspecified error)
/// means the QoS 2 delivery is complete; the broker MUST NOT send PUBREL
/// [MQTT-4.3.3-4] [MQTT-4.3.3-9] [MQTT-4.4.0-2].
pub struct Issue574NegativePubrecNoPubrelV5Test;

impl TestCase for Issue574NegativePubrecNoPubrelV5Test {
    fn name(&self) -> &str {
        "issue574_negative_pubrec_no_pubrel_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let result: anyhow::Result<()> = rt.block_on(async {
            let uid = unique_suffix();
            let addr = ctx.config.broker_addr.clone();
            let timeout = ctx.config.connect_timeout;
            let topic = format!("issue574/negative/{uid}");
            let payload = format!("negative-{uid}");

            let mut subscriber =
                connect_v5_subscriber(&addr, &format!("issue574-neg-sub-{uid}"), timeout, None).await?;
            // Manual PUBREC; never auto-PUBCOMP so the exchange cannot be
            // cleaned up behind the assertion's back.
            subscriber.set_auto_pubrec(false);
            subscriber.set_auto_pubcomp(false);
            let ack = subscriber.subscribe(&topic, QoS::ExactlyOnce).await?;
            if !matches!(ack.status.first(), Some(SubscribeAckReason::GrantedQos2)) {
                return Err(anyhow::anyhow!("QoS 2 subscription was not granted: {:?}", ack.status));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;

            let mut publisher =
                MqttV5Client::connect(&addr, &format!("issue574-neg-pub-{uid}"), timeout).await?;
            let pid = publish_qos2_delivery(
                &mut publisher,
                &mut subscriber,
                &topic,
                payload.as_bytes(),
                "negative arm",
            )
            .await?;

            subscriber.send_pubrec(pid, PublishAckReason::UnspecifiedError).await?;
            if let Some(rel_pid) = subscriber.recv_pubrel_timeout(Duration::from_millis(1200)).await {
                return Err(anyhow::anyhow!(
                    "BUG REPRODUCED [issue #574]: broker sent PUBREL pid={rel_pid} after PUBREC 0x80 \
                     (UnspecifiedError) for PUBLISH pid={pid}; a PUBREC >= 0x80 completes the PUBLISH \
                     and MUST NOT be answered with PUBREL [MQTT-4.3.3-4] [MQTT-4.3.3-9] [MQTT-4.4.0-2]"
                ));
            }

            let _ = publisher.disconnect().await;
            let _ = subscriber.disconnect().await;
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

/// Defect arm (window consequence): with client Receive Maximum = 1, the
/// broker's outbound inflight slot must be released when a negative PUBREC
/// arrives, so the next QoS 2 PUBLISH is still delivered.
pub struct Issue574NegativePubrecReleasesInflightV5Test;

impl TestCase for Issue574NegativePubrecReleasesInflightV5Test {
    fn name(&self) -> &str {
        "issue574_negative_pubrec_releases_inflight_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let result: anyhow::Result<()> = rt.block_on(async {
            let uid = unique_suffix();
            let addr = ctx.config.broker_addr.clone();
            let timeout = ctx.config.connect_timeout;
            let topic = format!("issue574/window/{uid}");

            let receive_max = NonZeroU16::new(1).expect("1 is non-zero");
            let mut subscriber =
                connect_v5_subscriber(&addr, &format!("issue574-win-sub-{uid}"), timeout, Some(receive_max))
                    .await?;
            subscriber.set_auto_pubrec(false);
            subscriber.set_auto_pubcomp(false);
            let ack = subscriber.subscribe(&topic, QoS::ExactlyOnce).await?;
            if !matches!(ack.status.first(), Some(SubscribeAckReason::GrantedQos2)) {
                return Err(anyhow::anyhow!("QoS 2 subscription was not granted: {:?}", ack.status));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;

            let mut publisher =
                MqttV5Client::connect(&addr, &format!("issue574-win-pub-{uid}"), timeout).await?;

            let first_payload = format!("first-{uid}");
            let pid1 = publish_qos2_delivery(
                &mut publisher,
                &mut subscriber,
                &topic,
                first_payload.as_bytes(),
                "window first message",
            )
            .await?;

            subscriber.send_pubrec(pid1, PublishAckReason::UnspecifiedError).await?;
            // Consume (and ignore) a stray PUBREL on the buggy broker so the
            // failure below reports the observed slot leak rather than the
            // protocol violation already covered by the previous test.
            let _ = subscriber.recv_pubrel_timeout(Duration::from_millis(300)).await;

            let second_payload = format!("second-{uid}");
            publish_qos2_delivery(
                &mut publisher,
                &mut subscriber,
                &topic,
                second_payload.as_bytes(),
                "window second message",
            )
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "BUG REPRODUCED [issue #574]: after PUBREC 0x80 (UnspecifiedError) for packet id \
                     {pid1}, the next QoS 2 PUBLISH was not delivered with Receive Maximum = 1 \
                     ({e}); the rejected exchange leaked an out_inflight slot \
                     [MQTT-4.3.3-4] [MQTT-4.3.3-9] [MQTT-4.4.0-2]"
                )
            })?;

            let _ = publisher.disconnect().await;
            let _ = subscriber.disconnect().await;
            Ok(())
        });

        match result {
            Ok(()) => TestResult::passed(self.name(), SUITE, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(25)
    }
}
