//! Wire constants: ports, protocol versions, and capability bitmasks.
//!
//! Each value records **why** it exists and where it came from. Values come
//! from public Moonlight documentation or from traces this project captured;
//! none are transcribed from a GPL implementation (see `THIRD_PARTY_NOTICES.md`).
//!
//! The digit-heavy values here are the ones a client branches on, so a typo is
//! a silent protocol failure. The tests below pin the arithmetic that matters
//! and the parse/clamp behaviour rather than re-asserting the literals.

/// The default HTTPS control port Moonlight probes on a discovered host.
pub const DEFAULT_HTTPS_PORT: u16 = 47984;

/// The plaintext HTTP port used only for unauthenticated discovery.
///
/// Verified against the Sunshine oracle: port `47989` answers `GET /serverinfo`
/// without a client certificate and returns `<root status_code="404"/>` for
/// every other path. Moonlight reads discovery from here, then switches to
/// [`DEFAULT_HTTPS_PORT`] for pairing and sessions.
pub const DEFAULT_HTTP_PORT: u16 = 47989;

/// The default RTSP port, advertised in `/serverinfo` and `/launch` as
/// `SessionUrl0` and used for both plaintext and encrypted RTSP.
pub const DEFAULT_RTSP_PORT: u16 = 48010;

/// The default host-bound UDP port for the GameStream control channel.
pub const DEFAULT_CONTROL_PORT: u16 = 47999;

/// The default video RTP port base; the client requests its own ports in
/// `SETUP`, but this is the value the host answers when a client does not.
pub const DEFAULT_VIDEO_PORT: u16 = 47998;

/// The default audio RTP port base, paired with [`DEFAULT_VIDEO_PORT`].
pub const DEFAULT_AUDIO_PORT: u16 = 48000;

/// Protocol version the host reports in `/serverinfo` as `appversion`.
///
/// The trailing `-1` is not a mistake: clients parse the value as
/// `major.minor.patch.build-suffix` and the suffix is the pre-release marker.
pub const PROTOCOL_VERSION: &str = "7.1.431.-1";

/// Server-feature version, reported as `GfeVersion`.
pub const SERVER_FEATURE_VERSION: &str = "7.1.431.0";

/// Advertised mDNS service type.
pub const MDNS_SERVICE_TYPE: &str = "_nvstream._tcp.local.";

/// TXT-record `version` value Moonlight filters on.
pub const MDNS_VERSION: &str = "7.1.431.0";

/// `PairStatus` value meaning the host has no paired clients yet.
///
/// A capture fact, not a guess: a fresh Sunshine oracle with an empty trust
/// store reported `PairStatus: 0` and a host with paired clients reported
/// `PairStatus: 1` (see `tests/fixtures/m0/README.md`).
pub const PAIR_STATUS_UNPAIRED: u8 = 0;

/// `PairStatus` value meaning at least one client is paired.
pub const PAIR_STATUS_PAIRED: u8 = 1;

/// `state` string for an idle host in `/serverinfo` and `/applist`.
pub const STATE_FREE: &str = "SUNSHINE_SERVER_FREE";

/// `state` string for a host that is currently streaming.
pub const STATE_BUSY: &str = "SUNSHINE_SERVER_BUSY";

/// `AppState` string used by `/applist` when the host is idle.
pub const APP_STATE_FREE: &str = "SUNSHINE_SERVER_FREE";

/// The synthetic app id omascreencast advertises for "Desktop" (M2-T5).
pub const DESKTOP_APP_ID: u16 = 1;

/// Capability bitfield reported as `ServerCodecModeSupport`.
///
/// H.264 and HEVC Main 8-bit are claimed (D14). The client picks between them
/// from the SDP and its own decoder support, then announces the choice, so
/// H.264 stays advertised as the universal fallback. An unsupported request is
/// remapped rather than refused.
pub const SERVER_CODEC_MODE_SUPPORT: u32 = CODEC_MODE_H264 | CODEC_MODE_HEVC;

