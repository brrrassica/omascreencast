//! Encoder backends behind one trait.
//!
//! The trait and the `ffmpeg` child land here (M3-T4), tuning in M3-T5, and
//! in-process FFmpeg is post-0.2.0 (D4). The child is a boundary type: the
//! session manager owns its lifetime and turns a dead child into a session
//! error rather than a silent stall.

#![deny(missing_docs)]

pub mod annexb;
pub mod color;
pub mod ffmpeg;
pub mod ogg;

pub use annexb::AnnexBSplitter;
pub use color::{ColorError, bgra_to_nv12};
pub use ffmpeg::{FfmpegChild, default_vaapi_device};
pub use ogg::OggOpusDemuxer;

use std::path::PathBuf;
use std::process::ExitStatus;

/// Video codec the encoder produces.
///
/// Both are 4:2:0 8-bit SDR-class codecs; HEVC is preferred by the client
/// when it can decode it, H.264 is the fallback every client accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Codec {
    /// H.264/AVC, High profile.
    #[default]
    H264,
    /// HEVC/H.265, Main profile.
    Hevc,
}

impl Codec {
    /// The `ffmpeg` encoder name.
    #[must_use]
    pub fn encoder(self) -> &'static str {
        match self {
            Self::H264 => "h264_vaapi",
            Self::Hevc => "hevc_vaapi",
        }
    }

    /// The `ffmpeg` raw output muxer (Annex-B byte stream).
    #[must_use]
    pub fn muxer(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
        }
    }

    /// The `ffmpeg` profile name.
    #[must_use]
    pub fn profile(self) -> &'static str {
        match self {
            Self::H264 => "high",
            Self::Hevc => "main",
        }
    }

    /// Map the client's `x-nv-vqos[0].bitStreamFormat` value.
    ///
    /// 0 is H.264 and 1 is HEVC. Anything else (AV1, MPEG-2, H.263) is not a
    /// codec this host advertised, so H.264, the universal fallback, is used.
    #[must_use]
    pub fn from_bit_stream_format(value: u32) -> Self {
        match value {
            1 => Self::Hevc,
            _ => Self::H264,
        }
    }
}

/// The encoder backend selected for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// Spawn an `ffmpeg` child and read Annex-B from its stdout. Shippable in
    /// 0.2.0 (D4).
    FfmpegChild,
    /// In-process FFmpeg. Post-0.2.0; declared so the switch is a value, not a
    /// rewrite.
    InProcessFfmpeg,
    /// A backend that emits no data, used to prove the protocol without a GPU
    /// (M2-T7 pairs this with the test-pattern capture).
    Null,
}

/// The only codec/chroma/dynamic-range combination 0.2.0 accepts (D14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeProfile {
    /// Backend to use.
    pub backend: Backend,
    /// Target bitrate in kbit/s.
    pub bitrate_kbps: u32,
    /// Group-of-pictures length in frames.
    pub gop_frames: u16,
}

impl EncodeProfile {
    /// The D14 default profile: the `ffmpeg` child at the 40 Mbps ceiling with
    /// a short GOP for low latency. Per-session encoding uses the mode's tier
    /// from [`gs_proto::StreamMode::bitrate_kbps`]; this value is the fallback
    /// for callers that have no mode.
    #[must_use]
    pub const fn default_gamestream() -> Self {
        Self {
            backend: Backend::FfmpegChild,
            bitrate_kbps: gs_proto::MAX_BITRATE_KBPS,
            gop_frames: 60,
        }
    }
}

/// Quality/latency preset for the encoder.
///
/// All three keep the low-latency structure (no B-frames, short GOP); they
/// differ in rate control and buffer depth. `LowLatency` is the GameStream
/// default because the client's jitter buffer, not the host's, should absorb
/// the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QualityPreset {
    /// CBR with a one-frame-rate GOP and a tight buffer.
    #[default]
    LowLatency,
    /// CBR with a two-frame-rate GOP and a deeper buffer.
    Balanced,
    /// VBR with a four-frame-rate GOP for a still or slowly moving desktop.
    Quality,
}

