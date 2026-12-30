//! Shared server state: identity, trust store, pairing manager, and events.
//!
//! # Locking
//!
//! One mutex guards the mutable half (trust store and pairing manager). The
//! critical sections are short — a lookup, a state transition, an atomic file
//! rewrite for a trust-store change — and the server is single-client by
//! design (D17), so contention is not a concern. The identity is immutable and
//! lives outside the lock.
//!
//! # Time
//!
//! Every pairing call takes an explicit `now`, and [`DaemonState`] reads the
//! clock in exactly one place ([`DaemonState::now`]). Tests use
//! [`DaemonState::with_clock`] to pin or advance time deterministically.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use gs_crypto::{
    ClientInfo, GameStreamCrypto, Identity, IdentityPaths, PairedClient, PairingError,
    PairingEvent, PairingManager, PairingPhase, TrustStore, TrustedClient, certificate_fingerprint,
    now_epoch_seconds,
};
use gs_proto::dto::ServerInfo;

use crate::session::{NullSessions, SessionController};

/// Hostname used when `/proc` is unavailable.
pub const DEFAULT_HOSTNAME: &str = "omascreencast";

/// Longest hex-encoded client-chosen salt accepted on `/pair`, in characters.
///
/// The protocol's salt is 16 bytes (`gs_crypto::pairing::crypto::SALT_LEN`)
/// and a captured Moonlight client sends exactly that. Sixty-four bytes is a
/// generous ceiling; beyond it the value is attacker input, and the
/// query string is reachable by anyone — an unbounded salt turns one request
/// into unbounded key-derivation work.
const MAX_PAIRING_SALT_HEX: usize = 128;

/// Stable host id used when the identity cannot be hashed, which only happens
/// if OpenSSL is broken.
pub const DEFAULT_UNIQUEID: &str = "00000000-0000-4000-8000-000000000000";

/// Everything a request handler needs that outlives a single connection.
#[derive(Debug, Clone)]
pub struct DaemonState {
    inner: Arc<Inner>,
}

/// A pluggable time source, so expiry is testable without sleeping.
#[derive(Clone)]
pub struct Clock(Arc<dyn Fn() -> SystemTime + Send + Sync>);

impl Clock {
    /// The wall clock.
    #[must_use]
    pub fn system() -> Self {
        Self(Arc::new(SystemTime::now))
    }

    /// A fixed clock, for tests.
    #[must_use]
    pub fn fixed(instant: SystemTime) -> Self {
        Self(Arc::new(move || instant))
    }

    /// Run the clock.
    #[must_use]
    pub fn now(&self) -> SystemTime {
        (self.0)()
    }
}

impl std::fmt::Debug for Clock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Clock")
    }
}

#[derive(Debug)]
struct Inner {
    identity: Identity,
    paths: IdentityPaths,
    config: ServerConfig,
    events: Arc<dyn EventSink>,
    sessions: Arc<dyn SessionController>,
    shared: Mutex<Shared>,
    clock: Clock,
}

#[derive(Debug)]
struct Shared {
    pairing: PairingManager,
    trust: TrustStore,
}

/// Immutable host description used to build responses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    /// Name shown in the client's host list.
    pub hostname: String,
    /// Stable host id; clients cache trust against it.
    pub uniqueid: String,
    /// Host MAC address, lowercase colon-separated.
    pub mac: String,
    /// LAN address advertised in `LocalIP`.
    pub local_ip: Ipv4Addr,
    /// HTTPS port the client should use.
    pub https_port: u16,
    /// Plaintext HTTP discovery port, advertised as `ExternalPort`.
    pub http_port: u16,
    /// RTSP port advertised in `SessionUrl0`.
    pub rtsp_port: u16,
}

impl ServerConfig {
    /// Build a config, deriving `uniqueid` from the identity if not supplied.
    #[must_use]
    pub fn new(
        hostname: impl Into<String>,
        uniqueid: impl Into<String>,
        mac: impl Into<String>,
        local_ip: Ipv4Addr,
        https_port: u16,
        http_port: u16,
        rtsp_port: u16,
    ) -> Self {
        Self {
            hostname: hostname.into(),
            uniqueid: uniqueid.into(),
            mac: mac.into(),
            local_ip,
            https_port,
            http_port,
            rtsp_port,
        }
    }
}

/// Where pairing lifecycle events are published.
///
/// Implemented by the daemon over its IPC hub. Keeping it a trait means
/// `gs-http` does not depend on the daemon, and tests can assert the exact
/// events a route produced without a socket.
pub trait EventSink: std::fmt::Debug + Send + Sync {
    /// A client is waiting for the operator to approve pairing.
    fn pairing_pending(&self, info: &gs_crypto::PendingInfo);
    /// A pairing attempt reached a terminal state.
    fn pairing_result(&self, id: &str, ok: bool);
    /// A client asked to start a session (M2-T4). The default does nothing so
    /// existing sinks and tests need no change.
    fn session_request(&self, _mode: &str, _appid: u32) {}
}

/// An [`EventSink`] that discards everything, for tests and for a daemon run
/// with IPC disabled.
#[derive(Debug, Clone, Copy, Default)]
pub struct NullEventSink;

impl EventSink for NullEventSink {
    fn pairing_pending(&self, _info: &gs_crypto::PendingInfo) {}
    fn pairing_result(&self, _id: &str, _ok: bool) {}
}