/// `ServerCodecModeSupport` bit for H.264.
pub const CODEC_MODE_H264: u32 = 0x0000_0001;

/// `ServerCodecModeSupport` bit for H.265/HEVC Main 8-bit.
pub const CODEC_MODE_HEVC: u32 = 0x0000_0100;

/// `MaxLumaPixelsHEVC` reported by `/serverinfo`.
///
/// Moonlight gates HEVC on this field, not on [`CODEC_MODE_HEVC`] alone: it
/// treats a missing or zero value as "the host cannot encode HEVC" and removes
/// HEVC from the codecs it will offer, even when the SDP advertises it. Sunshine
/// sends this same sentinel when its HEVC encoder is available, so a client that
/// works against Sunshine sees the same capability here.
pub const MAX_LUMA_PIXELS_HEVC: u32 = 1_869_449_984;

/// `ServerCodecModeSupport` bit for AV1. Not advertised in 0.2.0.
pub const CODEC_MODE_AV1: u32 = 0x0000_1000;

/// Server-side resolution cap width (D14).
pub const MAX_WIDTH: u16 = 3840;

/// Server-side resolution cap height (D14).
pub const MAX_HEIGHT: u16 = 2160;

/// Server-side framerate cap up to 1440p.
///
/// The capture-to-encode path was measured at 41.5 fps for 1080p60 on the
/// reference host, so 60 fps is the request ceiling, not a throughput promise.
/// A client asking for 60 gets 60 only if the host can actually keep up; the
/// committed mode is what `/serverinfo` and the session report.
pub const MAX_FPS: u16 = 60;

/// Server-side framerate cap above 1440p.
///
/// 4K is 2.25x the pixels of 1440p and the measured pipeline does not sustain
/// 60 fps even at 1080p, so a 4K60 request would spend half its frames dropped
/// and look worse than an honest 4K30. Clamping keeps the stream smooth.
pub const MAX_FPS_HIGH_RES: u16 = 30;

/// Pixel count above which [`MAX_FPS_HIGH_RES`] applies (2560x1440).
const HIGH_RES_PIXELS: u32 = 2560 * 1440;

/// Pixel count above which the 1080p bitrate tier no longer applies.
const FULL_HD_PIXELS: u32 = 1920 * 1080;

/// Server-side absolute bitrate cap in kbit/s (40 Mbps CBR).
pub const MAX_BITRATE_KBPS: u32 = 40_000;

/// Bitrate tier for modes up to 1080p, in kbit/s.
///
/// 1080p60 does not need the 1440p budget, and staying at 20 Mbps leaves
/// headroom on a heavily used 5 GHz link and the weak TV Wi-Fi chipsets.
pub const BITRATE_1080P_KBPS: u32 = 20_000;

/// Bitrate tier for modes above 1080p, in kbit/s.
///
/// Both 1440p60 and 4K30 use the 40 Mbps ceiling. 1440p60 is a higher bitrate
/// per second and 4K30 is more pixels per frame; the host encodes CBR, so one
/// tier is enough and the client can still ask lower through its settings.
pub const BITRATE_HIGH_RES_KBPS: u32 = MAX_BITRATE_KBPS;

/// How long a pending pairing session waits for operator approval before it is
/// discarded (M1-T7).
pub const PAIRING_SESSION_TTL_SECONDS: u64 = 300;

/// Number of hexadecimal digits in a pairing PIN (M1-T7).
pub const PIN_LENGTH: usize = 4;

/// A requested stream mode, as parsed from `/launch`'s `mode=WxHxFPS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamMode {
    /// Requested width in pixels.
    pub width: u16,
    /// Requested height in pixels.
    pub height: u16,
    /// Requested framerate in frames per second.
    pub fps: u16,
}

