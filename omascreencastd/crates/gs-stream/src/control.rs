//! The GameStream control channel (M3-T8).
//!
//! # Wire format
//!
//! The control channel runs over ENet (reliable UDP) and every application
//! message is AES-GCM encrypted with the `rikey` from `/launch`, using
//! Nvidia's legacy 16-byte IV (`iv[0] = sequence` truncated to one byte). The
//! encrypted packet is
//!
//! ```text
//! encryptedHeaderType: u16 LE (0x0001)
//! length:              u16 LE (sequence + tag + plaintext)
//! sequence:            u32 LE
//! tag:                 16 bytes
//! ciphertext:          AES-128-GCM of the plaintext below
//! ```
//!
//! and the plaintext is a little-endian header `opcode: u16` followed by
//! `payload length: u16`, then the payload. [`ControlKey`] performs that
//! decryption; the opcode table below is the one Moonlight and Sunshine use.
//!
//! # What the host does with the channel
//!
//! Input is explicitly out of scope (D8): an input-bearing packet is
//! acknowledged and discarded, never parsed. The channel answers pings, notes
//! loss statistics and IDR requests (forcing a keyframe is not wired to the
//! encoder yet), and terminates the session on a client termination or a
//! timeout.

use std::time::Duration;

use openssl::symm::{Cipher, decrypt_aead};

/// Length of the control-channel header.
pub const CONTROL_HEADER_LEN: usize = 4;

/// Length of the AES-128 key the control channel uses.
pub const CONTROL_KEY_LEN: usize = 16;

/// Length of the AES-GCM authentication tag.
pub const CONTROL_TAG_LEN: usize = 16;

/// Length of the encrypted envelope header: type (u16 LE), length (u16 LE)
/// and sequence (u32 LE).
const ENCRYPTED_HEADER_LEN: usize = 8;

/// Largest payload accepted from a client.
///
/// A control payload is a handful of bytes; the bound stops a malformed length
/// field from making the host buffer gigabytes.
pub const MAX_CONTROL_PAYLOAD: usize = 16 * 1024;

/// Control opcodes, matching Moonlight's `ControlStream.c` and Sunshine's
/// `packetTypes` table.
pub mod opcode {
    /// Keep-alive from the client.
    pub const PING: u16 = 0x0200;
    /// Loss statistics from the client.
    pub const LOSS_STATS: u16 = 0x0201;
    /// The client asks for a keyframe.
    pub const REQUEST_IDR: u16 = 0x0302;
    /// The client ends the session.
    pub const TERMINATION: u16 = 0x0109;
    /// Any input-bearing packet (keyboard, mouse, gamepad, touch).
    pub const INPUT: u16 = 0x0206;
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
    /// The AES key was not [`CONTROL_KEY_LEN`] bytes.
    #[error("the control key must be {CONTROL_KEY_LEN} bytes, got {0}")]
    KeyLength(usize),
    /// The key was not valid hexadecimal.
    #[error("the control key is not valid hexadecimal")]
    KeyHex,
    /// The packet was shorter than its header and tag, or its length field
    /// disagreed with the bytes received.
    #[error("control packet is truncated")]
    Truncated,
    /// The GCM tag did not verify: the key is wrong or the packet was
    /// tampered with.
    #[error("control packet authentication failed")]
    Authentication,
    /// The packet's sequence is not ahead of the last accepted one within the
    /// wrap-around window: a replay of a datagram already decrypted.
    #[error("control packet sequence is a replay")]
    Replay,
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

