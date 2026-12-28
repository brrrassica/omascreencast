//! RTP framing and packetisation for the GameStream media streams (M3-T6).
//!
//! # What is standard and what is provisional
//!
//! The RTP header is RFC 3550 and the H.264/Opus payloads are RFC 6184 and
//! RFC 7587: those parts are not in doubt. A GameStream video packet is
//! Moonlight's `RTP_PACKET` with the extension bit set, four reserved bytes,
//! then `NV_VIDEO_PACKET`: a little-endian 24-bit stream packet index shifted
//! into the high bytes of a word, the frame index, a flags byte
//! (`SOF`/`EOF`/`CONTAINS_PIC_DATA`), extra flags, multi-FEC fields and FEC
//! info. [`video_header`] writes exactly that layout, matching Sunshine's
//! `video_packet_raw_t`.

use std::time::Duration;

/// Length of an RTP header without CSRCs or extensions.
pub const RTP_HEADER_LEN: usize = 12;

/// RTP version this host emits (RFC 3550).
pub const RTP_VERSION: u8 = 2;

/// Payload type for H.264 video, matching the SDP (`gs-rtsp::sdp`).
pub const VIDEO_PAYLOAD_TYPE: u8 = 96;

/// Payload type for Opus audio.
pub const AUDIO_PAYLOAD_TYPE: u8 = 97;

/// RTP clock rate for video, fixed by RFC 6184.
pub const VIDEO_CLOCK_RATE: u32 = 90_000;

/// RTP clock rate for Opus, fixed by RFC 7587.
pub const AUDIO_CLOCK_RATE: u32 = 48_000;

/// Length of the GameStream video payload header (`NV_VIDEO_PACKET`).
pub const GAMESTREAM_VIDEO_HEADER_LEN: usize = 16;

/// Length of the per-frame header Moonlight strips before parsing Annex B.
///
/// The first byte selects the short header (`0x01`, 8 bytes); the frame type
/// sits at byte 3 (1 = P-frame, 2 = IDR, 4 = intra-refresh, 5 = P-frame after
/// reference-frame invalidation). Moonlight discards the frame header before
/// reading the H.264 NAL units, so a packet payload that starts directly with
/// a start code is misparsed and no frame ever completes.
pub const VIDEO_FRAME_HEADER_LEN: usize = 8;

/// Frame type values Moonlight's depacketizer understands in the short header.
pub const FRAME_TYPE_P: u8 = 1;
/// IDR frame type in the short header.
pub const FRAME_TYPE_IDR: u8 = 2;

/// Write the 8-byte short video frame header.
///
/// `latency_100us` is host processing latency in 1/10 ms units; zero is
/// accepted when no backend reports it. `last_payload_len` only matters for
/// codecs other than H.264/HEVC and can be zero there.
pub fn video_frame_header(
    out: &mut Vec<u8>,
    is_idr: bool,
    latency_100us: u16,
    last_payload_len: u16,
) {
    out.push(0x01); // short header
    out.extend_from_slice(&latency_100us.to_le_bytes());
    out.push(if is_idr { FRAME_TYPE_IDR } else { FRAME_TYPE_P });
    out.extend_from_slice(&last_payload_len.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
}

/// Four reserved bytes between the RTP header and `NV_VIDEO_PACKET`.
///
/// Moonlight requires the RTP extension bit in the first header byte and then
/// skips four bytes after the fixed header without parsing them; Sunshine
/// emits the same four zero bytes.
pub const VIDEO_RTP_RESERVED_LEN: usize = 4;

/// The RTP extension bit Moonlight requires on every video header.
pub const VIDEO_RTP_EXTENSION_FLAG: u8 = 0x10;

/// This packet carries picture data.
pub const NV_FLAG_CONTAINS_PIC_DATA: u8 = 0x1;

/// Last packet of a frame.
pub const NV_FLAG_EOF: u8 = 0x2;

/// First packet of a frame.
pub const NV_FLAG_SOF: u8 = 0x4;

/// The multi-FEC marker Sunshine sets on every video packet.
pub const NV_MULTI_FEC_FLAGS: u8 = 0x10;

/// Convert a monotonic presentation timestamp to a 90 kHz RTP timestamp.
///
/// The conversion is done in integer nanoseconds so it cannot drift the way a
/// floating-point multiply does, and it wraps exactly as the 32-bit RTP field
/// is specified to.
#[must_use]
pub fn timestamp_90k(pts: Duration) -> u32 {
    let ticks = (pts.as_nanos() * u128::from(VIDEO_CLOCK_RATE)) / 1_000_000_000;
    ticks as u32
}

/// Convert a monotonic timestamp to a 48 kHz Opus RTP timestamp.
#[must_use]
pub fn timestamp_48k(pts: Duration) -> u32 {
    let ticks = (pts.as_nanos() * u128::from(AUDIO_CLOCK_RATE)) / 1_000_000_000;
    ticks as u32
}

/// How a new RTP timestamp relates to the previous one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimestampOrder {
    /// The first timestamp seen.
    First,
    /// Later than the previous one (a wrap counts as forward).
    Forward,
    /// Identical to the previous one, as several packets of one frame are.
    Equal,
    /// Earlier than the previous one: a bug in the pipeline's clock.
    Regressed,
}

