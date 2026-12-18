use std::cell::Cell;

use bytes::{Buf, BytesMut};
use tokio_util::codec::{Decoder, Encoder};

use super::{decode::decode_packet, encode::EncodeLtd, Packet};
use crate::error::{DecodeError, EncodeError};
use crate::types::{FixedHeader, MAX_PACKET_SIZE};
use crate::utils::decode_variable_length;

/// MQTT v5.0 protocol codec implementing `tokio_util::codec` Decoder/Encoder
///
/// Handles MQTT v5.0 wire format framing including:
/// - Fixed header decoding with configurable max inbound packet size
/// - Variable-length integer parsing
/// - Configurable max outbound packet size enforcement
/// - Frame reassembly across multiple network reads
/// - Negotiation flags tracking (problem info, retain, subscription IDs)
#[derive(Debug, Clone)]
pub struct Codec {
    state: Cell<DecodeState>,
    max_in_size: Cell<u32>,
    max_out_size: Cell<u32>,
    flags: Cell<CodecFlags>,
}

bitflags::bitflags! {
    #[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct CodecFlags: u8 {
        const NO_PROBLEM_INFO = 0b0000_0001;
        const NO_RETAIN       = 0b0000_0010;
        const NO_SUB_IDS      = 0b0000_1000;
    }
}

#[derive(Debug, Clone, Copy)]
enum DecodeState {
    FrameHeader,
    Frame(FixedHeader),
}

impl Codec {
    /// Create `Codec` instance
    pub fn new(max_in_size: u32, max_out_size: u32) -> Self {
        Codec {
            state: Cell::new(DecodeState::FrameHeader),
            max_in_size: Cell::new(max_in_size),
            max_out_size: Cell::new(max_out_size),
            flags: Cell::new(CodecFlags::empty()),
        }
    }

    /// Set max inbound frame size.
    ///
    /// If max size is set to `0`, size is unlimited.
    /// By default max size is set to `0`
    pub fn max_inbound_size(&self) -> u32 {
        self.max_in_size.get()
    }

    /// Set max outbound frame size.
    ///
    /// If max size is set to `0`, size is unlimited.
    /// By default max size is set to `0`
    pub fn max_outbound_size(&self) -> u32 {
        self.max_out_size.get()
    }

    /// Set max inbound frame size.
    ///
    /// If max size is set to `0`, size is unlimited.
    /// By default max size is set to `0`
    pub fn set_max_inbound_size(&mut self, size: u32) {
        self.max_in_size.set(size);
    }

    /// Set max outbound frame size.
    ///
    /// `size` is the peer's MQTT 5.0 Maximum Packet Size: the total encoded
    /// packet size including the fixed header (section 2.1.4).
    /// If max size is set to `0`, size is unlimited.
    /// By default max size is set to `0`
    pub fn set_max_outbound_size(&mut self, size: u32) {
        self.max_out_size.set(size);
    }

    #[inline]
    #[allow(dead_code)]
    pub(crate) fn retain_available(&self) -> bool {
        !self.flags.get().contains(CodecFlags::NO_RETAIN)
    }

    #[inline]
    #[allow(dead_code)]
    pub(crate) fn sub_ids_available(&self) -> bool {
        !self.flags.get().contains(CodecFlags::NO_SUB_IDS)
    }

    #[inline]
    #[allow(dead_code)]
    pub(crate) fn set_retain_available(&self, val: bool) {
        let mut flags = self.flags.get();
        flags.set(CodecFlags::NO_RETAIN, !val);
        self.flags.set(flags);
    }

    #[inline]
    #[allow(dead_code)]
    pub(crate) fn set_sub_ids_available(&self, val: bool) {
        let mut flags = self.flags.get();
        flags.set(CodecFlags::NO_SUB_IDS, !val);
        self.flags.set(flags);
    }
}

impl Default for Codec {
    fn default() -> Self {
        Self::new(0, 0)
    }
}

