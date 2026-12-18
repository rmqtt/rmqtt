//! GitHub issue #596 — MQTT 5.0: a PUBLISH whose total size fits the
//! subscriber's Maximum Packet Size exactly (or 1-3 bytes below it) is
//! discarded as too large.
//!
//! <https://github.com/rmqtt/rmqtt/issues/596>
//!
//! ## Defect
//!
//! MQTT 5.0 section 3.1.2.11.4 bounds the **whole** packet:
//!
//! - "The packet size is the total number of bytes in an MQTT Control Packet,
//!   as defined in section 2.1.4" — i.e. Fixed Header **plus** Remaining
//!   Length (section 2.1.4).
//! - The Server MUST NOT send packets exceeding Maximum Packet Size
//!   **[MQTT-3.1.2-24]**; a packet that is too large must be discarded
//!   without sending it and treated as completed **[MQTT-3.1.2-25]**.
//!
//! A packet of size M therefore fits a Maximum Packet Size of M and must be
//! delivered; only size M+1 and above may be discarded.
//!
//! Current broker (`rmqtt-codec/src/v5/codec.rs`): `set_max_outbound_size`
//! stores `M - 5` (worst-case 1-byte fixed header + 4-byte Remaining Length
//! varint) and `Codec::encode` compares `encoded_size()` — the Remaining
//! Length only — against it. With a 2-byte fixed header (Remaining Length
//! < 128) the effective total-size limit is therefore **M - 3**; with a
//! 3-byte header (Remaining Length 128..=16383) it is **M - 2**. The
//! subscriber connection stays up (#517 turns the encode error into a silent
//! discard with `message_dropped(MessageTooLarge)`), so the loss is silent.
//!
//! ## Cases
//!
//! * `issue596_publish_at_max_packet_size_v5` — subscriber Maximum Packet
//!   Size M = 100, forwarded PUBLISH sizes M-4..=M+1 (96..=101 bytes). All
//!   of 96..=100 fit and MUST be delivered; 101 exceeds M and MUST be
//!   discarded. Reproduces the issue: 98, 99 and 100 are dropped today.
//!   Fails on the unfixed broker, passes after the fix.
//! * `issue596_publish_at_max_packet_size_hdr3_v5` — same boundary with
//!   M = 200 and a 3-byte fixed header (Remaining Length >= 128), where the
//!   off-by-one is 2 instead of 3: 197 and 198 arrive while 199 and 200 are
//!   wrongly discarded. Fails on the unfixed broker, passes after the fix.
//!
//! Both cases calibrate the forwarded PUBLISH overhead from a delivered
//! control message (by re-encoding the received message with the codec, so
//! broker-added properties such as the default Message Expiry Interval are
//! accounted for), then publish payloads sized so the forwarded packet total
//! is exactly M-4..=M. A small sentinel message after the boundary batch is
//! the positive control for routing/liveness: if it does not arrive the
//! negative assertion ("M+1 not delivered") is not trusted.
//!
//! Fixture: none (harness default config, MQTT 1883).

use std::time::{Duration, Instant};

use anyhow::bail;
use bytes::BytesMut;
use rmqtt_codec::types::Publish;
use rmqtt_codec::v5::{Codec as CodecV5, Packet as PacketV5, PublishProperties, SubscribeAckReason};
use tokio_util::codec::Encoder;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::client::IncomingMessage;
use crate::mqtt::v5::MqttV5Client;

const SUITE: &str = "functional_v5";
const PUBACK_TIMEOUT: Duration = Duration::from_secs(5);
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Length of the MQTT Remaining Length variable-length integer.
fn var_int_len(val: usize) -> usize {
    if val < 128 {
        1
    } else if val < 16_384 {
        2
    } else if val < 2_097_152 {
        3
    } else {
        4
    }
}

/// Total fixed-header length (1 type byte + Remaining Length varint) of a
/// packet whose total wire size is `total`.
fn fixed_header_len_of_total(total: usize) -> Option<usize> {
    (2..=5).find(|&h| total >= h && var_int_len(total - h) == h - 1)
}