    /// Append the wire form (little-endian, as Moonlight sends it) to `out`.
    ///
    /// # Errors
    ///
    /// [`ControlError::Oversized`] when the payload is longer than the
    /// 16-bit length field can carry: writing it anyway would truncate the
    /// length and the receiver would read a corrupt frame.
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), ControlError> {
        let length = u16::try_from(self.payload.len())
            .map_err(|_| ControlError::Oversized(self.payload.len()))?;
        out.extend_from_slice(&self.opcode.to_le_bytes());
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(&self.payload);
        Ok(())
    }

    /// The wire form.
    ///
    /// # Errors
    ///
    /// [`ControlError::Oversized`] when the payload cannot be carried by the
    /// 16-bit length field.
    pub fn encode(&self) -> Result<Vec<u8>, ControlError> {
        let mut out = Vec::with_capacity(CONTROL_HEADER_LEN + self.payload.len());
        self.encode_into(&mut out)?;
        Ok(out)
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
        let opcode = u16::from_le_bytes([buf[0], buf[1]]);
        let length = usize::from(u16::from_le_bytes([buf[2], buf[3]]));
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

/// AES-128-GCM key for the control channel, from `/launch`'s `rikey`.
///
/// The key is never printed: [`Debug`] redacts it so a log line cannot leak it.
#[derive(Clone, PartialEq, Eq)]
pub struct ControlKey {
    key: [u8; CONTROL_KEY_LEN],
}

impl ControlKey {
    /// Build a key from raw bytes, which must be exactly
    /// [`CONTROL_KEY_LEN`] long.
    ///
    /// # Errors
    ///
    /// [`ControlError::KeyLength`] when the slice is the wrong size.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ControlError> {
        let key: [u8; CONTROL_KEY_LEN] = bytes
            .try_into()
            .map_err(|_| ControlError::KeyLength(bytes.len()))?;
        Ok(Self { key })
    }

    /// Build a key from the hexadecimal `rikey` string.
    ///
    /// # Errors
    ///
    /// [`ControlError::KeyHex`] when the string is not hexadecimal, or
    /// [`ControlError::KeyLength`] when it does not decode to
    /// [`CONTROL_KEY_LEN`] bytes.
    pub fn from_hex(hex: &str) -> Result<Self, ControlError> {
        Self::from_bytes(&decode_hex(hex).ok_or(ControlError::KeyHex)?)
    }

    /// Decrypt one ENet payload from the client.
    ///
    /// Returns `Ok(None)` for an envelope this build does not speak (a jumbo
    /// packet, or one without the Nvidia encrypted-header type).
    ///
    /// # Errors
    ///
    /// [`ControlError::Truncated`] when the packet disagrees with its own
    /// length field, and [`ControlError::Authentication`] when the tag does
    /// not verify.
    pub fn decrypt(&self, packet: &[u8]) -> Result<Option<ControlMessage>, ControlError> {
        Ok(self
            .decrypt_with_sequence(packet)?
            .map(|(_, message)| message))
    }

    /// Decrypt one ENet payload from the client, also returning the wire
    /// sequence number, for a decoder that tracks replay.
    ///
    /// # Errors
    ///
    /// As [`Self::decrypt`].
    pub fn decrypt_with_sequence(
        &self,
        packet: &[u8],
    ) -> Result<Option<(u32, ControlMessage)>, ControlError> {
        if packet.len() < ENCRYPTED_HEADER_LEN + CONTROL_TAG_LEN {
            return Err(ControlError::Truncated);
        }
        let header_type = u16::from_le_bytes([packet[0], packet[1]]);
        // 0x0002 is the jumbo envelope, which needs SS_ENC_CONTROL_V2; this
        // host never advertises it.
        if header_type != 0x0001 {
            return Ok(None);
        }
        let length = usize::from(u16::from_le_bytes([packet[2], packet[3]]));
        let sequence = u32::from_le_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let tag = &packet[ENCRYPTED_HEADER_LEN..ENCRYPTED_HEADER_LEN + CONTROL_TAG_LEN];
        let ciphertext = &packet[ENCRYPTED_HEADER_LEN + CONTROL_TAG_LEN..];
        let plaintext_len = length
            .checked_sub(4 + CONTROL_TAG_LEN)
            .ok_or(ControlError::Truncated)?;
        if ciphertext.len() < plaintext_len {
            return Err(ControlError::Truncated);
        }
        // Nvidia's legacy IV: 16 bytes, only the low byte of the sequence.
        let mut iv = [0u8; 16];
        iv[0] = sequence as u8;
        let plaintext = decrypt_aead(
            Cipher::aes_128_gcm(),
            &self.key,
            Some(&iv),
            &[],
            &ciphertext[..plaintext_len],
            tag,
        )
        .map_err(|_| ControlError::Authentication)?;
        if plaintext.len() < CONTROL_HEADER_LEN {
            return Err(ControlError::Truncated);
        }
        let opcode = u16::from_le_bytes([plaintext[0], plaintext[1]]);
        let payload_len = usize::from(u16::from_le_bytes([plaintext[2], plaintext[3]]));
        let payload = plaintext
            .get(CONTROL_HEADER_LEN..CONTROL_HEADER_LEN + payload_len)
            .ok_or(ControlError::Truncated)?;
        Ok(Some((
            sequence,
            ControlMessage {
                opcode,
                payload: payload.to_vec(),
            },
        )))
    }
}

/// How far ahead of the last accepted packet a sequence may jump and still be
/// accepted.
///
/// The channel is ENet and therefore ordered and reliable, so a legitimate
/// client never leaves a hole: a forward distance past the window is treated
/// the same as a replay. Anything behind the last accepted sequence —
/// including the exact same sequence, which is a verbatim retransmission of a
/// sniffed datagram — is rejected.
const CONTROL_SEQUENCE_WINDOW: u32 = 1024;