impl QualityPreset {
    /// The VAAPI rate-control mode.
    #[must_use]
    pub fn rc_mode(self) -> &'static str {
        match self {
            Self::LowLatency | Self::Balanced => "CBR",
            Self::Quality => "VBR",
        }
    }

    /// GOP length in frame-rates: 1x, 2x, or 4x.
    #[must_use]
    pub fn gop_multiplier(self) -> u16 {
        match self {
            Self::LowLatency => 1,
            Self::Balanced => 2,
            Self::Quality => 4,
        }
    }

    /// Encoder buffer size as a multiple of the target bitrate.
    #[must_use]
    pub fn buffer_multiplier(self) -> u32 {
        match self {
            Self::LowLatency => 1,
            Self::Balanced => 2,
            Self::Quality => 4,
        }
    }

    /// Lowest quantiser the rate controller may use (the quality ceiling).
    ///
    /// CBR targets an average bitrate, so on an almost-static screen it drives
    /// the quantiser to its minimum and spends the whole VBV budget on one
    /// keyframe. At QP 4 a 1080p IDR reaches ~1 MB, which overflows the input
    /// buffer of many hardware decoders (Moonlight's Android renderer throws
    /// when a decode unit is larger than its MediaCodec input buffer) and adds
    /// a burst of decode latency. A floor keeps keyframes in the hundreds of
    /// kilobytes without touching quality in scenes that need the bits: there
    /// the rate controller is already above the floor.
    #[must_use]
    pub fn min_qp(self) -> u32 {
        match self {
            Self::LowLatency => 24,
            Self::Balanced => 20,
            Self::Quality => 16,
        }
    }

    /// A stable name for logs and the panel.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LowLatency => "low-latency",
            Self::Balanced => "balanced",
            Self::Quality => "quality",
        }
    }
}

/// Pixel layout of the frames handed to the encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// 32-bit BGRA, what a `wl_shm` ARGB8888 buffer is on little-endian.
    Bgra,
    /// 32-bit BGRX, for an opaque buffer whose alpha byte is padding.
    Bgr0,
    /// 8-bit NV12 (BT.709 limited range), as produced by [`bgra_to_nv12`].
    Nv12,
}

impl PixelFormat {
    /// The `ffmpeg` pixel-format name.
    #[must_use]
    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Bgra => "bgra",
            Self::Bgr0 => "bgr0",
            Self::Nv12 => "nv12",
        }
    }

    /// Bytes in one frame of this layout.
    #[must_use]
    pub fn frame_bytes(self, width: u32, height: u32) -> usize {
        let pixels = width as usize * height as usize;
        match self {
            Self::Bgra | Self::Bgr0 => pixels * 4,
            Self::Nv12 => pixels * 3 / 2,
        }
    }
}

/// Everything an encoder needs to know about one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderConfig {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Frames per second.
    pub fps: u32,
    /// Target bitrate in kbit/s.
    pub bitrate_kbps: u32,
    /// Keyframe interval in frames.
    pub gop_frames: u16,
    /// VAAPI render node.
    pub vaapi_device: PathBuf,
    /// Input pixel layout.
    pub pixel_format: PixelFormat,
    /// Codec the encoder produces.
    pub codec: Codec,
    /// Rate-control and buffer preset.
    pub preset: QualityPreset,
}

impl EncoderConfig {
    /// Bytes in one raw input frame.
    #[must_use]
    pub fn frame_bytes(&self) -> usize {
        self.pixel_format.frame_bytes(self.width, self.height)
    }
}