impl Decoder for Codec {
    type Item = (Packet, u32);
    type Error = DecodeError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, DecodeError> {
        loop {
            match self.state.get() {
                DecodeState::FrameHeader => {
                    if src.len() < 2 {
                        return Ok(None);
                    }
                    let src_slice = src.as_ref();
                    let first_byte = src_slice[0];
                    match decode_variable_length(&src_slice[1..])? {
                        Some((remaining_length, consumed)) => {
                            // check max message size
                            let max_in_size = self.max_in_size.get();
                            if max_in_size != 0 && max_in_size < remaining_length {
                                log::debug!(
                                    "MaxSizeExceeded max-size: {max_in_size}, remaining: {remaining_length}"
                                );
                                return Err(DecodeError::MaxSizeExceeded {
                                    size: remaining_length,
                                    max: max_in_size,
                                });
                            }
                            src.advance(consumed + 1);
                            self.state.set(DecodeState::Frame(FixedHeader { first_byte, remaining_length }));
                            // todo: validate remaining_length against max frame size config
                            let remaining_length = remaining_length as usize;
                            if src.len() < remaining_length {
                                // todo: subtract?
                                src.reserve(remaining_length); // extend receiving buffer to fit the whole frame -- todo: too eager?
                                return Ok(None);
                            }
                        }
                        None => {
                            return Ok(None);
                        }
                    }
                }
                DecodeState::Frame(fixed) => {
                    if src.len() < fixed.remaining_length as usize {
                        return Ok(None);
                    }
                    let packet_buf = src.split_to(fixed.remaining_length as usize).freeze();
                    let packet = decode_packet(packet_buf, fixed.first_byte)?;
                    self.state.set(DecodeState::FrameHeader);
                    src.reserve(5); // enough to fix 1 fixed header byte + 4 bytes max variable packet length

                    if let Packet::Connect(ref pkt) = packet {
                        let mut flags = self.flags.get();
                        flags.set(CodecFlags::NO_PROBLEM_INFO, !pkt.request_problem_info);
                        self.flags.set(flags);
                    }
                    return Ok(Some((packet, fixed.remaining_length)));
                }
            }
        }
    }
}

/// Length of the MQTT Remaining Length variable-length integer.
#[inline]
fn rem_len_varint_len(remaining_length: usize) -> usize {
    if remaining_length < 128 {
        1
    } else if remaining_length < 16_384 {
        2
    } else if remaining_length < 2_097_152 {
        3
    } else {
        4
    }
}

/// Largest Remaining Length whose packet fits into `max_packet_size` total
/// bytes: `1 + rem_len_varint_len(remaining) + remaining <= max_packet_size`
/// (MQTT 5.0 sections 2.1.4 and 3.1.2.11.4).
///
/// Capped at the largest encodable Remaining Length (`MAX_PACKET_SIZE`).
#[inline]
fn max_content_size(max_packet_size: u32) -> u32 {
    if max_packet_size < 2 {
        // Even a zero-Remaining-Length packet (PINGRESP) is 2 bytes.
        return 0;
    }
    let mut remaining = max_packet_size - 2;
    if remaining >= 128 {
        remaining = max_packet_size - 3;
        if remaining >= 16_384 {
            remaining = max_packet_size - 4;
            if remaining >= 2_097_152 {
                remaining = max_packet_size - 5;
            }
        }
    }
    remaining.min(MAX_PACKET_SIZE)
}

impl Encoder<Packet> for Codec {
    // type Item = Packet;
    type Error = EncodeError;