/// Exact wire size of the forwarded PUBLISH as the subscriber sees it,
/// reconstructed from the decoded message and encoded with the same codec.
///
/// The test subscriber declares Topic Alias Maximum = 0 in CONNECT, so the
/// broker attaches no Topic Alias property; every other property is exposed
/// on [`IncomingMessage`].
fn forwarded_publish_len(msg: &IncomingMessage) -> usize {
    let properties = PublishProperties {
        topic_alias: None,
        correlation_data: msg.correlation_data.clone(),
        message_expiry_interval: msg.message_expiry_interval,
        content_type: msg.content_type.clone(),
        user_properties: msg.user_properties.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        is_utf8_payload: msg.is_utf8_payload,
        response_topic: msg.response_topic.clone(),
        subscription_ids: msg.subscription_ids.clone(),
    };
    let publish = Publish {
        dup: msg.dup,
        retain: msg.retain,
        qos: msg.qos,
        topic: msg.topic.clone(),
        packet_id: msg.packet_id,
        payload: msg.payload.clone(),
        properties: Some(properties),
    };
    let mut dst = BytesMut::new();
    let mut codec = CodecV5::new(0, 0);
    codec
        .encode(PacketV5::Publish(Box::new(publish)), &mut dst)
        .expect("re-encoding a received PUBLISH must succeed");
    dst.len()
}

async fn publish_qos1(
    client: &mut MqttV5Client,
    topic: &str,
    payload: &[u8],
    what: &str,
) -> anyhow::Result<()> {
    client.publish(topic, payload, QoS::AtLeastOnce, false).await?;
    let (packet_id, reason_code) = client
        .recv_puback_reason(PUBACK_TIMEOUT)
        .await
        .ok_or_else(|| anyhow::anyhow!("{what}: no PUBACK from the broker"))?;
    if reason_code >= 0x80 {
        bail!("{what}: broker rejected the QoS 1 PUBLISH with PUBACK 0x{reason_code:02X} (packet id {packet_id})");
    }
    Ok(())
}

/// Collect incoming messages until the sentinel arrives or the budget expires.
async fn collect_until(client: &mut MqttV5Client, sentinel: &[u8], budget: Duration) -> Vec<IncomingMessage> {
    let mut out = Vec::new();
    let deadline = Instant::now() + budget;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match client.recv_message_timeout(left).await {
            Some(msg) => {
                let done = msg.payload.as_ref() == sentinel;
                out.push(msg);
                if done {
                    break;
                }
            }
            None => break,
        }
    }
    out
}

