//! The session-control boundary used by `/launch`, `/resume`, and `/cancel`
//! (M2-T4/T6/T8/T10).
//!
//! `gs-http` deliberately does not know how a stream is created: creating a
//! `HEADLESS-*` output is a Hyprland concern, and binding UDP ports is an RTSP
//! concern. So the handlers talk to this trait, and the daemon supplies an
//! implementation. The default [`NullSessions`] refuses every launch, which is
//! what an M1-only build should do: `/launch` answers `503` rather than
//! pretending a session exists.
//!
//! # Why `StreamMode` is clamped here, not in the handler
//!
//! D14 says a requested mode is clamped to the server caps and the client is
//! told what it actually got. The clamp and the default-when-absent policy are
//! the session's business, so the handler forwards the raw [`LaunchParams`] and
//! trusts the returned [`LaunchOutcome::mode`].

use std::net::IpAddr;

use gs_proto::StreamMode;
use gs_proto::dto::LaunchParams;

/// What a successful launch or resume produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchOutcome {
    /// The mode that was actually committed, already clamped (D14).
    pub mode: StreamMode,
    /// The RTSP URL the client should `DESCRIBE` next.
    pub session_url: String,
}

/// Why a session command failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    /// Another client already owns the single session slot (D17).
    #[error("{0}")]
    Busy(String),
    /// The host cannot create a session for an operational reason (for example
    /// the output could not be created).
    #[error("{0}")]
    Unavailable(String),
}

/// Creates and tears down the one active stream.
pub trait SessionController: std::fmt::Debug + Send + Sync {
    /// Start a session for `params`, creating the output before returning.
    ///
    /// `owner_ip` is the IP address of the HTTPS peer that issued the request,
    /// when it could be parsed. The RTSP plane pins stream ownership to this
    /// launcher rather than to whichever host sends the first RTSP request,
    /// so an unpaired host polling the RTSP port cannot adopt a session
    /// another client launched. `None` keeps the historical first-request
    /// pin for callers that carry no peer address (tests, synthetic paths).
    ///
    /// # Errors
    ///
    /// [`SessionError::Busy`] when a session is already active,
    /// [`SessionError::Unavailable`] when the output cannot be created.
    fn launch(
        &self,
        params: &LaunchParams,
        owner_ip: Option<IpAddr>,
    ) -> Result<LaunchOutcome, SessionError>;

    /// Resume a paused session, or start one when none exists.
    ///
    /// `owner_ip` means the same as in [`Self::launch`] and is recorded only
    /// when this call establishes the session; a resume of an already live
    /// session leaves its owner untouched.
    ///
    /// # Errors
    ///
    /// As [`Self::launch`].
    fn resume(
        &self,
        params: &LaunchParams,
        owner_ip: Option<IpAddr>,
    ) -> Result<LaunchOutcome, SessionError> {
        self.launch(params, owner_ip)
    }

    /// Tear down the active session, if any.
    ///
    /// # Errors
    ///
    /// [`SessionError::Unavailable`] when the output cannot be removed.
    fn cancel(&self) -> Result<(), SessionError>;

    /// Whether a session is currently active.
    fn is_streaming(&self) -> bool;

    /// The IP recorded for the active session's launcher, when one is known.
    ///
    /// Revocation uses it to decide whether removing a paired client must
    /// also end that client's live stream. Protocol-only implementations
    /// have no such notion and report `None`.
    fn owner_ip(&self) -> Option<IpAddr> {
        None
    }

    /// Apply the client-drop policy (`"keep"` or `"remove"`).
    ///
    /// The default does nothing, so a protocol-only implementation needs no
    /// change; the daemon's session manager overrides it.
    fn apply_drop_policy(&self, _policy: &str) {}

    /// The current client-drop policy, for status reporting.
    fn drop_policy_name(&self) -> &'static str {
        "keep"
    }

    /// Whether the active session has reached RTSP `PLAY`.
    ///
    /// A launch that never played is not a stream yet, so a retrying client
    /// may replace it instead of being told the host is busy forever.
    fn has_played(&self) -> bool {
        false
    }

    /// Whether the client connection of the active session is gone.
    fn is_disconnected(&self) -> bool {
        false
    }
}

/// A [`SessionController`] that refuses to launch anything.
///
/// Used by builds and tests that do not wire a real session manager. It is
/// explicit rather than silently succeeding so a half-built daemon is never
/// mistaken for a working one.
#[derive(Debug, Clone, Copy, Default)]
pub struct NullSessions;

impl SessionController for NullSessions {
    fn launch(
        &self,
        _params: &LaunchParams,
        _owner_ip: Option<IpAddr>,
    ) -> Result<LaunchOutcome, SessionError> {
        Err(SessionError::Unavailable(String::from(
            "this daemon was built without a session manager",
        )))
    }

    fn cancel(&self) -> Result<(), SessionError> {
        Ok(())
    }

    fn is_streaming(&self) -> bool {
        false
    }
}