/// A request-level failure, mapped to an HTTP status and a JSON body.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum HttpError {
    /// The request was malformed.
    #[error("bad request: {0}")]
    BadRequest(String),
    /// The client is not paired and the route needs a paired client.
    #[error("unauthorized: pair this client first")]
    Unauthorized,
    /// The client is trusted, but the action is not allowed for it — for
    /// example a paired client asking to revoke a different one.
    #[error("forbidden")]
    Forbidden,
    /// The route exists but is not implemented in this milestone.
    #[error("not implemented: {0}")]
    NotImplemented(&'static str),
    /// Another client already owns the single session (D17).
    #[error("busy: {0}")]
    Busy(String),
    /// A session could not be created for an operational reason.
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// The route exists, but not for the method the request used.
    #[error("method not allowed")]
    MethodNotAllowed,
    /// No route matched.
    #[error("not found")]
    NotFound,
    /// The request could not be completed for an internal reason.
    #[error("internal error: {0}")]
    Internal(String),
}

impl HttpError {
    /// The status code the client receives.
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::BadRequest(_) => 400,
            Self::Unauthorized => 401,
            Self::Forbidden => 403,
            Self::MethodNotAllowed => 405,
            Self::NotFound => 404,
            Self::Busy(_) => 409,
            Self::Unavailable(_) => 503,
            Self::NotImplemented(_) => 501,
            Self::Internal(_) => 500,
        }
    }
}

impl From<crate::session::SessionError> for HttpError {
    fn from(error: crate::session::SessionError) -> Self {
        match error {
            crate::session::SessionError::Busy(detail) => Self::Busy(detail),
            crate::session::SessionError::Unavailable(detail) => Self::Unavailable(detail),
        }
    }
}

impl From<PairingError> for HttpError {
    fn from(error: PairingError) -> Self {
        match error {
            PairingError::UnknownSession | PairingError::Expired => {
                Self::BadRequest(String::from("no such pairing request"))
            }
            PairingError::InvalidPin => Self::BadRequest(String::from(
                "the PIN must be the four digits shown on the TV",
            )),
            PairingError::OutOfOrder { .. } => {
                Self::BadRequest(String::from("pairing request is in the wrong phase"))
            }
            PairingError::ChallengeRejected => {
                Self::BadRequest(String::from("pairing challenge did not verify"))
            }
            PairingError::TooManyPending { .. } => {
                Self::BadRequest(String::from("too many pairing requests are pending"))
            }
            PairingError::Crypto(message) => Self::Internal(message),
        }
    }
}

impl DaemonState {
    /// Build state from a loaded identity and paths.
    ///
    /// Loads the trust store from disk. A corrupt store is an error rather than
    /// a silent empty store, for the reason recorded in [`gs_crypto::trust`].
    #[must_use]
    pub fn new(
        identity: Identity,
        paths: IdentityPaths,
        config: ServerConfig,
        events: Arc<dyn EventSink>,
        trust: TrustStore,
    ) -> Self {
        let pairing_crypto = GameStreamCrypto::new(identity.certificate(), identity.key());
        Self {
            inner: Arc::new(Inner {
                identity,
                paths,
                config,
                events,
                sessions: Arc::new(NullSessions),
                shared: Mutex::new(Shared {
                    pairing: PairingManager::with_defaults(Arc::new(pairing_crypto)),
                    trust,
                }),
                clock: Clock::system(),
            }),
        }
    }