/// Tracks RTP timestamp monotonicity, tolerating 32-bit wrap-around.
///
/// Timestamps are compared as wrapping signed differences, so the wrap at
/// `u32::MAX` is a small forward step and a genuine backwards jump is the only
/// thing reported as a regression.
#[derive(Debug, Clone, Default)]
pub struct TimestampTracker {
    last: Option<u32>,
    regressions: u64,
}

impl TimestampTracker {
    /// Record a timestamp and report its ordering.
    pub fn observe(&mut self, timestamp: u32) -> TimestampOrder {
        let Some(last) = self.last else {
            self.last = Some(timestamp);
            return TimestampOrder::First;
        };
        self.last = Some(timestamp);
        let delta = timestamp.wrapping_sub(last) as i32;
        if delta > 0 {
            TimestampOrder::Forward
        } else if delta == 0 {
            TimestampOrder::Equal
        } else {
            self.regressions = self.regressions.saturating_add(1);
            TimestampOrder::Regressed
        }
    }

    /// How many backwards jumps have been seen.
    #[must_use]
    pub fn regressions(&self) -> u64 {
        self.regressions
    }
}

/// A parsed or to-be-written RTP header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeader {
    /// Marker bit: the last packet of a video frame or audio frame.
    pub marker: bool,
    /// Payload type.
    pub payload_type: u8,
    /// Sequence number, wrapping at 16 bits.
    pub sequence: u16,
    /// Media timestamp in the payload's clock rate.
    pub timestamp: u32,
    /// Synchronisation source.
    pub ssrc: u32,
}

impl RtpHeader {
    /// Serialise the header into `out`.
    pub fn write(&self, out: &mut Vec<u8>) {
        out.push(RTP_VERSION << 6); // no padding, extension, or CSRCs
        out.push((u8::from(self.marker) << 7) | (self.payload_type & 0x7F));
        out.extend_from_slice(&self.sequence.to_be_bytes());
        out.extend_from_slice(&self.timestamp.to_be_bytes());
        out.extend_from_slice(&self.ssrc.to_be_bytes());
    }

    /// Parse the fixed 12-byte header, returning it and the payload offset.
    ///
    /// # Errors
    ///
    /// Returns [`RtpError::Truncated`] for a short buffer and
    /// [`RtpError::Unsupported`] for a version other than 2 or a header with
    /// CSRCs/extensions, which this host never sends and does not need to read.
    pub fn parse(buf: &[u8]) -> Result<(Self, usize), RtpError> {
        if buf.len() < RTP_HEADER_LEN {
            return Err(RtpError::Truncated);
        }
        let version = buf[0] >> 6;
        if version != RTP_VERSION {
            return Err(RtpError::Unsupported("RTP version"));
        }
        if buf[0] & 0x0F != 0 || buf[0] & 0x20 != 0 {
            return Err(RtpError::Unsupported("CSRC or extension"));
        }
        Ok((
            Self {
                marker: buf[1] & 0x80 != 0,
                payload_type: buf[1] & 0x7F,
                sequence: u16::from_be_bytes([buf[2], buf[3]]),
                timestamp: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
                ssrc: u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
            },
            RTP_HEADER_LEN,
        ))
    }
}

