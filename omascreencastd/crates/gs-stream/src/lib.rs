//! The control channel, RTP packetisation, and pacing.
//!
//! The RTP framing and the token-bucket pacer are implemented here, along with
//! the ENet control-channel message format (AES-GCM envelope, opcode table).
//! The pipeline rules in `plans/towards-0.2.0.md` §2.4 are non-negotiable:
//! stamp at capture, drop at capture, pace with a token bucket, honour IDR
//! requests out-of-band.

#![deny(missing_docs)]

pub mod control;
pub mod pacer;
pub mod rtp;

pub use control::{
    ControlAction, ControlChannel, ControlCodec, ControlDecoder, ControlError, ControlFrame,
    ControlKey, ControlKind, ControlMessage, opcode,
};
pub use pacer::Pacer;
pub use rtp::{
    AudioPacketizer, EncodedFrame, RtpError, RtpHeader, TimestampOrder, TimestampTracker,
    VideoPacketizer, timestamp_48k, timestamp_90k,
};