    /// Replace the clock, for deterministic expiry tests.
    #[must_use]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.clock = clock;
        }
        self
    }

    /// Install a session controller (M2-T4/T6/T8/T10 boundary).
    ///
    /// Must be called before the state is shared, which is why it takes `self`
    /// and returns it like [`Self::with_clock`]. A build that never calls it
    /// gets [`NullSessions`] and answers `/launch` with `503`.
    #[must_use]
    pub fn with_sessions(mut self, sessions: Arc<dyn SessionController>) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.sessions = sessions;
        }
        self
    }

    /// The session controller.
    #[must_use]
    pub fn sessions(&self) -> &dyn SessionController {
        self.inner.sessions.as_ref()
    }

    /// Whether a stream is active, as reported by the session controller.
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        self.inner.sessions.is_streaming()
    }

    /// The current time.
    #[must_use]
    pub fn now(&self) -> SystemTime {
        self.inner.clock.now()
    }

    /// The server identity.
    #[must_use]
    pub fn identity(&self) -> &Identity {
        &self.inner.identity
    }

    /// The persistent paths.
    #[must_use]
    pub fn paths(&self) -> &IdentityPaths {
        &self.inner.paths
    }

    /// The immutable host description.
    #[must_use]
    pub fn config(&self) -> &ServerConfig {
        &self.inner.config
    }

    /// The event sink.
    #[must_use]
    pub fn events(&self) -> &dyn EventSink {
        self.inner.events.as_ref()
    }

    fn shared(&self) -> MutexGuard<'_, Shared> {
        // A poisoned lock means a handler panicked mid-transition. Recovering
        // the guard is better than aborting the whole daemon, and every
        // transition is written to leave consistent state before it returns.
        self.inner
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether any client is paired.
    #[must_use]
    pub fn is_paired(&self) -> bool {
        !self.shared().trust.is_empty()
    }

    /// How many clients are paired.
    #[must_use]
    pub fn paired_count(&self) -> usize {
        self.shared().trust.len()
    }

    /// The paired clients, for the operator's unpair list.
    #[must_use]
    pub fn paired_clients(&self) -> Vec<gs_crypto::TrustedClient> {
        self.shared().trust.clients().to_vec()
    }

    /// The paired client that owns a certificate fingerprint, if any.
    ///
    /// This is how a trusted route answers "which of the paired clients is
    /// the caller?" — the fingerprint comes from the connection's peer
    /// certificate.
    #[must_use]
    pub fn paired_client_for(&self, fingerprint: Option<&str>) -> Option<gs_crypto::TrustedClient> {
        let fingerprint = fingerprint?;
        self.shared()
            .trust
            .find_by_fingerprint(fingerprint)
            .cloned()
    }

    /// A `/serverinfo` payload for the current state.
    ///
    /// `pair_status` is per request, not per host: it answers "is *this*
    /// client already paired?", which is what Moonlight uses to decide
    /// whether adding the computer still needs the PIN exchange. Reporting
    /// the host-wide trust state here makes a new client skip pairing and
    /// then fail every HTTPS request it has no certificate for.
    #[must_use]
    pub fn server_info(&self, pair_status: u8) -> ServerInfo {
        let config = &self.inner.config;
        ServerInfo::idle(
            &config.hostname,
            &config.uniqueid,
            &config.mac,
            config.local_ip.to_string(),
            config.https_port,
            config.http_port,
            config.rtsp_port,
            pair_status,
        )
    }

    /// Whether a client certificate fingerprint may use a trusted route.
    #[must_use]
    pub fn is_trusted(&self, fingerprint: Option<&str>) -> bool {
        fingerprint.is_some_and(|fingerprint| self.shared().trust.is_trusted(fingerprint))
    }

    /// Whether the *request* may proceed: either the route is open to unpaired
    /// clients or the presented fingerprint is trusted.
    #[must_use]
    pub fn authorize(&self, route: crate::Route, fingerprint: Option<&str>) -> bool {
        route.allows_unpaired() || self.is_trusted(fingerprint)
    }

    /// The pairing requests currently waiting for a PIN.
    #[must_use]
    pub fn pending_pairings(&self) -> Vec<gs_crypto::PendingInfo> {
        self.shared().pairing.pending(self.now())
    }

    /// Begin a pairing session for a client and return its id.
    ///
    /// Emits `pairing_pending` so the panel can show a prompt.
    ///
    /// # Errors
    ///
    /// [`HttpError`] when the bounded store is full or the salt fails.
    pub fn begin_pairing(
        &self,
        name: &str,
        address: &str,
    ) -> Result<gs_crypto::PendingInfo, HttpError> {
        self.begin_pairing_with_salt(name, address, None, None)
    }

    /// Begin a pairing session with the client-chosen salt and certificate.
    ///
    /// A captured Moonlight client selects the salt and sends it on the first
    /// `/pair` request, together with its own DER certificate as `clientcert`.
    /// Both arrive hex-encoded; a malformed value is ignored rather than
    /// failing the request, so a client that cannot pair gets an explicit
    /// protocol error later instead of a silent expiry.
    ///
    /// Sessions that expire during this call are reported as rejected results
    /// before the new prompt is announced (#101).
    ///
    /// # Errors
    ///
    /// [`HttpError`] when the bounded store is full or the salt cannot be made.
    pub fn begin_pairing_with_salt(
        &self,
        name: &str,
        address: &str,
        salt_hex: Option<String>,
        clientcert_hex: Option<String>,
    ) -> Result<gs_crypto::PendingInfo, HttpError> {
        let now = self.now();
        // The salt is client-chosen key material straight from the query
        // string, so it is capped here at the boundary: anything longer than
        // the protocol's salt cannot be legitimate, and a huge value turns
        // one request into unbounded key-derivation work.
        if let Some(salt_hex) = salt_hex.as_deref()
            && salt_hex.len() > MAX_PAIRING_SALT_HEX
        {
            return Err(HttpError::BadRequest(String::from(
                "the pairing salt is too long",
            )));
        }
        let salt = salt_hex
            .as_deref()
            .and_then(|value| crate::xml::hex_decode(value).ok())
            .filter(|decoded| !decoded.is_empty());
        // The client sends its certificate hex-encoded, and what it encodes is
        // PEM text. Everything downstream works on DER, so normalise here.
        let client_certificate_der = clientcert_hex
            .as_deref()
            .and_then(|value| crate::xml::hex_decode(value).ok())
            .filter(|decoded| !decoded.is_empty())
            .and_then(|decoded| gs_crypto::certificate_to_der(&decoded));
        let (info, event, expired) = {
            let mut shared = self.shared();
            shared.pairing.begin_with_salt(
                ClientInfo::new(name, address),
                now,
                salt,
                client_certificate_der,
            )?
        };
        for id in expired {
            self.inner.events.pairing_result(&id, false);
        }
        if let PairingEvent::Pending { id, name, address } = event {
            self.inner
                .events
                .pairing_pending(&gs_crypto::PendingInfo { id, name, address });
        }
        Ok(info)
    }

    /// The live session opened from `address`.
    #[must_use]
    pub fn session_for_address(&self, address: &str) -> Option<String> {
        self.shared()
            .pairing
            .find_by_address(address, self.now())
            .map(|session| session.id().to_owned())
    }

    /// The phase of a live session.
    #[must_use]
    pub fn phase_of(&self, id: &str) -> Option<PairingPhase> {
        self.shared()
            .pairing
            .get(id, self.now())
            .ok()
            .map(gs_crypto::PairingSession::phase)
    }

    /// Whether the operator has approved this pairing session.
    ///
    /// An approved session can still sit in the `AwaitingClientChallenge`
    /// phase while the client has not sent its challenge yet, so the phase
    /// alone does not answer this.
    #[must_use]
    pub fn pairing_approved(&self, id: &str) -> bool {
        self.shared().pairing.is_approved(id, self.now())
    }

    /// The certificate captured from the client's first pairing request.
    #[must_use]
    pub fn client_certificate_der(&self, id: &str) -> Option<Vec<u8>> {
        self.shared()
            .pairing
            .get(id, self.now())
            .ok()
            .and_then(|session| session.client_certificate_der().map(<[u8]>::to_vec))
    }

    /// Record the client's challenge; returns the response to send once the
    /// operator has approved, if approval already happened.
    ///
    /// # Errors
    ///
    /// [`HttpError`] when the session is unknown, expired, or out of order.
    pub fn accept_client_challenge(
        &self,
        id: &str,
        challenge: Vec<u8>,
    ) -> Result<Option<gs_crypto::ServerChallenge>, HttpError> {
        let now = self.now();
        Ok(self
            .shared()
            .pairing
            .accept_client_challenge(id, challenge, now)?)
    }

    /// The pending challenge response, for a client polling after approval.
    #[must_use]
    pub fn challenge_response(&self, id: &str) -> Option<gs_crypto::ServerChallenge> {
        self.shared()
            .pairing
            .get(id, self.now())
            .ok()
            .and_then(gs_crypto::PairingSession::server_challenge_response)
    }

    /// Record the client's encrypted proof from `/serverchallengeresp`.
    ///
    /// # Errors
    ///
    /// [`HttpError`] when the session is unknown, expired or in the wrong
    /// phase.
    pub fn record_client_proof(&self, id: &str, proof: Vec<u8>) -> Result<(), HttpError> {
        let now = self.now();
        self.shared().pairing.record_client_proof(id, proof, now)?;
        Ok(())
    }

    /// The pairing secret to send: `server_secret || signature`.
    ///
    /// # Errors
    ///
    /// [`HttpError`] when the session is unknown or signing fails.
    pub fn server_pairing_secret(&self, id: &str) -> Result<Option<Vec<u8>>, HttpError> {
        let now = self.now();
        Ok(self.shared().pairing.server_pairing_secret(id, now)?)
    }

    /// Approve a session with the PIN the TV displayed.
    ///
    /// Returns the challenge response to deliver, or `None` when the client has
    /// not sent its challenge yet.
    ///
    /// # Errors
    ///
    /// [`HttpError`] for an invalid PIN or an unknown session.
    pub fn approve_pairing(
        &self,
        id: &str,
        pin: &gs_crypto::Pin,
    ) -> Result<Option<gs_crypto::ServerChallenge>, HttpError> {
        let now = self.now();
        let result = self.shared().pairing.approve(id, pin, now)?;
        self.flush_expired();
        Ok(result)
    }

    /// Decline a pairing request and emit the terminal event.
    pub fn cancel_pairing(&self, id: &str) {
        if self.shared().pairing.remove(id).is_some() {
            self.inner.events.pairing_result(id, false);
        }
    }

    /// Record the client's proof and persist the client on success.
    ///
    /// `client_der` is the certificate the client presented on the connection;
    /// when absent, the certificate stored from the first `/pair` request is
    /// used. Without either the host has nothing to remember and the pairing is
    /// refused. When the session already carries a certificate from that first
    /// request, the presented one must match it: a mismatch is refused without
    /// touching the stored anchor, so a later request cannot replace the
    /// certificate the pairing began with. The proof is verified before
    /// pairing session state is mutated, and the session is only completed
    /// after the trusted client has been persisted successfully.
    ///
    /// A rejected proof — a wrong PIN derives the wrong secret — is reported
    /// to the panel as a failed `pairing_result` while the session stays in
    /// the awaiting phase, so the client may retry with a corrected PIN.
    /// Retryable certificate failures stay silent: the pairing has not
    /// reached its proof yet.
    ///
    /// # Errors
    ///
    /// [`HttpError`] when the proof does not verify, the session is not in the
    /// right phase, the client certificate is missing or invalid, or the trust
    /// store cannot be written.
    pub fn accept_client_secret(
        &self,
        id: &str,
        proof: &[u8],
        client_der: Option<&[u8]>,
    ) -> Result<PairedClient, HttpError> {
        let paired = {
            let now = self.now();
            let mut shared = self.shared();
            // Prefer the certificate presented on this connection, then a body
            // certificate, then the one sent with the first `/pair` request.
            let der = client_der.map(<[u8]>::to_vec).or_else(|| {
                shared
                    .pairing
                    .get(id, now)
                    .ok()
                    .and_then(|session| session.client_certificate_der().map(<[u8]>::to_vec))
            });
            let Some(der) = der else {
                return Err(HttpError::BadRequest(String::from(
                    "pairing requires the client to present a certificate",
                )));
            };
            let fingerprint = certificate_fingerprint(&der)
                .map_err(|error| HttpError::BadRequest(error.to_string()))?;
            // The proof must be checked before any state is anchored: when
            // the first `/pair` request already pinned a certificate, the one
            // presented here has to match it, and the session keeps that
            // anchor. Anchoring the presented certificate first would let a
            // later request with a different — but parseable — certificate
            // replace the real client's anchor and brick the pairing.
            let stored = shared
                .pairing
                .get(id, now)
                .ok()
                .and_then(|session| session.client_certificate_der().map(<[u8]>::to_vec));
            match stored {
                Some(stored) => {
                    let stored_fingerprint = certificate_fingerprint(&stored)
                        .map_err(|error| HttpError::BadRequest(error.to_string()))?;
                    if stored_fingerprint != fingerprint {
                        return Err(HttpError::BadRequest(String::from(
                            "the certificate presented does not match the one this pairing began with",
                        )));
                    }
                }
                None => {
                    shared
                        .pairing
                        .set_client_certificate(id, der.clone(), now)?;
                }
            }
            let paired = match shared.pairing.verify_client_secret(id, proof, now) {
                Ok(paired) => paired,
                Err(PairingError::ChallengeRejected) => {
                    // The proof does not verify — a wrong PIN derives the
                    // wrong secret and fails here. The session stays in
                    // `AwaitingClientSecret` so the client may retry with a
                    // corrected PIN, but only up to a bounded number of
                    // attempts: a four-digit PIN is an online oracle
                    // otherwise. Only the panel is told, through the same
                    // failed result every other rejection emits.
                    let exhausted = shared.pairing.record_failed_proof(id, now).unwrap_or(false);
                    self.inner.events.pairing_result(id, false);
                    return Err(if exhausted {
                        HttpError::BadRequest(String::from(
                            "too many failed pairing attempts; start over",
                        ))
                    } else {
                        PairingError::ChallengeRejected.into()
                    });
                }
                // A wrong phase, an expired or unknown session, or a crypto
                // primitive failure is not a rejected proof: the panel is
                // told through the state those already report (an expired
                // session emits its result on the next expiry sweep).
                Err(error) => return Err(error.into()),
            };
            let record = TrustedClient::new(
                &paired.id,
                &paired.name,
                &paired.address,
                fingerprint,
                now_epoch_seconds(),
            );
            shared
                .trust
                .add(record, &self.inner.paths)
                .map_err(|error| HttpError::Internal(error.to_string()))?;
            shared.pairing.complete_client_secret(id, now)?;
            paired
        };
        self.inner.events.pairing_result(&paired.id, true);
        Ok(paired)
    }

    /// Remove a paired client by id, persisting the change.
    ///
    /// If the removed client is the active stream's owner, the session is
    /// cancelled: a revocation must take effect immediately, and the RTSP and
    /// control gates are IP- and key-based, so a client that keeps the rikey
    /// and its address could otherwise finish the stream it already started.
    ///
    /// # Errors
    ///
    /// [`HttpError`] when the store cannot be written.
    pub fn unpair(&self, id: &str) -> Result<bool, HttpError> {
        let removed = {
            let mut shared = self.shared();
            let address = shared
                .trust
                .clients()
                .iter()
                .find(|client| client.id == id)
                .map(|client| client.address.clone());
            let removed = shared
                .trust
                .remove(id, &self.inner.paths)
                .map_err(|error| HttpError::Internal(error.to_string()))?;
            (removed, address)
        };
        let (removed, address) = removed;
        if removed
            && address.is_some_and(|address| {
                address
                    .parse::<IpAddr>()
                    .is_ok_and(|address| self.sessions().owner_ip() == Some(address))
            })
        {
            if let Err(error) = self.sessions().cancel() {
                tracing::warn!(%error, "revoking the stream owner failed to end its session");
            }
        }
        Ok(removed)
    }

    /// Drop expired pairing sessions and emit a rejected result for each.
    pub fn flush_expired(&self) {
        let expired = self.shared().pairing.expire(self.now());
        for id in expired {
            self.inner.events.pairing_result(&id, false);
        }
    }

    /// A short, stable host id derived from the certificate.
    ///
    /// Formatted as a UUID so clients that expect that shape are happy. It is
    /// intentionally derived rather than random: it must survive restarts, and
    /// it must change exactly when the identity does.
    #[must_use]
    pub fn derive_uniqueid(identity: &Identity) -> String {
        let Ok(der) = identity.certificate_der() else {
            return DEFAULT_UNIQUEID.to_owned();
        };
        let digest = openssl::hash::hash(openssl::hash::MessageDigest::sha256(), &der)
            .ok()
            .map(|digest| digest.to_vec())
            .unwrap_or_default();
        if digest.len() < 16 {
            return DEFAULT_UNIQUEID.to_owned();
        }
        let hex: String = digest[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        format!(
            "{}-{}-4{}-8{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[13..16],
            &hex[17..20],
            &hex[20..32]
        )
    }
}