impl StreamMode {
    /// Parse the client's `mode=WIDTHxHEIGHTxFPS` value.
    ///
    /// Moonlight always sends the lowercase `x` separator, but uppercase is
    /// accepted because a typo in a captured trace should be diagnosable here
    /// rather than as a mysterious rejection later.
    ///
    /// # Errors
    ///
    /// Returns [`ModeParseError`] when the value does not have exactly three
    /// numeric components, when a component does not fit a `u16`, or when a
    /// component is zero.
    pub fn parse(value: &str) -> Result<Self, ModeParseError> {
        let mut parts = value.split(['x', 'X']);
        let width = parse_dimension(parts.next(), "width")?;
        let height = parse_dimension(parts.next(), "height")?;
        let fps = parse_dimension(parts.next(), "fps")?;
        if parts.next().is_some() {
            return Err(ModeParseError::Shape);
        }
        Ok(Self { width, height, fps })
    }

    /// Clamp the request to the server caps (D14).
    ///
    /// Clamping rather than rejecting is a deliberate product decision: a
    /// rejected launch looks like a broken server, and the client is told the
    /// actual mode it got through `SessionUrl0`/`/launch` parameters.
    #[must_use]
    pub fn clamp(self) -> Self {
        let width = self.width.min(MAX_WIDTH);
        let height = self.height.min(MAX_HEIGHT);
        // Wider than `u16` can hold at 4K, so compare in `u32`.
        let max_fps = if u32::from(width) * u32::from(height) > HIGH_RES_PIXELS {
            MAX_FPS_HIGH_RES
        } else {
            MAX_FPS
        };
        Self {
            width,
            height,
            fps: self.fps.min(max_fps),
        }
    }

    /// Render back into the `WIDTHxHEIGHTxFPS` form the protocol uses.
    #[must_use]
    pub fn to_wire(self) -> String {
        format!("{}x{}x{}", self.width, self.height, self.fps)
    }

    /// The CBR bitrate tier for this mode, in kbit/s.
    ///
    /// The host encoder is CBR, so the tier is a property of the mode rather
    /// than of the client request. The previous fixed 25 Mbps made 4K soft and
    /// wasted headroom at 720p; this keeps 1080p at 20 Mbps and gives 1440p and
    /// 4K the 40 Mbps ceiling from the 0.1.0 decision.
    #[must_use]
    pub fn bitrate_kbps(self) -> u32 {
        if u32::from(self.width) * u32::from(self.height) > FULL_HD_PIXELS {
            BITRATE_HIGH_RES_KBPS
        } else {
            BITRATE_1080P_KBPS
        }
    }
}

fn parse_dimension(part: Option<&str>, which: &'static str) -> Result<u16, ModeParseError> {
    let raw = part.ok_or(ModeParseError::Shape)?;
    if raw.is_empty() {
        return Err(ModeParseError::Shape);
    }
    let value: u16 = raw.parse().map_err(|_| ModeParseError::NotNumeric {
        field: which,
        found: raw.to_owned(),
    })?;
    if value == 0 {
        return Err(ModeParseError::Zero { field: which });
    }
    Ok(value)
}

