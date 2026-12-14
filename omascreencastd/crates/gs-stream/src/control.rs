//! The GameStream control channel (M3-T8).
//!
//! # Provisional wire format
//!
//! The framing is the documented GameStream shape: a 4-byte big-endian header
//! of `opcode: u16` followed by `payload length: u16`, then the payload. The
//! **opcode values** are provisional: they are a capture fact that M0-T5 has
//! not pinned yet. They are declared in one place ([`opcode`]) and fixed by
//! tests, so a trace corrects this module and nothing else.
//!
//! # What the host does with the channel
//!
//! Input is explicitly out of scope (D8): an input-bearing packet is
//! acknowledged and discarded, never parsed. The channel answers pings, notes
//! loss statistics and IDR requests (forcing a keyframe is not wired to the
//! encoder yet), and terminates the session on a client termination or a
//! timeout.

use std::time::Duration;

/// Length of the control-channel header.
pub const CONTROL_HEADER_LEN: usize = 4;

/// Largest payload accepted from a client.
///
/// A control payload is a handful of bytes; the bound stops a malformed length
/// field from making the host buffer gigabytes.
pub const MAX_CONTROL_PAYLOAD: usize = 16 * 1024;

/// Provisional opcode values, pending the M0-T5 capture.
pub mod opcode {
    /// Keep-alive from the client.
    pub const PING: u16 = 0x0200;
    /// Loss statistics from the client.
    pub const LOSS_STATS: u16 = 0x0201;
    /// The client asks for a keyframe.
    pub const REQUEST_IDR: u16 = 0x0302;
    /// The client ends the session.
    pub const TERMINATION: u16 = 0x0100;
    /// Any input-bearing packet (keyboard, mouse, gamepad, touch).
    pub const INPUT: u16 = 0x0007;
}

/// What a control opcode means to the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlKind {
    /// Keep-alive.
    Ping,
    /// Loss statistics.
    LossStats,
    /// A keyframe request.
    RequestIdr,
    /// A client-initiated end of session.
    Termination,
    /// Input, which 0.2.0 acknowledges and discards (D8).
    Input,
    /// An opcode this build does not know; treated like input so a newer
    /// client cannot wedge the session.
    Unknown(u16),
}

impl ControlKind {
    /// Classify an opcode.
    #[must_use]
    pub fn from_opcode(opcode: u16) -> Self {
        match opcode {
            opcode::PING => Self::Ping,
            opcode::LOSS_STATS => Self::LossStats,
            opcode::REQUEST_IDR => Self::RequestIdr,
            opcode::TERMINATION => Self::Termination,
            opcode::INPUT => Self::Input,
            other => Self::Unknown(other),
        }
    }

    /// Whether this packet carries input that must be discarded.
    #[must_use]
    pub fn is_input(self) -> bool {
        matches!(self, Self::Input | Self::Unknown(_))
    }
}

/// Errors the control codec can report.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ControlError {
    /// The length field exceeds [`MAX_CONTROL_PAYLOAD`].
    #[error("control payload of {0} bytes exceeds the {MAX_CONTROL_PAYLOAD}-byte limit")]
    Oversized(usize),
}

/// One control-channel message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlFrame {
    /// Wire opcode.
    pub opcode: u16,
    /// Opaque payload; interpretation belongs to the opcode's owner.
    pub payload: Vec<u8>,
}

impl ControlFrame {
    /// Build a frame for a semantic kind.
    #[must_use]
    pub fn new(kind: ControlKind, payload: Vec<u8>) -> Self {
        let opcode = match kind {
            ControlKind::Ping => opcode::PING,
            ControlKind::LossStats => opcode::LOSS_STATS,
            ControlKind::RequestIdr => opcode::REQUEST_IDR,
            ControlKind::Termination => opcode::TERMINATION,
            ControlKind::Input => opcode::INPUT,
            ControlKind::Unknown(value) => value,
        };
        Self { opcode, payload }
    }

    /// What this frame means to the host.
    #[must_use]
    pub fn kind(&self) -> ControlKind {
        ControlKind::from_opcode(self.opcode)
    }