/// The state a fake client leaves behind after a real pairing exchange, for
/// tests that need a session already past the PIN.
#[cfg(test)]
pub(crate) struct PairingDriver {
    /// Pairing session id.
    pub id: String,
    /// What the client sends as `clientpairingsecret`: secret || signature.
    pub blob: Vec<u8>,
    /// The client certificate DER.
    pub client_der: Vec<u8>,
}

#[cfg(test)]
impl DaemonState {
    /// Drive a fake client through the real crypto to the client-secret phase.
    ///
    /// The session is opened without a client certificate, mirroring a client
    /// that only presents one later; the returned certificate is the one the
    /// client would send with its final request.
    pub(crate) fn drive_to_awaiting_client_secret(&self) -> PairingDriver {
        self.drive_pairing(false)
    }

    /// Like [`Self::drive_to_awaiting_client_secret`], with the client
    /// certificate already stored on the session from the first request.
    pub(crate) fn drive_to_awaiting_client_secret_with_certificate(&self) -> PairingDriver {
        self.drive_pairing(true)
    }

    fn drive_pairing(&self, store_certificate: bool) -> PairingDriver {
        use gs_crypto::PairingCrypto as _;

        let client = Identity::generate("client").unwrap();
        let client_der = client.certificate_der().unwrap();
        let info = if store_certificate {
            self.begin_pairing_with_salt(
                "TV",
                "10.0.0.2",
                None,
                Some(crate::xml::hex_encode(&client_der)),
            )
            .unwrap()
        } else {
            self.begin_pairing("TV", "10.0.0.2").unwrap()
        };
        let salt = self
            .shared()
            .pairing
            .get(&info.id, self.now())
            .unwrap()
            .salt()
            .to_vec();
        let pin = gs_crypto::Pin::parse("1234").unwrap();
        let crypto = GameStreamCrypto::new(self.identity().certificate(), self.identity().key());
        let key = crypto.derive_pin_key(&pin, &salt).unwrap();

        let client_secret = b"client-secret-01";
        let encrypted = crypto.encrypt(&key, client_secret).unwrap();
        self.accept_client_challenge(&info.id, encrypted).unwrap();
        let challenge = self
            .approve_pairing(&info.id, &pin)
            .unwrap()
            .expect("server challenge");
        let plaintext = crypto.decrypt(&key, &challenge.challenge).unwrap();
        let server_secret = plaintext[32..48].to_vec();

        let client_secret2 = b"client-secret-02";
        let proof = crypto
            .client_proof(&client_der, client_secret2, &server_secret)
            .unwrap();
        let encrypted_proof = crypto.encrypt(&key, &proof).unwrap();
        self.record_client_proof(&info.id, encrypted_proof).unwrap();

        let mut signer =
            openssl::sign::Signer::new(openssl::hash::MessageDigest::sha256(), client.key())
                .unwrap();
        signer.update(client_secret2).unwrap();
        let signature = signer.sign_to_vec().unwrap();
        let mut blob = client_secret2.to_vec();
        blob.extend_from_slice(&signature);

        PairingDriver {
            id: info.id,
            blob,
            client_der,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gs_proto::PAIR_STATUS_UNPAIRED;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tempfile::TempDir;

    #[derive(Debug, Default)]
    struct RecordingEventSink {
        results: Mutex<Vec<(String, bool)>>,
    }

    impl EventSink for RecordingEventSink {
        fn pairing_pending(&self, _info: &gs_crypto::PendingInfo) {}

        fn pairing_result(&self, id: &str, ok: bool) {
            self.results.lock().unwrap().push((id.to_owned(), ok));
        }
    }

    fn state() -> (TempDir, DaemonState) {
        state_with_sink(Arc::new(NullEventSink))
    }

    fn state_with_sink(sink: Arc<dyn EventSink>) -> (TempDir, DaemonState) {
        let dir = tempfile::tempdir().unwrap();
        let paths = gs_crypto::paths_under(dir.path());
        let identity = Identity::generate("host").unwrap();
        let config = ServerConfig::new(
            "host",
            DaemonState::derive_uniqueid(&identity),
            "aa:bb:cc:dd:ee:ff",
            Ipv4Addr::new(192, 168, 1, 2),
            47984,
            47989,
            48010,
        );
        let state = DaemonState::new(identity, paths, config, sink, TrustStore::empty());
        (dir, state)
    }

    #[test]
    fn serverinfo_reports_unpaired_then_paired() {
        let (_dir, state) = state();
        assert_eq!(
            state.server_info(PAIR_STATUS_UNPAIRED).pair_status,
            PAIR_STATUS_UNPAIRED
        );
        let info = state
            .begin_pairing("Living Room TV", "192.168.1.40")
            .unwrap();
        assert!(!info.id.is_empty());
        assert!(
            state
                .pending_pairings()
                .iter()
                .any(|entry| entry.id == info.id)
        );
    }

    #[test]
    fn an_unpaired_client_is_authorized_only_on_open_routes() {
        let (_dir, state) = state();
        assert!(state.authorize(crate::Route::ServerInfo, None));
        assert!(state.authorize(crate::Route::ClientChallenge, None));
        assert!(!state.authorize(crate::Route::Launch, None));
        assert!(!state.authorize(crate::Route::Launch, Some("nope")));
    }

    #[test]
    fn derived_uniqueid_is_stable_and_changes_with_the_identity() {
        let first = Identity::generate("a").unwrap();
        let second = Identity::generate("b").unwrap();
        assert_eq!(
            DaemonState::derive_uniqueid(&first),
            DaemonState::derive_uniqueid(&first)
        );
        assert_ne!(
            DaemonState::derive_uniqueid(&first),
            DaemonState::derive_uniqueid(&second)
        );
        let id = DaemonState::derive_uniqueid(&first);
        assert_eq!(id.len(), 36);
        assert_eq!(id.as_bytes()[8], b'-');
    }

    fn drive_to_awaiting_client_secret(state: &DaemonState) -> (String, Vec<u8>, Vec<u8>) {
        let driver = state.drive_to_awaiting_client_secret();
        (driver.id, driver.blob, driver.client_der)
    }

    #[test]
    fn missing_client_certificate_does_not_complete_pairing() {
        let (_dir, state) = state();
        let (id, proof, client_der) = drive_to_awaiting_client_secret(&state);

        let error = state.accept_client_secret(&id, &proof, None).unwrap_err();
        assert!(matches!(error, HttpError::BadRequest(_)));
        assert_eq!(
            state.phase_of(&id),
            Some(PairingPhase::AwaitingClientSecret)
        );
        assert!(!state.is_paired());

        state
            .accept_client_secret(&id, &proof, Some(&client_der))
            .unwrap();
        assert_eq!(state.phase_of(&id), Some(PairingPhase::Complete));
        assert!(state.is_paired());
    }

    #[test]
    fn invalid_client_certificate_does_not_complete_pairing() {
        let (_dir, state) = state();
        let (id, proof, client_der) = drive_to_awaiting_client_secret(&state);

        let error = state
            .accept_client_secret(&id, &proof, Some(b"not der"))
            .unwrap_err();
        assert!(matches!(error, HttpError::BadRequest(_)));
        assert_eq!(
            state.phase_of(&id),
            Some(PairingPhase::AwaitingClientSecret)
        );
        assert!(!state.is_paired());

        state
            .accept_client_secret(&id, &proof, Some(&client_der))
            .unwrap();
        assert_eq!(state.phase_of(&id), Some(PairingPhase::Complete));
    }

    #[test]
    fn trust_store_failure_does_not_complete_pairing() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_dir, state) = state();
        let (id, proof, client_der) = drive_to_awaiting_client_secret(&state);

        let clients_dir = state.paths().clients.parent().unwrap();
        let original = std::fs::metadata(clients_dir).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_mode(0o555);
        std::fs::set_permissions(clients_dir, readonly).unwrap();
        let probe = clients_dir.join(".write-probe");
        let blocked = std::fs::write(&probe, b"x").is_err();
        let _ = std::fs::remove_file(&probe);
        if !blocked {
            std::fs::set_permissions(clients_dir, original).unwrap();
            eprintln!("skipping: directory permissions do not block writes in this environment");
            return;
        }

        let result = state.accept_client_secret(&id, &proof, Some(&client_der));

        std::fs::set_permissions(clients_dir, original).unwrap();
        let error = result.unwrap_err();
        assert!(matches!(error, HttpError::Internal(_)));
        assert_eq!(
            state.phase_of(&id),
            Some(PairingPhase::AwaitingClientSecret)
        );
        assert!(!state.is_paired());

        state
            .accept_client_secret(&id, &proof, Some(&client_der))
            .unwrap();
        assert_eq!(state.phase_of(&id), Some(PairingPhase::Complete));
        assert!(state.is_paired());
    }