    fn encode(&mut self, mut item: Packet, dst: &mut BytesMut) -> Result<(), EncodeError> {
        // handle [MQTT 3.1.2.11.7]
        if self.flags.get().contains(CodecFlags::NO_PROBLEM_INFO) {
            match item {
                Packet::PublishAck(ref mut pkt) | Packet::PublishReceived(ref mut pkt) => {
                    pkt.properties.clear();
                    let _ = pkt.reason_string.take();
                }
                Packet::PublishRelease(ref mut pkt) | Packet::PublishComplete(ref mut pkt) => {
                    pkt.properties.clear();
                    let _ = pkt.reason_string.take();
                }
                Packet::Subscribe(ref mut pkt) => {
                    pkt.user_properties.clear();
                }
                Packet::SubscribeAck(ref mut pkt) => {
                    pkt.properties.clear();
                    let _ = pkt.reason_string.take();
                }
                Packet::Unsubscribe(ref mut pkt) => {
                    pkt.user_properties.clear();
                }
                Packet::UnsubscribeAck(ref mut pkt) => {
                    pkt.properties.clear();
                    let _ = pkt.reason_string.take();
                }
                Packet::Auth(ref mut pkt) => {
                    pkt.user_properties.clear();
                    let _ = pkt.reason_string.take();
                }
                _ => (),
            }
        }

        let max_out_size = self.max_out_size.get();
        let content_limit = if max_out_size != 0 { max_content_size(max_out_size) } else { MAX_PACKET_SIZE };
        let content_size = item.encoded_size(content_limit);
        let total_size = content_size.saturating_add(1).saturating_add(rem_len_varint_len(content_size));
        let max_size = if max_out_size != 0 { max_out_size } else { MAX_PACKET_SIZE };
        if content_size > content_limit as usize || (max_out_size != 0 && total_size > max_out_size as usize)
        {
            return Err(EncodeError::OverMaxPacketSize {
                size: total_size.min(u32::MAX as usize) as u32,
                max: max_size,
            });
        }
        dst.reserve(content_size + 5);
        item.encode(dst, content_size as u32)?; // safe: content_size <= MAX_PACKET_SIZE
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU16, NonZeroU32};

    use bytes::Bytes;
    use bytestring::ByteString;

    use super::*;
    use crate::types::{Publish, QoS};
    use crate::v5::{PublishAck, PublishAckReason, PublishProperties, UserProperties};

    #[test]
    fn test_max_size() {
        let mut codec = Codec::new(5, 5);
        let mut buf = BytesMut::new();
        buf.extend_from_slice(b"\0\x09");
        assert_eq!(
            codec.decode(&mut buf).map_err(|e| matches!(e, DecodeError::MaxSizeExceeded { .. })),
            Err(true)
        );
    }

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

    /// Build a QoS 1 PUBLISH whose Remaining Length is exactly `content_len`.
    fn publish_with_content_len(content_len: usize, with_expiry: bool) -> Packet {
        const TOPIC: &str = "t/596";
        let properties = PublishProperties {
            message_expiry_interval: with_expiry.then(|| NonZeroU32::new(300).unwrap()),
            ..Default::default()
        };
        // topic (2 + len) + packet id (2) + property block (length varint + expiry property)
        let base = 2 + TOPIC.len() + 2 + if with_expiry { 1 + 5 } else { 1 };
        assert!(content_len >= base, "content_len {content_len} is smaller than the fixed fields {base}");
        Packet::Publish(Box::new(Publish {
            dup: false,
            retain: false,
            qos: QoS::AtLeastOnce,
            topic: ByteString::from_static(TOPIC),
            packet_id: NonZeroU16::new(1),
            properties: Some(properties),
            payload: Bytes::from(vec![b'x'; content_len - base]),
        }))
    }

    fn encode_with_limit(packet: Packet, max_packet_size: u32) -> (Result<(), EncodeError>, Vec<u8>) {
        let mut codec = Codec::new(0, 0);
        codec.set_max_outbound_size(max_packet_size);
        let mut dst = BytesMut::new();
        let res = codec.encode(packet, &mut dst);
        (res, dst.to_vec())
    }