    /// Append the wire form to `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.opcode.to_be_bytes());
        out.extend_from_slice(&(self.payload.len() as u16).to_be_bytes());
        out.extend_from_slice(&self.payload);
    }

    /// The wire form.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(CONTROL_HEADER_LEN + self.payload.len());
        self.encode_into(&mut out);
        out
    }

    /// Parse one frame from the front of `buf`.
    ///
    /// Returns `Ok(None)` when more bytes are needed, and the parsed frame plus
    /// the bytes consumed otherwise.
    ///
    /// # Errors
    ///
    /// [`ControlError::Oversized`] when the length field is implausible.
    pub fn decode(buf: &[u8]) -> Result<Option<(Self, usize)>, ControlError> {
        if buf.len() < CONTROL_HEADER_LEN {
            return Ok(None);
        }
        let opcode = u16::from_be_bytes([buf[0], buf[1]]);
        let length = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
        if length > MAX_CONTROL_PAYLOAD {
            return Err(ControlError::Oversized(length));
        }
        if buf.len() < CONTROL_HEADER_LEN + length {
            return Ok(None);
        }
        let payload = buf[CONTROL_HEADER_LEN..CONTROL_HEADER_LEN + length].to_vec();
        Ok(Some((
            Self { opcode, payload },
            CONTROL_HEADER_LEN + length,
        )))
    }
}

/// A buffering decoder for a byte stream that arrives in arbitrary chunks.
#[derive(Debug, Default)]
pub struct ControlCodec {
    buffer: Vec<u8>,
}

impl ControlCodec {
    /// Create an empty codec.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes from the socket.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    /// Take the next complete frame, if one is buffered.
    ///
    /// # Errors
    ///
    /// [`ControlError::Oversized`] when the header's length field is
    /// implausible; the buffer is then discarded so the stream can resync.
    pub fn next_frame(&mut self) -> Result<Option<ControlFrame>, ControlError> {
        match ControlFrame::decode(&self.buffer) {
            Ok(Some((frame, consumed))) => {
                self.buffer.drain(..consumed);
                Ok(Some(frame))
            }
            Ok(None) => Ok(None),
            Err(error) => {
                self.buffer.clear();
                Err(error)
            }
        }
    }
}

/// What the host should do in response to a control event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlAction {
    /// Nothing to do.
    None,
    /// Echo the ping payload back (the client uses it as a liveness probe).
    ReplyPing(Vec<u8>),
    /// Send a host-initiated ping.
    SendPing,
    /// Force an encoder keyframe.
    RequestIdr,
    /// End the session with a reason.
    Terminate(String),
    /// Acknowledge and discard an input-bearing packet.
    DiscardInput,
}

/// Tracks liveness for one control-channel connection.
#[derive(Debug, Clone)]
pub struct ControlChannel {
    last_activity: Duration,
    ping_interval: Duration,
    timeout: Duration,
    last_ping: Duration,
}

impl ControlChannel {
    /// Create a channel that times a client out after `timeout` and pings it
    /// every `ping_interval`.
    #[must_use]
    pub fn new(now: Duration, ping_interval: Duration, timeout: Duration) -> Self {
        Self {
            last_activity: now,
            ping_interval,
            timeout,
            last_ping: now,
        }
    }

    /// Handle one client frame.
    pub fn on_frame(&mut self, frame: &ControlFrame, now: Duration) -> ControlAction {
        self.last_activity = now;
        // Client activity also answers our liveness probe: there is no point
        // pinging a client we just heard from.
        self.last_ping = now;
        match frame.kind() {
            ControlKind::Ping => ControlAction::ReplyPing(frame.payload.clone()),
            ControlKind::LossStats => ControlAction::None,
            ControlKind::RequestIdr => ControlAction::RequestIdr,
            ControlKind::Termination => ControlAction::Terminate(String::from("client terminated")),
            ControlKind::Input | ControlKind::Unknown(_) => ControlAction::DiscardInput,
        }
    }