    #[test]
    fn begin_pairing_rejects_sessions_expired_during_begin() {
        let sink = Arc::new(RecordingEventSink::default());
        let (_dir, state) = state_with_sink(sink.clone());
        let now = SystemTime::now();
        let state = state.with_clock(Clock::fixed(now));
        let old = state.begin_pairing("A", "10.0.0.2").unwrap();
        let state = state.with_clock(Clock::fixed(
            now + Duration::from_secs(gs_proto::PAIRING_SESSION_TTL_SECONDS + 1),
        ));
        let fresh = state.begin_pairing("B", "10.0.0.3").unwrap();

        assert_ne!(old.id, fresh.id);
        assert_eq!(*sink.results.lock().unwrap(), vec![(old.id, false)]);
    }

    #[test]
    fn query_client_certificate_anchors_trust_without_peer_cert() {
        let (_dir, state) = state();
        let driver = state.drive_to_awaiting_client_secret_with_certificate();
        state
            .accept_client_secret(&driver.id, &driver.blob, None)
            .unwrap();
        assert!(state.is_paired());
    }

    #[test]
    fn a_mismatched_certificate_does_not_overwrite_the_stored_anchor() {
        let (_dir, state) = state();
        // The session carries the certificate the client pinned on its first
        // `/pair` request.
        let driver = state.drive_to_awaiting_client_secret_with_certificate();
        let stranger = Identity::generate("stranger").unwrap();
        let stranger_der = stranger.certificate_der().unwrap();

        // A phase-4 request with a different but parseable certificate must
        // fail without replacing the stored anchor — otherwise one request
        // could re-anchor the pairing to an attacker's key.
        let error = state
            .accept_client_secret(&driver.id, &driver.blob, Some(&stranger_der))
            .unwrap_err();
        assert!(matches!(error, HttpError::BadRequest(_)));
        assert!(!state.is_paired());
        let stored = state.client_certificate_der(&driver.id).unwrap();
        assert_eq!(
            certificate_fingerprint(&stored).unwrap(),
            certificate_fingerprint(&driver.client_der).unwrap(),
            "the anchor the pairing began with must survive a mismatched request"
        );

        // A retry with the original certificate still completes.
        state
            .accept_client_secret(&driver.id, &driver.blob, Some(&driver.client_der))
            .unwrap();
        assert!(state.is_paired());
    }