/// Errors an encoder backend can report.
#[derive(Debug)]
pub enum EncodeError {
    /// Spawning, reading, or writing the child failed.
    Io(std::io::Error),
    /// No encoder has been started.
    NotStarted,
    /// The encoder is already running.
    AlreadyStarted,
    /// A feature is not available on this backend.
    Unsupported(&'static str),
    /// The caller handed in a frame of the wrong size.
    FrameSize {
        /// Bytes the configured mode requires.
        expected: usize,
        /// Bytes actually supplied.
        actual: usize,
    },
    /// The encoder process exited unsuccessfully.
    ChildFailed(ExitStatus),
    /// A frame could not be converted to the encoder's pixel layout.
    Color(crate::ColorError),
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "encoder I/O: {error}"),
            Self::NotStarted => f.write_str("encoder has not been started"),
            Self::AlreadyStarted => f.write_str("encoder is already running"),
            Self::Unsupported(what) => write!(f, "unsupported on this encoder: {what}"),
            Self::FrameSize { expected, actual } => {
                write!(f, "frame is {actual} bytes, expected {expected}")
            }
            Self::ChildFailed(status) => write!(f, "encoder exited with {status}"),
            Self::Color(error) => write!(f, "frame conversion failed: {error}"),
        }
    }
}

impl std::error::Error for EncodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Color(error) => Some(error),
            _ => None,
        }
    }
}

/// A video encoder.
///
/// Implementations must not buffer without bound: the capture side drops
/// frames rather than growing a queue, and the encoder follows the same rule.
pub trait Encoder: Send {
    /// Spawn or configure the backend.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError`] when the backend cannot start or is already
    /// running.
    fn start(&mut self, config: &EncoderConfig) -> Result<(), EncodeError>;

    /// Submit one raw frame.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::FrameSize`] for a malformed frame and
    /// [`EncodeError::Io`] when the backend has gone away.
    fn write_frame(&mut self, frame: &[u8]) -> Result<(), EncodeError>;

    /// Read the next encoded NAL unit, or `None` at end of stream.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::Io`] when the backend has gone away.
    fn next_access_unit(&mut self) -> Result<Option<Vec<u8>>, EncodeError>;

    /// Ask the encoder for a keyframe.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::Unsupported`] when the backend cannot honour it.
    fn request_keyframe(&mut self) -> Result<(), EncodeError>;

    /// Flush and reap the backend.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::ChildFailed`] when the child exited non-zero.
    fn stop(&mut self) -> Result<(), EncodeError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_profile_is_the_d14_ceiling() {
        let profile = EncodeProfile::default_gamestream();
        assert_eq!(profile.backend, Backend::FfmpegChild);
        assert_eq!(profile.bitrate_kbps, gs_proto::MAX_BITRATE_KBPS);
    }

    #[test]
    fn presets_trade_buffer_depth_for_quality() {
        assert_eq!(QualityPreset::default(), QualityPreset::LowLatency);
        assert_eq!(QualityPreset::LowLatency.rc_mode(), "CBR");
        assert_eq!(QualityPreset::Quality.rc_mode(), "VBR");
        assert_eq!(QualityPreset::LowLatency.gop_multiplier(), 1);
        assert_eq!(QualityPreset::Balanced.gop_multiplier(), 2);
        assert_eq!(QualityPreset::Quality.gop_multiplier(), 4);
        assert!(
            QualityPreset::Quality.buffer_multiplier()
                > QualityPreset::LowLatency.buffer_multiplier()
        );
    }

    #[test]
    fn pixel_formats_have_ffmpeg_names() {
        assert_eq!(PixelFormat::Bgra.ffmpeg_name(), "bgra");
        assert_eq!(PixelFormat::Bgr0.ffmpeg_name(), "bgr0");
        assert_eq!(PixelFormat::Nv12.ffmpeg_name(), "nv12");
        assert_eq!(PixelFormat::Bgra.frame_bytes(1920, 1080), 1920 * 1080 * 4);
        assert_eq!(
            PixelFormat::Nv12.frame_bytes(1920, 1080),
            1920 * 1080 * 3 / 2
        );
    }
}