async fn boundary_case(
    addr: &str,
    label: &str,
    max_packet_size: u32,
    calibration_payload_len: usize,
) -> anyhow::Result<()> {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tag = &suffix[..8];
    let topic = format!("issue596/{label}/{tag}");

    let mut subscriber = MqttV5Client::connect_with_options(
        addr,
        &format!("issue596-sub-{label}-{tag}"),
        DELIVERY_TIMEOUT,
        true,
        60,
        None,
        None,
        None,
        None,
        None,
        Some(max_packet_size),
    )
    .await?;
    let mut publisher =
        MqttV5Client::connect(addr, &format!("issue596-pub-{label}-{tag}"), DELIVERY_TIMEOUT).await?;

    let ack = subscriber.subscribe(&topic, QoS::AtLeastOnce).await?;
    if ack.status.is_empty() || ack.status.iter().any(|s| !matches!(s, SubscribeAckReason::GrantedQos1)) {
        bail!("SUBACK did not grant QoS 1 for {topic}: {:?}", ack.status);
    }

    // ---- calibration: measure the forwarded PUBLISH overhead ------------
    let calibration = vec![b'c'; calibration_payload_len];
    publish_qos1(&mut publisher, &topic, &calibration, "calibration").await?;
    let calibration_msg = subscriber.recv_message_timeout(DELIVERY_TIMEOUT).await.ok_or_else(|| {
        anyhow::anyhow!(
            "calibration message was not delivered (positive control failed; subscriber connected={})",
            subscriber.is_connected()
        )
    })?;
    if calibration_msg.payload.as_ref() != calibration.as_slice() {
        bail!("calibration payload mismatch: {:?}", calibration_msg.payload);
    }
    let calibration_total = forwarded_publish_len(&calibration_msg);
    let overhead = calibration_total.checked_sub(calibration.len()).ok_or_else(|| {
        anyhow::anyhow!("calibration total {calibration_total} is smaller than its payload")
    })?;

    let targets: Vec<u32> = (max_packet_size - 4..=max_packet_size + 1).collect();
    let target_header = fixed_header_len_of_total(max_packet_size as usize)
        .ok_or_else(|| anyhow::anyhow!("test setup: {max_packet_size} is not an encodable packet size"))?;
    let calibration_header = fixed_header_len_of_total(calibration_total).ok_or_else(|| {
        anyhow::anyhow!("test setup: calibration packet {calibration_total} is not encodable")
    })?;
    if calibration_header != target_header {
        bail!(
            "test setup: calibration packet is {calibration_total} bytes with a {calibration_header}-byte \
             fixed header, but the boundary targets need a {target_header}-byte fixed header"
        );
    }

    let mut payloads: Vec<(u32, Vec<u8>)> = Vec::with_capacity(targets.len());
    for &target in &targets {
        if fixed_header_len_of_total(target as usize) != Some(target_header) {
            bail!("test setup: boundary target {target} is not in the {target_header}-byte header regime");
        }
        let prefix = format!("s{target}:");
        let payload_len = (target as usize).checked_sub(overhead).ok_or_else(|| {
            anyhow::anyhow!("test setup: overhead {overhead} is not smaller than target {target}")
        })?;
        if payload_len <= prefix.len() {
            bail!("test setup: target {target} leaves no room for the payload after overhead {overhead}");
        }
        let mut payload = Vec::with_capacity(payload_len);
        payload.extend_from_slice(prefix.as_bytes());
        payload.resize(payload_len, b'x');
        payloads.push((target, payload));
    }

    // ---- publish the boundary batch + positive-control sentinel ---------
    for (target, payload) in &payloads {
        publish_qos1(&mut publisher, &topic, payload, &format!("boundary target {target}")).await?;
    }
    let sentinel = b"__issue596_sentinel__";
    publish_qos1(&mut publisher, &topic, sentinel, "sentinel").await?;
    let received = collect_until(&mut subscriber, sentinel, DELIVERY_TIMEOUT).await;

    if !received.iter().any(|m| m.payload.as_ref() == sentinel) {
        bail!(
            "sentinel message was not delivered within {DELIVERY_TIMEOUT:?} (subscriber connected={}); \
             cannot attribute missing boundary packets to [MQTT-3.1.2-24]",
            subscriber.is_connected()
        );
    }

    // ---- evaluate the boundary ------------------------------------------
    let mut missing_within_limit = Vec::new();
    let mut delivered_over_limit = Vec::new();
    let mut delivered_sizes = Vec::new();
    let mut size_mismatches = Vec::new();
    for (target, payload) in &payloads {
        match received.iter().find(|m| m.payload.as_ref() == payload.as_slice()) {
            Some(msg) => {
                let total = forwarded_publish_len(msg);
                delivered_sizes.push((*target, total));
                if total != *target as usize {
                    size_mismatches.push((*target, total));
                }
                if *target > max_packet_size {
                    delivered_over_limit.push((*target, total));
                }
            }
            None if *target <= max_packet_size => missing_within_limit.push(*target),
            None => {}
        }
    }

    if !size_mismatches.is_empty() {
        bail!("test calibration inconsistency: forwarded PUBLISH sizes differ from their targets: {size_mismatches:?}");
    }
    if !delivered_over_limit.is_empty() {
        bail!(
            "broker sent PUBLISH {delivered_over_limit:?} exceeding the subscriber's Maximum Packet Size \
             {max_packet_size} — violates [MQTT-3.1.2-24]"
        );
    }
    if !missing_within_limit.is_empty() {
        bail!(
            "BUG [MQTT-3.1.2-24]: PUBLISH packet(s) of total size {missing_within_limit:?} bytes fit the \
             subscriber's Maximum Packet Size {max_packet_size} but were discarded; forwarded payload \
             overhead is {overhead} bytes with a {target_header}-byte fixed header (effective limit \
             M - {} bytes); delivered {delivered_sizes:?}",
            5 - target_header
        );
    }
    if !subscriber.is_connected() {
        bail!("subscriber connection was closed after the boundary publishes");
    }

    let _ = publisher.disconnect().await;
    let _ = subscriber.disconnect().await;
    Ok(())
}

pub struct Issue596MaxPacketSizeBoundaryV5Test;

impl TestCase for Issue596MaxPacketSizeBoundaryV5Test {
    fn name(&self) -> &str {
        "issue596_publish_at_max_packet_size_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        run_case(self.name(), "hdr2", 100, 9, &ctx.config.broker_addr)
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

pub struct Issue596MaxPacketSizeBoundaryHdr3V5Test;

impl TestCase for Issue596MaxPacketSizeBoundaryHdr3V5Test {
    fn name(&self) -> &str {
        "issue596_publish_at_max_packet_size_hdr3_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        run_case(self.name(), "hdr3", 200, 150, &ctx.config.broker_addr)
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

fn run_case(name: &str, label: &str, max_packet_size: u32, calibration_len: usize, addr: &str) -> TestResult {
    let start = Instant::now();
    let rt = tokio::runtime::Runtime::new().unwrap();
    match rt.block_on(boundary_case(addr, label, max_packet_size, calibration_len)) {
        Ok(()) => TestResult::passed(name, SUITE, start.elapsed()),
        Err(e) => TestResult::failed(name, SUITE, start.elapsed(), e.to_string()),
    }
}