    /// Periodic work: time out a silent client or send a ping when due.
    pub fn poll(&mut self, now: Duration) -> ControlAction {
        if now.saturating_sub(self.last_activity) > self.timeout {
            return ControlAction::Terminate(String::from("control channel timed out"));
        }
        if now.saturating_sub(self.last_ping) >= self.ping_interval {
            self.last_ping = now;
            return ControlAction::SendPing;
        }
        ControlAction::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_round_trips() {
        let frame = ControlFrame::new(ControlKind::Ping, vec![1, 2, 3]);
        let bytes = frame.encode();
        assert_eq!(bytes.len(), CONTROL_HEADER_LEN + 3);
        let (parsed, consumed) = ControlFrame::decode(&bytes).unwrap().unwrap();
        assert_eq!(parsed, frame);
        assert_eq!(consumed, bytes.len());
    }

    #[test]
    fn a_codec_reassembles_frames_split_across_reads() {
        let mut codec = ControlCodec::new();
        let bytes = ControlFrame::new(ControlKind::RequestIdr, Vec::new()).encode();
        codec.push(&bytes[..2]);
        assert_eq!(codec.next_frame().unwrap(), None);
        codec.push(&bytes[2..]);
        assert_eq!(
            codec.next_frame().unwrap().unwrap().kind(),
            ControlKind::RequestIdr
        );
        assert_eq!(codec.next_frame().unwrap(), None);
    }

    #[test]
    fn two_frames_in_one_read_are_both_returned() {
        let mut codec = ControlCodec::new();
        let mut bytes = ControlFrame::new(ControlKind::Ping, vec![9]).encode();
        bytes.extend(ControlFrame::new(ControlKind::Termination, Vec::new()).encode());
        codec.push(&bytes);
        assert_eq!(
            codec.next_frame().unwrap().unwrap().kind(),
            ControlKind::Ping
        );
        assert_eq!(
            codec.next_frame().unwrap().unwrap().kind(),
            ControlKind::Termination
        );
    }

    #[test]
    fn an_oversized_length_is_rejected_and_the_buffer_dropped() {
        let mut codec = ControlCodec::new();
        codec.push(&[0x02, 0x00, 0xFF, 0xFF]);
        assert_eq!(
            codec.next_frame(),
            Err(ControlError::Oversized(usize::from(u16::MAX)))
        );
        assert_eq!(codec.next_frame().unwrap(), None);
    }

    #[test]
    fn classification_matches_the_semantic_table() {
        assert_eq!(ControlKind::from_opcode(opcode::PING), ControlKind::Ping);
        assert_eq!(
            ControlKind::from_opcode(opcode::LOSS_STATS),
            ControlKind::LossStats
        );
        assert_eq!(
            ControlKind::from_opcode(opcode::REQUEST_IDR),
            ControlKind::RequestIdr
        );
        assert_eq!(
            ControlKind::from_opcode(opcode::TERMINATION),
            ControlKind::Termination
        );
        assert_eq!(ControlKind::from_opcode(opcode::INPUT), ControlKind::Input);
        assert_eq!(
            ControlKind::from_opcode(0xABCD),
            ControlKind::Unknown(0xABCD)
        );
        assert!(ControlKind::Unknown(1).is_input());
        assert!(!ControlKind::Ping.is_input());
    }

    #[test]
    fn ping_requests_an_echo_and_input_is_discarded() {
        let now = Duration::from_secs(1);
        let mut channel = ControlChannel::new(now, Duration::from_secs(5), Duration::from_secs(15));
        assert_eq!(
            channel.on_frame(&ControlFrame::new(ControlKind::Ping, vec![7]), now),
            ControlAction::ReplyPing(vec![7])
        );
        assert_eq!(
            channel.on_frame(&ControlFrame::new(ControlKind::Input, vec![1]), now),
            ControlAction::DiscardInput
        );
    }

    #[test]
    fn a_silent_client_times_out_and_a_due_ping_is_sent() {
        let start = Duration::from_secs(1);
        let mut channel =
            ControlChannel::new(start, Duration::from_secs(5), Duration::from_secs(15));
        assert_eq!(
            channel.poll(start + Duration::from_secs(5)),
            ControlAction::SendPing
        );
        assert_eq!(
            channel.poll(start + Duration::from_secs(16)),
            ControlAction::Terminate(String::from("control channel timed out"))
        );
        channel.on_frame(
            &ControlFrame::new(ControlKind::Ping, Vec::new()),
            start + Duration::from_secs(17),
        );
        assert_eq!(
            channel.poll(start + Duration::from_secs(17)),
            ControlAction::None
        );
    }
}
