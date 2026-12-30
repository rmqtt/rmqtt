//! QoS 2 exactly-once conformance tests
//!
//! Reproduces the two conformance violations reported in GitHub issue #456
//! (<https://github.com/rmqtt/rmqtt/issues/456>):
//!
//! - **MQTT-4.3.3-10** — a replayed QoS 2 PUBLISH (same Packet Identifier,
//!   DUP=1, before PUBREL) must not be delivered to the subscriber a second
//!   time. The Server must answer PUBREC and skip the onward delivery.
//! - **MQTT-4.4.0-1** — after the Server has received the subscriber's PUBREC
//!   and sent PUBREL, it owes a PUBREL. If the exchange is left incomplete
//!   (no PUBCOMP) and the connection drops, on a Clean Start 0 reconnect the
//!   Server MUST resend the owed PUBREL with its original Packet Identifier.
//!
//! Both tests assert the behaviour required by the MQTT spec, so they FAIL on
//! the buggy broker (reproducing the issue) and PASS once the bug is fixed.

use std::num::NonZeroU16;
use std::time::{Duration, Instant};

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;

/// Issue 1 [MQTT-4.3.3-10]: a replayed QoS 2 PUBLISH is delivered twice
///
/// The publisher resends a QoS 2 PUBLISH with the same Packet Identifier
/// before the exchange is complete. A conformant broker answers PUBREC and
/// must NOT deliver the message onward again. The buggy broker delivers it
/// to the subscriber a second time.
pub struct Qos2ReplayedPublishDedupTest;