/// One per-connection control-channel decoder.
///
/// [`ControlKey::decrypt`] is stateless because the daemon rebuilds the key
/// from the active session for every packet, so the replay window lives here:
/// the daemon keeps one decoder for the control channel and replaces it when
/// the launch key changes, which is exactly when the sequence space restarts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlDecoder {
    key: ControlKey,
    last_accepted: Option<u32>,
}

impl ControlDecoder {
    /// Build a decoder for `key` that accepts its first packet.
    #[must_use]
    pub fn new(key: ControlKey) -> Self {
        Self {
            key,
            last_accepted: None,
        }
    }

    /// The key this decoder accepts packets for.
    #[must_use]
    pub fn key(&self) -> &ControlKey {
        &self.key
    }

    /// Decrypt one packet, rejecting a replayed sequence.
    ///
    /// Returns `Ok(None)` for an envelope this build does not speak.
    ///
    /// # Errors
    ///
    /// As [`ControlKey::decrypt`], plus [`ControlError::Replay`] when the
    /// packet's sequence is not ahead of the last accepted one within
    /// [`CONTROL_SEQUENCE_WINDOW`].
    pub fn decrypt(&mut self, packet: &[u8]) -> Result<Option<ControlMessage>, ControlError> {
        let Some((sequence, message)) = self.key.decrypt_with_sequence(packet)? else {
            return Ok(None);
        };
        if !self.accepts(sequence) {
            return Err(ControlError::Replay);
        }
        Ok(Some(message))
    }

    /// Whether a sequence is ahead of the last accepted one within the
    /// window, advancing the window when it is.
    fn accepts(&mut self, sequence: u32) -> bool {
        let Some(last) = self.last_accepted else {
            self.last_accepted = Some(sequence);
            return true;
        };
        // Wrapping subtraction: a sequence just past u32::MAX is a small
        // forward step, not a huge backwards one.
        let ahead = sequence.wrapping_sub(last);
        if (1..=CONTROL_SEQUENCE_WINDOW).contains(&ahead) {
            self.last_accepted = Some(sequence);
            true
        } else {
            false
        }
    }
}

impl std::fmt::Debug for ControlKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ControlKey(<redacted>)")
    }
}

/// A decrypted control message: the application opcode and its payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlMessage {
    /// Application opcode (see [`opcode`]).
    pub opcode: u16,
    /// Opaque payload.
    pub payload: Vec<u8>,
}