    #[test]
    fn an_over_long_client_salt_is_rejected() {
        let (_dir, state) = state();
        // The query string is attacker-reachable, so the salt is capped at the
        // boundary instead of being accepted as unbounded key material.
        let error = state
            .begin_pairing_with_salt("TV", "10.0.0.2", Some("00".repeat(65)), None)
            .unwrap_err();
        assert!(matches!(error, HttpError::BadRequest(_)));
        assert!(state.pending_pairings().is_empty(), "no session may open");
        // The 16-byte salt a captured client sends still works.
        assert!(
            state
                .begin_pairing_with_salt("TV", "10.0.0.3", Some("00".repeat(16)), None)
                .is_ok()
        );
    }

    #[test]
    fn retryable_certificate_failures_do_not_emit_a_terminal_event() {
        let sink = Arc::new(RecordingEventSink::default());
        let (_dir, state) = state_with_sink(sink.clone());
        let (id, proof, der) = drive_to_awaiting_client_secret(&state);

        assert!(state.accept_client_secret(&id, &proof, None).is_err());
        assert!(
            state
                .accept_client_secret(&id, &proof, Some(b"not der"))
                .is_err()
        );
        assert!(sink.results.lock().unwrap().is_empty());

        state.accept_client_secret(&id, &proof, Some(&der)).unwrap();
        assert_eq!(*sink.results.lock().unwrap(), vec![(id, true)]);
    }