impl TestCase for Qos2ReplayedPublishDedupTest {
    fn name(&self) -> &str {
        "qos2_replayed_publish_dedup"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let result = rt.block_on(async {
            let uid = uuid::Uuid::new_v4().simple().to_string();
            let topic = format!("issue456/dedup/{uid}");
            let payload = format!("REPLAY-{uid}");
            let sub_cid = format!("sub-{uid}");
            let pub_cid = format!("pub-{uid}");

            // Subscriber with a QoS 2 subscription
            let mut subscriber =
                MqttV5Client::connect(&ctx.config.broker_addr, &sub_cid, ctx.config.connect_timeout).await?;
            subscriber.subscribe(&topic, QoS::ExactlyOnce).await?;
            tokio::time::sleep(Duration::from_millis(100)).await;

            let mut publisher =
                MqttV5Client::connect(&ctx.config.broker_addr, &pub_cid, ctx.config.connect_timeout).await?;
            let pid = NonZeroU16::new(7).expect("7 is non-zero");

            // 1st PUBLISH (normal QoS 2 handshake start)
            publisher
                .publish_with_packet_id(&topic, payload.as_bytes(), QoS::ExactlyOnce, false, false, pid)
                .await?;

            // First delivery
            let first = subscriber.recv_message_timeout(Duration::from_secs(5)).await;

            // The first PUBLISH is accepted with PUBREC 0x00.
            match publisher.recv_pubrec_reason(Duration::from_secs(5)).await {
                Some((ack_pid, 0x00)) if ack_pid == pid => {}
                other => {
                    return Err(anyhow::anyhow!("expected PUBREC 0x00 for packet id {pid}, got {other:?}"));
                }
            }

            // Replay the same QoS 2 PUBLISH with the SAME Packet Identifier
            // (DUP=1) before the exchange completed (PUBREL not sent yet).
            publisher
                .publish_with_packet_id(&topic, payload.as_bytes(), QoS::ExactlyOnce, false, true, pid)
                .await?;

            // A conformant broker answers the duplicate with PUBREC 0x00
            // (Packet Identifier in use) and does NOT deliver again.
            match publisher.recv_pubrec_reason(Duration::from_secs(5)).await {
                Some((ack_pid, 0x00)) if ack_pid == pid => {}
                other => {
                    return Err(anyhow::anyhow!(
                        "expected duplicate PUBREC 0x00 (Success) for packet id {pid}, got {other:?}"
                    ));
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            let second = subscriber.recv_message_timeout(Duration::from_millis(300)).await;

            // Best-effort finish of the exchange; the broker may already have
            // dropped the publisher connection on the duplicate.
            let _ = publisher.send_pubrel(pid).await;
            let _ = publisher.disconnect().await;
            let _ = subscriber.disconnect().await;

            if second.is_some() {
                return Err(anyhow::anyhow!("replayed QoS 2 PUBLISH was delivered twice [MQTT-4.3.3-10]"));
            }
            match first {
                Some(m) if m.payload.as_ref() == payload.as_bytes() => Ok(()),
                Some(_) => Err(anyhow::anyhow!("unexpected payload on first delivery")),
                None => Err(anyhow::anyhow!("no QoS 2 PUBLISH delivered")),
            }
        });

        match result {
            Ok(()) => TestResult::passed(self.name(), "functional_v5", start.elapsed()),
            Err(e) => TestResult::failed(self.name(), "functional_v5", start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// Issue 2 [MQTT-4.4.0-1]: an owed PUBREL is not resent on session resume
///
/// The subscriber receives a QoS 2 PUBLISH, replies PUBREC, receives the
/// broker's PUBREL but never sends PUBCOMP, then drops the connection. On a
/// Clean Start 0 reconnect the broker must resend the owed PUBREL (with its
/// original Packet Identifier). The buggy broker resends nothing and silently
/// abandons the exchange.
pub struct Qos2PubrelResendOnResumeTest;

impl TestCase for Qos2PubrelResendOnResumeTest {
    fn name(&self) -> &str {
        "qos2_pubrel_resend_on_resume"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let result = rt.block_on(async {
            let uid = uuid::Uuid::new_v4().simple().to_string();
            let topic = format!("issue456/resume/{uid}");
            let cid = format!("subr-{uid}");
            let pub_cid = format!("pubr-{uid}");
            let payload = format!("RESUME-{uid}");

            // Phase 1: establish a persistent session and subscribe (QoS 2)
            let mut subscriber = MqttV5Client::connect_with_options(
                &ctx.config.broker_addr,
                &cid,
                ctx.config.connect_timeout,
                true, // clean_start
                60,
                None,
                None,
                None,
                Some(300), // session_expiry_interval
                None,
                None,
            )
            .await?;
            subscriber.subscribe(&topic, QoS::ExactlyOnce).await?;
            // Disable auto-PUBCOMP BEFORE the exchange starts (the broker can
            // answer PUBREC with PUBREL within microseconds; disabling it
            // after the PUBLISH races the reader loop and auto-completes the
            // exchange, leaving no owed PUBREL on resume).
            subscriber.set_auto_pubcomp(false);
            tokio::time::sleep(Duration::from_millis(100)).await;

            // Publish a QoS 2 message
            let publisher =
                MqttV5Client::connect(&ctx.config.broker_addr, &pub_cid, ctx.config.connect_timeout).await?;
            publisher
                .publish_with_packet_id(
                    &topic,
                    payload.as_bytes(),
                    QoS::ExactlyOnce,
                    false,
                    false,
                    NonZeroU16::new(1).expect("1 is non-zero"),
                )
                .await?;

            // Subscriber receives the PUBLISH (client auto-replies PUBREC),
            // then the broker sends PUBREL. Do NOT answer with PUBCOMP so the
            // QoS 2 exchange is left incomplete.
            let msg = subscriber
                .recv_message_timeout(Duration::from_secs(5))
                .await
                .ok_or_else(|| anyhow::anyhow!("no QoS 2 PUBLISH delivered"))?;
            if msg.payload.as_ref() != payload.as_bytes() {
                return Err(anyhow::anyhow!("unexpected payload: {:?}", msg.payload));
            }

            let rel_pid = subscriber
                .recv_pubrel_timeout(Duration::from_secs(5))
                .await
                .ok_or_else(|| anyhow::anyhow!("no PUBREL received after PUBREC"))?;

            // Drop the connection without PUBCOMP, leaving the exchange incomplete
            let _ = subscriber.abort_connection().await;
            let _ = publisher.disconnect().await;

            // Give the broker time to detect the disconnect and transfer the
            // session state (inflight messages) to the offline session
            tokio::time::sleep(Duration::from_millis(500)).await;

            // Phase 2: reconnect with Clean Start 0 and the same client id
            let mut resumed = MqttV5Client::connect_with_options(
                &ctx.config.broker_addr,
                &cid,
                ctx.config.connect_timeout,
                false, // clean_start = false
                60,
                None,
                None,
                None,
                Some(300),
                None,
                None,
            )
            .await?;
            let session_present = resumed.connack().session_present;

            // A conformant broker must resend the owed PUBREL with its
            // original Packet Identifier.
            let resent = resumed.recv_pubrel_timeout(Duration::from_secs(5)).await;

            let _ = resumed.disconnect().await;

            match (session_present, resent) {
                (true, Some(pid)) if pid == rel_pid => Ok(()),
                (true, Some(pid)) => {
                    Err(anyhow::anyhow!("PUBREL resent with packet id {pid}, expected {rel_pid}"))
                }
                (true, None) => Err(anyhow::anyhow!(
                    "session resumed (session_present=1) but the owed PUBREL was not resent \
                     [MQTT-4.4.0-1]"
                )),
                (false, _) => Err(anyhow::anyhow!(
                    "session not resumed (session_present=0), expected a persistent session"
                )),
            }
        });

        match result {
            Ok(()) => TestResult::passed(self.name(), "functional_v5", start.elapsed()),
            Err(e) => TestResult::failed(self.name(), "functional_v5", start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// GitHub issue #595 [MQTT-4.3.3-10]: a QoS 2 PUBLISH retransmitted after the
/// *publisher* resumes its session is delivered to the subscriber a second
/// time.
///
/// The inbound QoS 2 Packet Identifier (the message has been delivered onward
/// and the exchange awaits PUBREL) is part of the session state. Here the
/// publisher drops its TCP connection before answering PUBREC, reconnects with
/// Clean Start 0 (Session Present = 1) and resends the QoS 2 PUBLISH with
/// DUP=1 and the original Packet Identifier. The broker MUST acknowledge the
/// retransmission with PUBREC and MUST NOT deliver the message onward again
/// [MQTT-4.3.3-10] [MQTT-4.4.0-1]. The same-connection replay is covered by
/// `qos2_replayed_publish_dedup`.
pub struct Qos2PublishResendOnResumeDedupTest;

impl TestCase for Qos2PublishResendOnResumeDedupTest {
    fn name(&self) -> &str {
        "qos2_publish_resend_on_resume_dedup"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let result = rt.block_on(async {
            let uid = uuid::Uuid::new_v4().simple().to_string();
            let topic = format!("issue595/resume/{uid}");
            let payload = format!("RESUME-DEDUP-{uid}");
            let sub_cid = format!("sub-{uid}");
            let pub_cid = format!("pub-{uid}");
            let pid = NonZeroU16::new(11).expect("11 is non-zero");

            // Subscriber with a QoS 2 subscription (auto PUBREC/PUBCOMP, so
            // the broker -> subscriber exchange completes normally).
            let mut subscriber =
                MqttV5Client::connect(&ctx.config.broker_addr, &sub_cid, ctx.config.connect_timeout).await?;
            subscriber.subscribe(&topic, QoS::ExactlyOnce).await?;
            tokio::time::sleep(Duration::from_millis(100)).await;

            // Phase 1: publisher with a resumable session (Clean Start 1,
            // Session Expiry Interval 60) sends a QoS 2 PUBLISH, then drops
            // the connection without completing the exchange (no PUBREL).
            let publisher = MqttV5Client::connect_with_options(
                &ctx.config.broker_addr,
                &pub_cid,
                ctx.config.connect_timeout,
                true, // clean_start
                60,
                None,
                None,
                None,
                Some(60), // session_expiry_interval
                None,
                None,
            )
            .await?;
            publisher
                .publish_with_packet_id(&topic, payload.as_bytes(), QoS::ExactlyOnce, false, false, pid)
                .await?;

            // First (and only expected) delivery.
            let first = subscriber
                .recv_message_timeout(Duration::from_secs(5))
                .await
                .ok_or_else(|| anyhow::anyhow!("no QoS 2 PUBLISH delivered before the drop"))?;
            if first.payload.as_ref() != payload.as_bytes() {
                return Err(anyhow::anyhow!("unexpected payload on first delivery: {:?}", first.payload));
            }

            // Let the broker register the inbound QoS 2 exchange and send
            // PUBREC, then drop the connection without sending PUBREL.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = publisher.abort_connection().await;
            tokio::time::sleep(Duration::from_millis(500)).await;

            // Phase 2: reconnect with Clean Start 0 and resend the QoS 2
            // PUBLISH with the same Packet Identifier (DUP=1) [MQTT-4.4.0-1].
            let mut resumed = MqttV5Client::connect_with_options(
                &ctx.config.broker_addr,
                &pub_cid,
                ctx.config.connect_timeout,
                false, // clean_start = false
                60,
                None,
                None,
                None,
                Some(60),
                None,
                None,
            )
            .await?;
            if !resumed.connack().session_present {
                return Err(anyhow::anyhow!(
                    "session not resumed (session_present=0), expected a persistent session"
                ));
            }

            resumed
                .publish_with_packet_id(&topic, payload.as_bytes(), QoS::ExactlyOnce, false, true, pid)
                .await?;

            // The retransmission hits the duplicate-QoS 2 branch and must be
            // acknowledged with PUBREC 0x00 (Success) for the
            // original Packet Identifier [MQTT-4.3.3-10] ...
            match resumed.recv_pubrec_reason(Duration::from_secs(5)).await {
                Some((ack_pid, 0x00)) if ack_pid == pid => {}
                Some((ack_pid, rc)) => {
                    return Err(anyhow::anyhow!(
                        "PUBREC for packet id {ack_pid} had reason 0x{rc:02X}, expected packet id {pid} with 0x00 (Success)"
                    ));
                }
                None => return Err(anyhow::anyhow!("no PUBREC after the resumed QoS 2 PUBLISH")),
            }
            resumed.send_pubrel(pid).await?;
            tokio::time::sleep(Duration::from_millis(300)).await;

            // ... and MUST NOT be delivered to the subscriber a second time
            // [MQTT-4.3.3-10].
            let second = subscriber.recv_message_timeout(Duration::from_millis(500)).await;

            // The exchange is complete, so a new message may reuse the Packet
            // Identifier and must be delivered (GitHub issue #616).
            let next = format!("NEXT-{uid}");
            resumed
                .publish_with_packet_id(&topic, next.as_bytes(), QoS::ExactlyOnce, false, false, pid)
                .await?;
            match subscriber.recv_message_timeout(Duration::from_secs(5)).await {
                Some(m) if m.payload.as_ref() == next.as_bytes() => {}
                other => {
                    return Err(anyhow::anyhow!(
                        "new message reusing packet id {pid} was not delivered: {:?}",
                        other.map(|m| m.payload)
                    ));
                }
            }
            let _ = resumed.disconnect().await;
            let _ = subscriber.disconnect().await;

            if let Some(m) = second {
                return Err(anyhow::anyhow!(
                    "QoS 2 PUBLISH retransmitted after session resume was delivered a second time \
                     (payload {:?}) [MQTT-4.3.3-10]",
                    m.payload
                ));
            }
            Ok(())
        });

        match result {
            Ok(()) => TestResult::passed(self.name(), "functional_v5", start.elapsed()),
            Err(e) => TestResult::failed(self.name(), "functional_v5", start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}