/// An encoded video access unit ready to packetise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodedFrame<'a> {
    /// Monotonic frame number, used in the GameStream header.
    pub frame_index: u32,
    /// Encoded bytes (Annex-B or AVCC as the encoder produced them).
    pub data: &'a [u8],
    /// Whether this frame is a keyframe.
    pub is_keyframe: bool,
}

/// Errors the RTP layer can report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtpError {
    /// The buffer is shorter than the fixed header.
    Truncated,
    /// A syntactically valid but unsupported feature was present.
    Unsupported(&'static str),
}

impl std::fmt::Display for RtpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated => f.write_str("truncated RTP header"),
            Self::Unsupported(what) => write!(f, "unsupported RTP feature: {what}"),
        }
    }
}

impl std::error::Error for RtpError {}

/// Write the GameStream video payload header.
///
/// The wire fields are little-endian (`NV_VIDEO_PACKET` is a host struct in
/// Sunshine): a packet index shifted left by eight, the frame index, the
/// flags, and the FEC info word. For a single FEC block the info word carries
/// the packet's index within the frame (bits 12–21), the number of data
/// packets in the frame (bits 22–31) and a zero FEC percentage (bits 4–11).
#[allow(clippy::too_many_arguments)]
pub fn video_header(
    out: &mut Vec<u8>,
    stream_packet_index: u32,
    frame_index: u32,
    start_of_frame: bool,
    end_of_frame: bool,
    packet_in_frame: u32,
    data_packets: u32,
) {
    let mut flags = NV_FLAG_CONTAINS_PIC_DATA;
    if start_of_frame {
        flags |= NV_FLAG_SOF;
    }
    if end_of_frame {
        flags |= NV_FLAG_EOF;
    }
    // The client recovers the index with `>> 8`; the low byte is the sequence
    // extension Sunshine leaves zero.
    out.extend_from_slice(&stream_packet_index.wrapping_shl(8).to_le_bytes());
    out.extend_from_slice(&frame_index.to_le_bytes());
    out.push(flags);
    out.push(0); // extraFlags
    out.push(NV_MULTI_FEC_FLAGS);
    out.push(0); // multiFecBlocks: one block, block 0 of block 0
    // The FEC info word carries the packet's index within the frame (bits
    // 12–21) and the number of data packets in the frame (bits 22–31), ten
    // bits each. A big 4K IDR can exceed 1023 packets: both fields saturate
    // at their maximum, because masking (wrapping) the count back to zero
    // tells the client the block has no packets and its FEC accounting
    // drops the whole frame.
    let fec_info = packet_in_frame.min(FEC_FIELD_MAX) << 12 | data_packets.min(FEC_FIELD_MAX) << 22;
    out.extend_from_slice(&fec_info.to_le_bytes());
}

/// Fragments encoded video frames into RTP packets.
#[derive(Debug, Clone)]
pub struct VideoPacketizer {
    ssrc: u32,
    sequence: u16,
    stream_packet_index: u32,
    max_payload: usize,
}

/// The largest value the 10-bit FEC fields of the GameStream video header can
/// carry.
///
/// Counts wider than this saturate instead of wrapping: a wrapped count reads
/// as a tiny (or empty) FEC block on the client, and its accounting drops the
/// frame — exactly on the huge keyframes where it matters.
const FEC_FIELD_MAX: u32 = 0x3FF;

impl VideoPacketizer {
    /// Create a packetiser whose RTP packets fit within `mtu` bytes.
    ///
    /// The payload budget is the MTU minus the RTP and GameStream headers, so
    /// the caller passes the path MTU (typically 1500) and gets packets that
    /// do not need IP fragmentation.
    #[must_use]
    pub fn new(ssrc: u32, mtu: usize) -> Self {
        let overhead = RTP_HEADER_LEN + VIDEO_RTP_RESERVED_LEN + GAMESTREAM_VIDEO_HEADER_LEN;
        Self {
            ssrc,
            sequence: 0,
            stream_packet_index: 0,
            max_payload: mtu.saturating_sub(overhead).max(1),
        }
    }