impl ControlMessage {
    /// What this message means to the host.
    #[must_use]
    pub fn kind(&self) -> ControlKind {
        ControlKind::from_opcode(self.opcode)
    }
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if text.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    for pair in text.as_bytes().chunks_exact(2) {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        out.push(((high << 4) | low) as u8);
    }
    Some(out)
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
        let bytes = frame.encode().unwrap();
        assert_eq!(bytes.len(), CONTROL_HEADER_LEN + 3);
        let (parsed, consumed) = ControlFrame::decode(&bytes).unwrap().unwrap();
        assert_eq!(parsed, frame);
        assert_eq!(consumed, bytes.len());
    }

    #[test]
    fn an_oversized_payload_is_refused_on_encode() {
        // A payload longer than the 16-bit length field would otherwise be
        // written with a truncated length, which the receiver reads as a
        // corrupt frame.
        let frame = ControlFrame::new(ControlKind::Ping, vec![0; usize::from(u16::MAX) + 1]);
        assert_eq!(
            frame.encode(),
            Err(ControlError::Oversized(usize::from(u16::MAX) + 1))
        );
    }

    #[test]
    fn a_codec_reassembles_frames_split_across_reads() {
        let mut codec = ControlCodec::new();
        let bytes = ControlFrame::new(ControlKind::RequestIdr, Vec::new())
            .encode()
            .unwrap();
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
        let mut bytes = ControlFrame::new(ControlKind::Ping, vec![9])
            .encode()
            .unwrap();
        bytes.extend(
            ControlFrame::new(ControlKind::Termination, Vec::new())
                .encode()
                .unwrap(),
        );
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

    /// Build the encrypted envelope Moonlight sends for `plaintext`.
    fn envelope(key: &ControlKey, sequence: u32, plaintext: &[u8]) -> Vec<u8> {
        use openssl::symm::{Cipher, encrypt_aead};

        let mut iv = [0u8; 16];
        iv[0] = sequence as u8;
        let mut tag = [0u8; CONTROL_TAG_LEN];
        let ciphertext = encrypt_aead(
            Cipher::aes_128_gcm(),
            &key.key,
            Some(&iv),
            &[],
            plaintext,
            &mut tag,
        )
        .unwrap();
        let mut out = Vec::new();
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(
            &u16::try_from(4 + CONTROL_TAG_LEN + ciphertext.len())
                .unwrap()
                .to_le_bytes(),
        );
        out.extend_from_slice(&sequence.to_le_bytes());
        out.extend_from_slice(&tag);
        out.extend_from_slice(&ciphertext);
        out
    }

    #[test]
    fn an_encrypted_control_message_is_decrypted() {
        let key = ControlKey::from_bytes(&[0x42; CONTROL_KEY_LEN]).unwrap();
        // opcode 0x0200 (ping) and a 3-byte payload, little-endian.
        let plaintext = [0x00, 0x02, 0x03, 0x00, 0xAA, 0xBB, 0xCC];
        let packet = envelope(&key, 7, &plaintext);
        let message = key.decrypt(&packet).unwrap().unwrap();
        assert_eq!(message.opcode, opcode::PING);
        assert_eq!(message.kind(), ControlKind::Ping);
        assert_eq!(message.payload, vec![0xAA, 0xBB, 0xCC]);
    }

    #[test]
    fn a_wrong_key_fails_authentication() {
        let key = ControlKey::from_bytes(&[0x42; CONTROL_KEY_LEN]).unwrap();
        let wrong = ControlKey::from_bytes(&[0x43; CONTROL_KEY_LEN]).unwrap();
        let packet = envelope(&key, 1, &[0x00, 0x02, 0x00, 0x00]);
        assert_eq!(wrong.decrypt(&packet), Err(ControlError::Authentication));
    }

    #[test]
    fn a_jumbo_or_unknown_envelope_is_skipped() {
        let key = ControlKey::from_bytes(&[0x42; CONTROL_KEY_LEN]).unwrap();
        let mut packet = vec![2, 0];
        packet.extend_from_slice(&[0u8; 32]);
        assert_eq!(key.decrypt(&packet), Ok(None));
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

    /// A ping plaintext for the `envelope` helper.
    fn ping_plaintext() -> Vec<u8> {
        vec![0x00, 0x02, 0x00, 0x00]
    }

    #[test]
    fn the_first_control_packet_is_accepted_at_any_sequence() {
        let key = ControlKey::from_bytes(&[0x42; CONTROL_KEY_LEN]).unwrap();
        let mut decoder = ControlDecoder::new(key.clone());
        let message = decoder
            .decrypt(&envelope(&key, 5, &ping_plaintext()))
            .unwrap()
            .unwrap();
        assert_eq!(message.kind(), ControlKind::Ping);
    }

    #[test]
    fn an_exact_replay_is_rejected_even_though_it_authenticates() {
        let key = ControlKey::from_bytes(&[0x42; CONTROL_KEY_LEN]).unwrap();
        let mut decoder = ControlDecoder::new(key.clone());
        let packet = envelope(&key, 7, &ping_plaintext());
        assert!(decoder.decrypt(&packet).unwrap().is_some());
        // The sniffed datagram decrypted verbatim: same bytes, same key, same
        // low-byte IV. Only the sequence window catches it.
        assert_eq!(decoder.decrypt(&packet), Err(ControlError::Replay));
    }

    #[test]
    fn a_newer_sequence_is_accepted_and_a_stale_one_is_not() {
        let key = ControlKey::from_bytes(&[0x42; CONTROL_KEY_LEN]).unwrap();
        let mut decoder = ControlDecoder::new(key.clone());
        let ping = |sequence: u32| envelope(&key, sequence, &ping_plaintext());
        assert!(decoder.decrypt(&ping(100)).unwrap().is_some());
        // Within the forward window: accepted.
        assert!(decoder.decrypt(&ping(100 + 1024)).unwrap().is_some());
        // An older packet, even one that would sit "inside" the window if the
        // distance were read forwards, is a replay.
        assert_eq!(decoder.decrypt(&ping(100)), Err(ControlError::Replay));
        assert_eq!(decoder.decrypt(&ping(99)), Err(ControlError::Replay));
        // A jump past the window is refused too: the channel is reliable, so
        // a hole that big is not a legitimate client.
        assert_eq!(
            decoder.decrypt(&ping(1124 + 1025)),
            Err(ControlError::Replay)
        );
    }

    #[test]
    fn the_sequence_window_tolerates_wrap_around() {
        let key = ControlKey::from_bytes(&[0x42; CONTROL_KEY_LEN]).unwrap();
        let mut decoder = ControlDecoder::new(key.clone());
        let ping = |sequence: u32| envelope(&key, sequence, &ping_plaintext());
        assert!(decoder.decrypt(&ping(u32::MAX - 5)).unwrap().is_some());
        // Wrapping past u32::MAX is a small forward step, not a regression.
        assert!(decoder.decrypt(&ping(6)).unwrap().is_some());
        // And the wrapped window still rejects behind-the-last packets.
        assert_eq!(decoder.decrypt(&ping(5)), Err(ControlError::Replay));
    }
}