    /// GitHub issue #596 — [MQTT-3.1.2-24]: Maximum Packet Size bounds the
    /// **total** packet size, `1 + var_int_len(Remaining Length) + Remaining
    /// Length` (section 2.1.4), not the Remaining Length alone.
    ///
    /// The pre-fix codec subtracted the worst-case 5-byte fixed header from
    /// the client's limit and compared the Remaining Length against it, so a
    /// PUBLISH whose total size is exactly the limit (or 1-3 bytes below it,
    /// depending on the Remaining Length varint length) was rejected with
    /// `OverMaxPacketSize`. Each content length here spans one of the four
    /// Remaining Length varint lengths (1..=4 bytes => 2..=5-byte fixed header).
    #[test]
    fn test_outbound_max_packet_size_total_size_boundary() {
        for &content_len in &[16usize, 70, 120, 127, 128, 200, 500, 16_383, 16_384, 20_000, 2_097_160] {
            for with_expiry in [false, true] {
                let packet = publish_with_content_len(content_len, with_expiry);
                let header_len = 1 + var_int_len(content_len);
                let total = content_len + header_len;

                // Unbounded encode is the ground truth for the wire size.
                let (unbounded, wire) = encode_with_limit(packet.clone(), 0);
                assert!(unbounded.is_ok(), "unbounded encode failed: {unbounded:?}");
                assert_eq!(wire.len(), total, "builder mismatch (content_len={content_len})");

                // Exactly the Maximum Packet Size: must be encoded, not discarded.
                let (at_limit, wire) = encode_with_limit(packet.clone(), total as u32);
                assert!(
                    at_limit.is_ok(),
                    "PUBLISH of exactly {total} bytes (fixed header {header_len} + remaining \
                     {content_len}) was rejected against Maximum Packet Size {total}: {at_limit:?} \
                     (content_len={content_len}, with_expiry={with_expiry})"
                );
                assert_eq!(wire.len(), total, "encoded wire size must match the limit");

                // One byte over the limit: must be rejected without writing.
                let (over_limit, wire) = encode_with_limit(packet, (total - 1) as u32);
                assert!(
                    matches!(over_limit, Err(EncodeError::OverMaxPacketSize { .. })),
                    "PUBLISH of {total} bytes must be rejected against Maximum Packet Size {}: \
                     {over_limit:?}",
                    total - 1
                );
                assert!(wire.is_empty(), "a rejected PUBLISH must not be partially written");
            }
        }
    }

    /// Zero-Remaining-Length packets (PINGRESP is 2 bytes) and ACK packets must
    /// obey the same total-size check, and tiny Maximum Packet Sizes must fail
    /// cleanly instead of wrapping the `encoded_size` subtractions.
    #[test]
    fn test_outbound_max_packet_size_zero_content_and_tiny_limits() {
        let (ok, wire) = encode_with_limit(Packet::PingResponse, 2);
        assert!(ok.is_ok(), "PINGRESP (2 bytes) must fit Maximum Packet Size 2: {ok:?}");
        assert_eq!(wire, vec![0xD0, 0x00]);
        let (over, wire) = encode_with_limit(Packet::PingResponse, 1);
        assert!(
            matches!(over, Err(EncodeError::OverMaxPacketSize { size: 2, max: 1 })),
            "PINGRESP must be rejected against Maximum Packet Size 1: {over:?}"
        );
        assert!(wire.is_empty());

        // Minimal PUBACK = fixed header 2 + packet id 2 + reason code 1 + empty properties 1.
        let ack = Packet::PublishAck(PublishAck {
            packet_id: NonZeroU16::new(1).unwrap(),
            reason_code: PublishAckReason::Success,
            properties: UserProperties::default(),
            reason_string: None,
        });
        let (ok, wire) = encode_with_limit(ack.clone(), 6);
        assert!(ok.is_ok(), "minimal PUBACK (6 bytes) must fit Maximum Packet Size 6: {ok:?}");
        assert_eq!(wire.len(), 6);
        let (over, wire) = encode_with_limit(ack, 5);
        assert!(
            matches!(over, Err(EncodeError::OverMaxPacketSize { .. })),
            "PUBACK must be rejected against Maximum Packet Size 5: {over:?}"
        );
        assert!(wire.is_empty());
    }
}