/// Why a `mode=` string could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModeParseError {
    /// The string did not have exactly three components.
    #[error("mode must be WIDTHxHEIGHTxFPS")]
    Shape,
    /// A component was not a number.
    #[error("mode {field} is not numeric: {found:?}")]
    NotNumeric {
        /// Which component (`width`, `height`, or `fps`).
        field: &'static str,
        /// The offending text.
        found: String,
    },
    /// A component was zero.
    #[error("mode {field} must be greater than zero")]
    Zero {
        /// Which component was zero.
        field: &'static str,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_bits_are_distinct_single_bits() {
        for bit in [CODEC_MODE_H264, CODEC_MODE_HEVC, CODEC_MODE_AV1] {
            assert_eq!(bit.count_ones(), 1, "{bit:#x} must be a single bit");
        }
        assert_eq!(SERVER_CODEC_MODE_SUPPORT & CODEC_MODE_H264, CODEC_MODE_H264);
        assert_eq!(SERVER_CODEC_MODE_SUPPORT & CODEC_MODE_HEVC, CODEC_MODE_HEVC);
        assert_eq!(SERVER_CODEC_MODE_SUPPORT & CODEC_MODE_AV1, 0);
    }

    #[test]
    fn ports_are_in_the_expected_game_stream_range() {
        for port in [
            DEFAULT_HTTPS_PORT,
            DEFAULT_RTSP_PORT,
            DEFAULT_CONTROL_PORT,
            DEFAULT_VIDEO_PORT,
            DEFAULT_AUDIO_PORT,
        ] {
            assert!(
                (1024..=65535).contains(&port),
                "{port} is not an unprivileged port"
            );
        }
        assert_ne!(DEFAULT_VIDEO_PORT, DEFAULT_AUDIO_PORT);
    }

    #[test]
    fn pairing_status_values_are_inverses() {
        assert_ne!(PAIR_STATUS_UNPAIRED, PAIR_STATUS_PAIRED);
    }

    #[test]
    fn mode_parses_the_canonical_form() {
        assert_eq!(
            StreamMode::parse("1920x1080x60").unwrap(),
            StreamMode {
                width: 1920,
                height: 1080,
                fps: 60
            }
        );
        assert_eq!(StreamMode::parse("1280X720x30").unwrap().width, 1280);
    }

    #[test]
    fn mode_is_clamped_to_the_server_caps() {
        let clamped = StreamMode::parse("3840x2160x120").unwrap().clamp();
        assert_eq!(
            clamped,
            StreamMode {
                width: MAX_WIDTH,
                height: MAX_HEIGHT,
                fps: MAX_FPS_HIGH_RES
            }
        );
        // 1080p and 1440p keep the full framerate; only 4K drops to 30.
        let full_hd = StreamMode::parse("1920x1080x60").unwrap();
        assert_eq!(full_hd.clamp(), full_hd);
        let qhd = StreamMode::parse("2560x1440x60").unwrap();
        assert_eq!(qhd.clamp(), qhd);
        assert_eq!(
            StreamMode::parse("3840x2160x60").unwrap().clamp().fps,
            MAX_FPS_HIGH_RES
        );
        // A mode under the caps is untouched.
        let small = StreamMode::parse("1280x720x30").unwrap();
        assert_eq!(small.clamp(), small);
    }

    #[test]
    fn bitrate_tiers_follow_the_mode() {
        assert_eq!(
            StreamMode::parse("1280x720x60").unwrap().bitrate_kbps(),
            BITRATE_1080P_KBPS
        );
        assert_eq!(
            StreamMode::parse("1920x1080x60").unwrap().bitrate_kbps(),
            BITRATE_1080P_KBPS
        );
        assert_eq!(
            StreamMode::parse("2560x1440x60").unwrap().bitrate_kbps(),
            MAX_BITRATE_KBPS
        );
        assert_eq!(
            StreamMode::parse("3840x2160x30").unwrap().bitrate_kbps(),
            MAX_BITRATE_KBPS
        );
    }

    #[test]
    fn mode_round_trips_through_the_wire_form() {
        let mode = StreamMode {
            width: 1600,
            height: 900,
            fps: 50,
        };
        assert_eq!(mode.to_wire(), "1600x900x50");
        assert_eq!(StreamMode::parse(&mode.to_wire()).unwrap(), mode);
    }

    #[test]
    fn mode_rejects_malformed_input_without_panicking() {
        for bad in [
            "",
            "1920",
            "1920x1080",
            "1920x1080x60x1",
            "axbxc",
            "0x1080x60",
            "-1x2x3",
        ] {
            assert!(StreamMode::parse(bad).is_err(), "{bad:?} should not parse");
        }
        assert_eq!(
            StreamMode::parse("1920x1080x60x1"),
            Err(ModeParseError::Shape)
        );
        assert_eq!(
            StreamMode::parse("0x1080x60"),
            Err(ModeParseError::Zero { field: "width" })
        );
    }
}