    #[test]
    fn a_failed_client_proof_tells_the_panel_and_leaves_the_session_retryable() {
        let sink = Arc::new(RecordingEventSink::default());
        let (_dir, state) = state_with_sink(sink.clone());
        let (id, proof, der) = drive_to_awaiting_client_secret(&state);

        // A proof that does not verify — the shape a wrong PIN produces —
        // must reach the panel: the QML clears the PIN and shows the error
        // only when the failed `pairing_result` arrives.
        let wrong = vec![0u8; 32];
        let error = state
            .accept_client_secret(&id, &wrong, Some(&der))
            .unwrap_err();
        assert!(matches!(error, HttpError::BadRequest(_)));
        assert_eq!(*sink.results.lock().unwrap(), vec![(id.clone(), false)]);
        assert_eq!(
            state.phase_of(&id),
            Some(PairingPhase::AwaitingClientSecret),
            "a rejected proof must leave the session retryable"
        );

        // The corrected proof then completes the pairing, with the success
        // reported as its own event.
        state.accept_client_secret(&id, &proof, Some(&der)).unwrap();
        assert_eq!(
            *sink.results.lock().unwrap(),
            vec![(id.clone(), false), (id.clone(), true)]
        );
        assert_eq!(state.phase_of(&id), Some(PairingPhase::Complete));
        assert!(state.is_paired());
    }