    /// The maximum encoded bytes carried in one packet.
    #[must_use]
    pub fn max_payload(&self) -> usize {
        self.max_payload
    }

    /// Packetise one access unit, returning the packets in send order.
    ///
    /// An empty frame still produces one header-only packet so the client sees
    /// the frame's start and end flags rather than a gap.
    pub fn packetize(&mut self, frame: EncodedFrame<'_>, timestamp: u32) -> Vec<Vec<u8>> {
        let chunks: Vec<&[u8]> = if frame.data.is_empty() {
            vec![&[]]
        } else {
            frame.data.chunks(self.max_payload).collect()
        };
        let last = chunks.len() - 1;
        // The count feeds a 10-bit FEC field, so it saturates there rather
        // than at u32::MAX — a value the field could never carry anyway.
        let data_packets = u32::try_from(chunks.len()).unwrap_or(FEC_FIELD_MAX);
        let mut packets = Vec::with_capacity(chunks.len());
        for (index, chunk) in chunks.into_iter().enumerate() {
            let is_last = index == last;
            let mut packet = Vec::with_capacity(
                RTP_HEADER_LEN + VIDEO_RTP_RESERVED_LEN + GAMESTREAM_VIDEO_HEADER_LEN + chunk.len(),
            );
            RtpHeader {
                marker: is_last,
                payload_type: VIDEO_PAYLOAD_TYPE,
                sequence: self.sequence,
                timestamp,
                ssrc: self.ssrc,
            }
            .write(&mut packet);
            // Moonlight requires the extension bit and skips the four reserved
            // bytes that follow the fixed RTP header on video packets.
            packet[0] |= VIDEO_RTP_EXTENSION_FLAG;
            packet.extend_from_slice(&[0u8; VIDEO_RTP_RESERVED_LEN]);
            video_header(
                &mut packet,
                self.stream_packet_index,
                frame.frame_index,
                index == 0,
                is_last,
                u32::try_from(index).unwrap_or(FEC_FIELD_MAX),
                data_packets,
            );
            packet.extend_from_slice(chunk);
            self.sequence = self.sequence.wrapping_add(1);
            self.stream_packet_index = self.stream_packet_index.wrapping_add(1);
            packets.push(packet);
        }
        packets
    }
}

/// Packetises Opus frames into plain RTP packets.
#[derive(Debug, Clone)]
pub struct AudioPacketizer {
    ssrc: u32,
    sequence: u16,
}

impl AudioPacketizer {
    /// Create an audio packetiser with the given SSRC.
    #[must_use]
    pub fn new(ssrc: u32) -> Self {
        Self { ssrc, sequence: 0 }
    }

    /// The sequence number the next packet will carry.
    ///
    /// Audio encryption derives its IV from this, so it must be read before
    /// [`Self::packetize`] advances the counter.
    #[must_use]
    pub fn sequence(&self) -> u16 {
        self.sequence
    }