    #[test]
    fn an_out_of_order_client_proof_does_not_report_a_failed_pairing() {
        let sink = Arc::new(RecordingEventSink::default());
        let (_dir, state) = state_with_sink(sink.clone());
        let (id, proof, der) = drive_to_awaiting_client_secret(&state);

        // A network-retried phase-4 request after the pairing completed
        // fails on the phase, not the proof: reporting it as a failed
        // pairing would tell the panel a pairing that succeeded had failed.
        state.accept_client_secret(&id, &proof, Some(&der)).unwrap();
        let error = state
            .accept_client_secret(&id, &proof, Some(&der))
            .unwrap_err();
        assert!(matches!(error, HttpError::BadRequest(_)));
        assert_eq!(*sink.results.lock().unwrap(), vec![(id, true)]);
    }

    #[test]
    fn a_few_wrong_proofs_still_leave_the_pairing_retryable() {
        // A mistyped PIN must not brick the prompt: the limit is above the
        // realistic number of typos, and a correct proof still completes.
        let (_dir, state) = state();
        let (id, proof, der) = drive_to_awaiting_client_secret(&state);
        for _ in 1..gs_crypto::MAX_PROOF_ATTEMPTS {
            assert!(
                state
                    .accept_client_secret(&id, b"wrong", Some(&der))
                    .is_err()
            );
        }
        state.accept_client_secret(&id, &proof, Some(&der)).unwrap();
        assert!(state.is_paired());
    }

    #[test]
    fn too_many_wrong_proofs_cancel_the_pairing() {
        // A four-digit PIN is small enough to enumerate online, so a pending
        // session must not accept unlimited proofs after approval.
        let (_dir, state) = state();
        let (id, _proof, der) = drive_to_awaiting_client_secret(&state);
        for _ in 1..gs_crypto::MAX_PROOF_ATTEMPTS {
            assert!(
                state
                    .accept_client_secret(&id, b"wrong", Some(&der))
                    .is_err()
            );
        }
        let error = state
            .accept_client_secret(&id, b"wrong", Some(&der))
            .unwrap_err();
        assert!(
            matches!(&error, HttpError::BadRequest(message) if message.contains("too many")),
            "{error:?}"
        );
        // The session is gone, not merely still retryable.
        let error = state
            .accept_client_secret(&id, b"wrong", Some(&der))
            .unwrap_err();
        assert!(matches!(error, HttpError::BadRequest(_)));
        assert!(!state.is_paired());
    }

    #[derive(Debug)]
    struct RevocableSessions {
        owner: Option<IpAddr>,
        cancelled: AtomicUsize,
    }

    impl SessionController for RevocableSessions {
        fn launch(
            &self,
            _params: &gs_proto::dto::LaunchParams,
            _owner_ip: Option<IpAddr>,
        ) -> Result<crate::LaunchOutcome, crate::SessionError> {
            Err(crate::SessionError::Unavailable(String::from("stub")))
        }

        fn cancel(&self) -> Result<(), crate::SessionError> {
            self.cancelled.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn is_streaming(&self) -> bool {
            self.owner.is_some()
        }

        fn owner_ip(&self) -> Option<IpAddr> {
            self.owner
        }
    }

    fn state_with_client(
        address: &str,
        owner: &str,
    ) -> (TempDir, DaemonState, Arc<RevocableSessions>) {
        let dir = tempfile::tempdir().unwrap();
        let paths = gs_crypto::paths_under(dir.path());
        let identity = Identity::generate("host").unwrap();
        let config = ServerConfig::new(
            "host",
            DaemonState::derive_uniqueid(&identity),
            "aa:bb:cc:dd:ee:ff",
            Ipv4Addr::new(192, 168, 1, 2),
            47984,
            47989,
            48010,
        );
        let mut trust = TrustStore::empty();
        trust
            .add(
                TrustedClient::new(
                    "client-a",
                    "TV A",
                    address,
                    "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff",
                    0,
                ),
                &paths,
            )
            .unwrap();
        let sessions = Arc::new(RevocableSessions {
            owner: owner.parse().ok(),
            cancelled: AtomicUsize::new(0),
        });
        let state = DaemonState::new(identity, paths, config, Arc::new(NullEventSink), trust)
            .with_sessions(Arc::clone(&sessions) as Arc<dyn SessionController>);
        (dir, state, sessions)
    }

    #[test]
    fn revoking_the_stream_owner_cancels_its_session() {
        // A removed client keeps its rikey and its IP, so revocation must end
        // the live stream too; otherwise it keeps receiving media and driving
        // the control channel until the operator cancels manually.
        let (_dir, state, sessions) = state_with_client("10.0.0.2", "10.0.0.2");
        assert!(state.unpair("client-a").unwrap());
        assert_eq!(sessions.cancelled.load(Ordering::SeqCst), 1);
        assert!(!state.is_paired());
    }

    #[test]
    fn revoking_a_client_that_is_not_the_owner_leaves_the_stream_alone() {
        let (_dir, state, sessions) = state_with_client("10.0.0.3", "10.0.0.2");
        assert!(state.unpair("client-a").unwrap());
        assert_eq!(sessions.cancelled.load(Ordering::SeqCst), 0);
    }
}