    /// Wrap one Opus frame in an RTP packet.
    pub fn packetize(&mut self, opus: &[u8], timestamp: u32) -> Vec<u8> {
        let mut packet = Vec::with_capacity(RTP_HEADER_LEN + opus.len());
        RtpHeader {
            // Moonlight reads the second header byte as a plain payload type
            // and rejects anything that is not exactly 97, so the marker bit
            // must stay clear: 0xE1 is not 97 and the whole audio stream is
            // discarded. Sunshine sends 0x80/97 here too.
            marker: false,
            payload_type: AUDIO_PAYLOAD_TYPE,
            sequence: self.sequence,
            timestamp,
            ssrc: self.ssrc,
        }
        .write(&mut packet);
        packet.extend_from_slice(opus);
        self.sequence = self.sequence.wrapping_add(1);
        packet
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_header_identifies_idr_and_p_frames() {
        let mut header = Vec::new();
        video_frame_header(&mut header, true, 0, 1234);
        assert_eq!(
            header,
            [0x01, 0x00, 0x00, FRAME_TYPE_IDR, 0xD2, 0x04, 0x00, 0x00]
        );
        header.clear();
        video_frame_header(&mut header, false, 7, 0);
        assert_eq!(
            header,
            [0x01, 0x07, 0x00, FRAME_TYPE_P, 0x00, 0x00, 0x00, 0x00]
        );
    }

    #[test]
    fn timestamp_uses_the_90khz_clock() {
        assert_eq!(timestamp_90k(Duration::ZERO), 0);
        assert_eq!(timestamp_90k(Duration::from_secs(1)), 90_000);
        assert_eq!(timestamp_90k(Duration::from_millis(1)), 90);
    }

    #[test]
    fn header_round_trips() {
        let header = RtpHeader {
            marker: true,
            payload_type: 96,
            sequence: 65535,
            timestamp: 123_456,
            ssrc: 0xDEAD_BEEF,
        };
        let mut bytes = Vec::new();
        header.write(&mut bytes);
        assert_eq!(bytes.len(), RTP_HEADER_LEN);
        let (parsed, offset) = RtpHeader::parse(&bytes).unwrap();
        assert_eq!(parsed, header);
        assert_eq!(offset, RTP_HEADER_LEN);
    }

    #[test]
    fn parse_rejects_short_and_unsupported_headers() {
        assert_eq!(RtpHeader::parse(&[0; 4]), Err(RtpError::Truncated));
        let mut wrong_version = [0u8; RTP_HEADER_LEN];
        wrong_version[0] = 1 << 6;
        assert_eq!(
            RtpHeader::parse(&wrong_version),
            Err(RtpError::Unsupported("RTP version"))
        );
    }

    #[test]
    fn a_frame_is_fragmented_with_sof_and_eof_flags() {
        // MTU 44 -> payload 12 bytes, so 30 bytes become 3 packets.
        let mut packetizer = VideoPacketizer::new(7, 44);
        assert_eq!(packetizer.max_payload(), 12);
        let data = [0xABu8; 30];
        let packets = packetizer.packetize(
            EncodedFrame {
                frame_index: 5,
                data: &data,
                is_keyframe: true,
            },
            1000,
        );
        assert_eq!(packets.len(), 3);
        for (index, packet) in packets.iter().enumerate() {
            assert_eq!(
                packet[0] & VIDEO_RTP_EXTENSION_FLAG,
                VIDEO_RTP_EXTENSION_FLAG
            );
            let (header, offset) = RtpHeader::parse(packet).unwrap();
            assert_eq!(header.sequence, index as u16);
            assert_eq!(header.timestamp, 1000);
            assert_eq!(header.marker, index == 2);
            // Four reserved bytes follow the fixed RTP header.
            assert_eq!(&packet[offset..offset + 4], &[0; 4]);
            let nv = offset + VIDEO_RTP_RESERVED_LEN;
            let packet_index = u32::from_le_bytes(packet[nv..nv + 4].try_into().unwrap()) >> 8;
            assert_eq!(packet_index, index as u32);
            let frame_word = u32::from_le_bytes(packet[nv + 4..nv + 8].try_into().unwrap());
            assert_eq!(frame_word, 5);
            let flags = packet[nv + 8];
            assert_eq!(flags & NV_FLAG_CONTAINS_PIC_DATA, NV_FLAG_CONTAINS_PIC_DATA);
            assert_eq!(flags & NV_FLAG_SOF != 0, index == 0);
            assert_eq!(flags & NV_FLAG_EOF != 0, index == 2);
            assert_eq!(packet[nv + 10], NV_MULTI_FEC_FLAGS);
            assert_eq!(packet[nv + 11], 0);
            let fec_info = u32::from_le_bytes(packet[nv + 12..nv + 16].try_into().unwrap());
            assert_eq!((fec_info & 0x3FF000) >> 12, index as u32);
            assert_eq!((fec_info & 0xFFC00000) >> 22, 3);
            assert_eq!((fec_info & 0xFF0) >> 4, 0);
        }
        assert_eq!(
            packets[2].len(),
            RTP_HEADER_LEN + VIDEO_RTP_RESERVED_LEN + GAMESTREAM_VIDEO_HEADER_LEN + 6
        );
    }

    #[test]
    fn an_empty_frame_still_emits_one_packet() {
        let mut packetizer = VideoPacketizer::new(1, 1400);
        let packets = packetizer.packetize(
            EncodedFrame {
                frame_index: 0,
                data: &[],
                is_keyframe: false,
            },
            0,
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(
            packets[0].len(),
            RTP_HEADER_LEN + VIDEO_RTP_RESERVED_LEN + GAMESTREAM_VIDEO_HEADER_LEN
        );
    }

    #[test]
    fn fec_fields_saturate_instead_of_wrapping() {
        let mut out = Vec::new();
        // 1500 packets in a frame of 2000: both counts exceed the 10-bit
        // fields a big 4K IDR produces. Masking them (the old behaviour)
        // wrapped 1500 to 476 and 2000 to 976, and the client's FEC
        // accounting then dropped the frame as corrupt.
        video_header(&mut out, 0, 0, true, true, 1500, 2000);
        let fec_info = u32::from_le_bytes(out[out.len() - 4..].try_into().unwrap());
        assert_eq!((fec_info & 0x3FF000) >> 12, 0x3FF);
        assert_eq!((fec_info & 0xFFC00000) >> 22, 0x3FF);
    }

    #[test]
    fn a_frame_with_more_packets_than_the_fec_field_carries_saturates() {
        // 1500 packets of 12 bytes: the shape of a big keyframe burst.
        let mut packetizer = VideoPacketizer::new(1, 44);
        let data = vec![0xABu8; 1500 * packetizer.max_payload()];
        let packets = packetizer.packetize(
            EncodedFrame {
                frame_index: 0,
                data: &data,
                is_keyframe: true,
            },
            0,
        );
        assert_eq!(packets.len(), 1500);
        let nv = RTP_HEADER_LEN + VIDEO_RTP_RESERVED_LEN;
        let fec_info =
            |packet: &[u8]| u32::from_le_bytes(packet[nv + 12..nv + 16].try_into().unwrap());
        // Every packet of the frame reports the saturated totals.
        assert_eq!((fec_info(&packets[0]) & 0xFFC00000) >> 22, 0x3FF);
        assert_eq!((fec_info(&packets[1499]) & 0xFFC00000) >> 22, 0x3FF);
        assert_eq!((fec_info(&packets[1499]) & 0x3FF000) >> 12, 0x3FF);
    }

    #[test]
    fn sequence_and_stream_index_wrap() {
        let mut packetizer = VideoPacketizer::new(1, 48);
        packetizer.sequence = u16::MAX;
        packetizer.stream_packet_index = u32::MAX;
        let packets = packetizer.packetize(
            EncodedFrame {
                frame_index: 0,
                data: &[0; 24],
                is_keyframe: false,
            },
            0,
        );
        assert_eq!(packets.len(), 2);
        assert_eq!(packetizer.sequence, 1);
        assert_eq!(packetizer.stream_packet_index, 1);
    }

    #[test]
    fn timestamp_tracking_tolerates_wrap_and_flags_real_regressions() {
        let mut tracker = TimestampTracker::default();
        assert_eq!(tracker.observe(100), TimestampOrder::First);
        assert_eq!(tracker.observe(100), TimestampOrder::Equal);
        assert_eq!(tracker.observe(190), TimestampOrder::Forward);
        assert_eq!(tracker.observe(150), TimestampOrder::Regressed);
        assert_eq!(tracker.regressions(), 1);
        // Wrapping past u32::MAX is forward, not a regression.
        let mut wrapping = TimestampTracker::default();
        assert_eq!(wrapping.observe(u32::MAX - 5), TimestampOrder::First);
        assert_eq!(wrapping.observe(4), TimestampOrder::Forward);
        assert_eq!(wrapping.regressions(), 0);
    }

    #[test]
    fn audio_packets_are_plain_rtp() {
        let mut packetizer = AudioPacketizer::new(9);
        let packet = packetizer.packetize(&[1, 2, 3], 480);
        let (header, offset) = RtpHeader::parse(&packet).unwrap();
        assert_eq!(header.payload_type, AUDIO_PAYLOAD_TYPE);
        // Moonlight compares the whole second byte against 97, so no marker.
        assert!(!header.marker);
        assert_eq!(packet[1], AUDIO_PAYLOAD_TYPE);
        assert_eq!(&packet[offset..], &[1, 2, 3]);
        assert_eq!(packetizer.sequence, 1);
    }
}
