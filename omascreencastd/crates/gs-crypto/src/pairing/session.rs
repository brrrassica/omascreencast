//! The four-phase pairing state machine and its bounded pending store.
//!
//! # Phases and ordering
//!
//! ```text
//!                 begin()                accept_client_challenge()
//!   (no session) ────────► AwaitingClientChallenge ────► AwaitingApproval
//!                                 │                            │
//!                                 │ approve(pin)               │ approve(pin)
//!                                 ▼                            ▼
//!                            AwaitingClientSecret ◄────────────┘
//!                                 │
//!                                 │ accept_client_secret() and the proof matches
//!                                 ▼
//!                              Complete
//! ```
//!
//! Every transition is checked. A request for a phase the session is not in is
//! refused with [`PairingError::OutOfOrder`] rather than tolerated, because a
//! tolerant handshake accepts a replayed or reordered message that the real
//! client never sends.
//!
//! # Two clocks, one meaning
//!
//! Every state-changing method takes an explicit `now`. Nothing here calls the
//! system clock, so a test can advance time without sleeping and an expiry test
//! is deterministic instead of flaky.
//!
//! # Bounding
//!
//! An unpaired client can open sessions as fast as it can send requests, so the
//! store is bounded ([`DEFAULT_MAX_PENDING`]) and every session has a TTL. The
//! two together are the mitigation recorded against "Pairing abandoned
//! mid-flow" in the plan's risk table.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gs_proto::PAIRING_SESSION_TTL_SECONDS;
use serde::{Deserialize, Serialize};

use super::crypto::{KEY_LEN, PairingCrypto, SECRET_LEN};
use super::{PairingError, PairingEvent, Pin};

/// How many pairing sessions may be pending at once unless configured
/// otherwise.
///
/// The panel shows one prompt at a time, so more than a few pending sessions is
/// already an attack or a stuck client. Eight leaves room for retries without
/// making the store worth exhausting.
pub const DEFAULT_MAX_PENDING: usize = 8;

/// Wrong client proofs a pending pairing accepts before it is cancelled.
///
/// A four-digit PIN has only 10,000 values, so an unbounded retry loop after
/// the operator approved a prompt is an online oracle. Five is well above a
/// mistyped PIN and far below a feasible search.
pub const MAX_PROOF_ATTEMPTS: u32 = 5;

/// Bytes identifying a pairing session in URLs and IPC events.
const PAIRING_ID_LEN: usize = 4;

/// Which phase a pairing session is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PairingPhase {
    /// The session exists and is waiting for `/clientchallenge`.
    AwaitingClientChallenge,
    /// The client's challenge arrived; the session is waiting for the operator
    /// to enter the PIN the TV displays.
    AwaitingApproval,
    /// The server challenge was issued; the session is waiting for
    /// `/clientpairingsecret`.
    AwaitingClientSecret,
    /// The client's proof matched. The session is finished and safe to drop.
    Complete,
}

impl PairingPhase {
    /// The phase name used in logs and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AwaitingClientChallenge => "awaiting_client_challenge",
            Self::AwaitingApproval => "awaiting_approval",
            Self::AwaitingClientSecret => "awaiting_client_secret",
            Self::Complete => "complete",
        }
    }

    /// Whether this phase still counts toward the pending bound.
    #[must_use]
    pub const fn is_pending(self) -> bool {
        !matches!(self, Self::Complete)
    }
}

/// Who is asking to pair, as far as the host knows before any crypto runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientInfo {
    /// Device name the client reported, or a placeholder when it sent none.
    pub name: String,
    /// Source address the request arrived from.
    pub address: String,
}

impl ClientInfo {
    /// Build a client description.
    #[must_use]
    pub fn new(name: impl Into<String>, address: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            address: address.into(),
        }
    }
}

/// A pending session summary, as emitted in a `pairing_pending` event.
///
/// The PIN is deliberately absent: it is supplied by the operator at approval
/// time and must never travel in an event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingInfo {
    /// Pairing session id.
    pub id: String,
    /// Client-reported device name.
    pub name: String,
    /// Source address.
    pub address: String,
}

/// The material the host sends in `/serverchallengeresp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerChallenge {
    /// Opaque server challenge the client must prove against.
    pub challenge: Vec<u8>,
    /// The host's proof of the client's challenge.
    pub proof: Vec<u8>,
}

/// A client that finished pairing.
///
/// This is the value the HTTPS layer stores in the trust store (M1-T8); it is
/// defined here so completion has a shape and the state machine can be tested
/// without the trust store existing yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedClient {
    /// Stable pairing id, reused as the trust-store key.
    pub id: String,
    /// Device name at pairing time.
    pub name: String,
    /// Source address at pairing time.
    pub address: String,
}

/// One in-flight pairing attempt.
///
/// `Debug` is written by hand so neither the PIN-derived key nor the expected
/// proof can reach a log line.
pub struct PairingSession {
    id: String,
    client: ClientInfo,
    phase: PairingPhase,
    salt: Vec<u8>,
    created: SystemTime,
    pin_key: Option<[u8; KEY_LEN]>,
    client_challenge: Option<Vec<u8>>,
    server_challenge: Option<Vec<u8>>,
    /// The host's proof of the client's challenge, retained so it can be
    /// delivered to the client on a later request (approval may happen after
    /// the `/clientchallenge` response was already sent).
    server_proof: Option<Vec<u8>>,
    /// The host's random secret. Kept because the client proves against it and
    /// the final pairing secret signs it.
    server_secret: Option<Vec<u8>>,
    /// The client's encrypted proof from `/serverchallengeresp`. It can only be
    /// checked at the last phase, when the client sends the secret it proved.
    client_proof_encrypted: Option<Vec<u8>>,
    /// Client certificate supplied on the first `/pair` request
    /// (`clientcert=<hex DER>`). Used as a trust anchor when the transport
    /// cannot present a TLS peer certificate (#93).
    client_certificate_der: Option<Vec<u8>>,
    /// Wrong final-proof attempts, capped at [`MAX_PROOF_ATTEMPTS`].
    failed_proofs: u32,
}

impl std::fmt::Debug for PairingSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingSession")
            .field("id", &self.id)
            .field("client", &self.client)
            .field("phase", &self.phase)
            .field("created", &self.created)
            .field("approved", &self.pin_key.is_some())
            .finish_non_exhaustive()
    }
}

impl PairingSession {
    /// The session id.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The certificate the client sent with its first pairing request, if any.
    #[must_use]
    pub fn client_certificate_der(&self) -> Option<&[u8]> {
        self.client_certificate_der.as_deref()
    }

    /// The current phase.
    #[must_use]
    pub fn phase(&self) -> PairingPhase {
        self.phase
    }

    /// The client that opened the session.
    #[must_use]
    pub fn client(&self) -> &ClientInfo {
        &self.client
    }

    /// The salt issued with this session.
    #[must_use]
    pub fn salt(&self) -> &[u8] {
        &self.salt
    }

    /// When the session was created.
    #[must_use]
    pub fn created(&self) -> SystemTime {
        self.created
    }

    /// Whether the session has outlived
    /// [`gs_proto::PAIRING_SESSION_TTL_SECONDS`].
    #[must_use]
    pub fn is_expired(&self, now: SystemTime) -> bool {
        match now.duration_since(self.created) {
            Ok(age) => age > Duration::from_secs(PAIRING_SESSION_TTL_SECONDS),
            // Clock went backwards. Treat the session as expired rather than
            // letting it live forever; a monotonic-clock regression is not a
            // reason to keep a pairing attempt open.
            Err(_) => true,
        }
    }

    /// A summary suitable for a `pairing_pending` event.
    #[must_use]
    pub fn pending_info(&self) -> PendingInfo {
        PendingInfo {
            id: self.id.clone(),
            name: self.client.name.clone(),
            address: self.client.address.clone(),
        }
    }

    /// The challenge response to hand the client once the operator approved.
    ///
    /// `None` until both the client's challenge has arrived and the PIN has
    /// been entered. Approval can therefore happen after the client already
    /// received its `/clientchallenge` reply; the response is delivered on the
    /// client's next polling request.
    #[must_use]
    pub fn server_challenge_response(&self) -> Option<ServerChallenge> {
        match (&self.server_challenge, &self.server_proof) {
            (Some(challenge), Some(proof)) => Some(ServerChallenge {
                challenge: challenge.clone(),
                proof: proof.clone(),
            }),
            _ => None,
        }
    }

    /// Reject a request unless the session is in `expected`.
    ///
    /// The reported `received` is the session's **current** phase, which is
    /// what a confused retry needs: it says where the session actually got to,
    /// not what the caller hoped for.
    fn require(&self, expected: PairingPhase) -> Result<(), PairingError> {
        if self.phase == expected {
            Ok(())
        } else {
            Err(PairingError::OutOfOrder {
                expected,
                received: self.phase,
            })
        }
    }
}

/// Owns every pending session and enforces the bound and the TTL.
///
/// The manager is the only type the HTTP layer talks to; it never touches a
/// [`PairingSession`] directly. Every mutating call takes `now` so expiry is
/// checked at the same instant the transition happens, not on a timer that
/// might not have run yet.
pub struct PairingManager {
    crypto: Arc<dyn PairingCrypto>,
    max_pending: usize,
    sessions: HashMap<String, PairingSession>,
}

impl std::fmt::Debug for PairingManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingManager")
            .field("max_pending", &self.max_pending)
            .field("pending", &self.pending_count())
            .field("crypto", &self.crypto)
            .finish_non_exhaustive()
    }
}

impl PairingManager {
    /// Create a manager with an explicit pending bound.
    #[must_use]
    pub fn new(crypto: Arc<dyn PairingCrypto>, max_pending: usize) -> Self {
        Self {
            crypto,
            max_pending,
            sessions: HashMap::new(),
        }
    }

    /// Create a manager with [`DEFAULT_MAX_PENDING`].
    #[must_use]
    pub fn with_defaults(crypto: Arc<dyn PairingCrypto>) -> Self {
        Self::new(crypto, DEFAULT_MAX_PENDING)
    }

    /// How many sessions are still pending.
    ///
    /// Completed sessions are retained briefly so a repeated
    /// `/clientpairingsecret` sees `Complete` rather than `UnknownSession`;
    /// they do not count against the bound.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.sessions
            .values()
            .filter(|session| session.phase.is_pending())
            .count()
    }

    /// Open a pairing session, returning it and the `pairing_pending` event to
    /// emit.
    ///
    /// # Errors
    ///
    /// - [`PairingError::TooManyPending`] when the bound is already reached;
    /// - [`PairingError::Crypto`] when the salt cannot be generated.
    pub fn begin(
        &mut self,
        client: ClientInfo,
        now: SystemTime,
    ) -> Result<(PendingInfo, PairingEvent), PairingError> {
        let (info, event, _) = self.begin_with_salt(client, now, None, None)?;
        Ok((info, event))
    }

    /// Open a pairing session with a salt supplied by the caller.
    ///
    /// # Why the salt is a parameter
    ///
    /// A captured Moonlight client **chooses the salt itself** and sends it on the
    /// first pairing request (`/pair?…&phrase=getservercert&salt=<hex>`). The
    /// earlier design had the host mint the salt, which is the opposite
    /// direction: it meant the client and host could never agree on the key
    /// material, so the exchange could not succeed against a real client no
    /// matter how correct the KDF was.
    ///
    /// `None` asks the host to generate one, which is kept for tests and for a
    /// client that omits the parameter. `client_certificate_der` is the hex DER
    /// certificate from the same first request, kept as a fallback trust anchor.
    ///
    /// The third return value is the ids of sessions expired by this call; the
    /// caller turns each into a rejected `pairing_result` event (#101).
    ///
    /// # Errors
    ///
    /// - [`PairingError::TooManyPending`] when the bound is already reached;
    /// - [`PairingError::Crypto`] when a host-generated salt fails.
    pub fn begin_with_salt(
        &mut self,
        client: ClientInfo,
        now: SystemTime,
        salt: Option<Vec<u8>>,
        client_certificate_der: Option<Vec<u8>>,
    ) -> Result<(PendingInfo, PairingEvent, Vec<String>), PairingError> {
        let expired = self.expire(now);
        if self.pending_count() >= self.max_pending {
            return Err(PairingError::TooManyPending {
                max: self.max_pending,
            });
        }
        let salt = match salt {
            Some(salt) if !salt.is_empty() => salt,
            _ => self.crypto.new_salt()?,
        };
        let mut id = random_hex(PAIRING_ID_LEN)?;
        // A collision is astronomically unlikely, but the store is keyed by id
        // and silently replacing a session would be worse than a retry.
        let mut attempts = 0;
        while self.sessions.contains_key(&id) {
            attempts += 1;
            if attempts >= 8 {
                return Err(PairingError::Crypto(String::from(
                    "could not allocate a unique pairing id",
                )));
            }
            id = random_hex(PAIRING_ID_LEN)?;
        }
        let session = PairingSession {
            id: id.clone(),
            client,
            phase: PairingPhase::AwaitingClientChallenge,
            salt,
            created: now,
            pin_key: None,
            client_challenge: None,
            server_challenge: None,
            server_proof: None,
            server_secret: None,
            client_proof_encrypted: None,
            client_certificate_der,
            failed_proofs: 0,
        };
        let info = session.pending_info();
        self.sessions.insert(id, session);
        Ok((info.clone(), PairingEvent::pending(&info), expired))
    }

    /// Look up a live session, refusing an expired one.
    ///
    /// # Errors
    ///
    /// [`PairingError::UnknownSession`] when the id is not present, or
    /// [`PairingError::Expired`] when it has outlived its TTL.
    pub fn get(&self, id: &str, now: SystemTime) -> Result<&PairingSession, PairingError> {
        let session = self.sessions.get(id).ok_or(PairingError::UnknownSession)?;
        if session.is_expired(now) {
            return Err(PairingError::Expired);
        }
        Ok(session)
    }

    /// Whether the operator has already approved the session.
    ///
    /// Approval stores the PIN key before the client's challenge arrives, so
    /// an approved session can still sit in
    /// [`PairingPhase::AwaitingClientChallenge`] — the phase alone does not
    /// answer this.
    #[must_use]
    pub fn is_approved(&self, id: &str, now: SystemTime) -> bool {
        self.get(id, now)
            .is_ok_and(|session| session.pin_key.is_some())
    }

    /// Record the client's challenge (`/clientchallenge`).
    ///
    /// Moves `AwaitingClientChallenge` to `AwaitingApproval`, or straight to
    /// `AwaitingClientSecret` when the PIN was already approved — the operator
    /// may enter the PIN before the client finishes its half of the exchange.
    ///
    /// # Errors
    ///
    /// [`PairingError::OutOfOrder`] when the session is not waiting for a
    /// client challenge. [`PairingError::Crypto`] leaves the session in
    /// `AwaitingClientChallenge`, so the client can retry the request (#105).
    pub fn accept_client_challenge(
        &mut self,
        id: &str,
        challenge: Vec<u8>,
        now: SystemTime,
    ) -> Result<Option<ServerChallenge>, PairingError> {
        // Clone the crypto handle before taking the mutable session borrow:
        // both live on `self`, and the state transition needs both.
        let crypto = Arc::clone(&self.crypto);
        let session = self.mutable(id, now)?;
        session.require(PairingPhase::AwaitingClientChallenge)?;
        // Approval already happened? Then issue the server challenge now, and
        // hand the caller the proof it must return in this response. The
        // fallible crypto work runs before any mutation: a failure leaves the
        // session where the client can retry the challenge (#105).
        if let Some(key) = session.pin_key {
            let state = issue_server_challenge(&*crypto, &key, &challenge)?;
            session.client_challenge = Some(challenge);
            session.server_challenge = Some(state.challenge.clone());
            session.server_proof = Some(state.proof.clone());
            session.server_secret = Some(state.server_secret);
            session.phase = PairingPhase::AwaitingClientSecret;
            return Ok(Some(ServerChallenge {
                challenge: state.challenge,
                proof: state.proof,
            }));
        }
        session.client_challenge = Some(challenge);
        session.phase = PairingPhase::AwaitingApproval;
        Ok(None)
    }

    /// Approve a pending session with the operator's PIN.
    ///
    /// When the client's challenge is present, this returns the
    /// [`ServerChallenge`] to send in `/serverchallengeresp` and moves the
    /// session to `AwaitingClientSecret`. When it is not, the session stays in
    /// `AwaitingClientChallenge` and `accept_client_challenge` completes the
    /// transition later.
    ///
    /// Approval is allowed in `AwaitingClientChallenge`, `AwaitingApproval`,
    /// and `AwaitingClientSecret` (a retry after a lost response). It is
    /// refused once the session is `Complete`.
    ///
    /// # Errors
    ///
    /// - [`PairingError::OutOfOrder`] when the session already completed;
    /// - [`PairingError::Crypto`] when key derivation or the proof fails. A
    ///   failure leaves the session unmutated, so the approval can simply be
    ///   retried (#109).
    pub fn approve(
        &mut self,
        id: &str,
        pin: &Pin,
        now: SystemTime,
    ) -> Result<Option<ServerChallenge>, PairingError> {
        let crypto = Arc::clone(&self.crypto);
        let session = self.mutable(id, now)?;
        if session.phase == PairingPhase::Complete {
            return Err(PairingError::OutOfOrder {
                expected: PairingPhase::AwaitingApproval,
                received: PairingPhase::Complete,
            });
        }
        let key = crypto.derive_pin_key(pin, &session.salt)?;

        // Without the client's challenge there is nothing to prove yet; the
        // derived key is all the state this transition carries, so committing
        // it alone is safe.
        let Some(client_challenge) = session.client_challenge.clone() else {
            session.pin_key = Some(key);
            return Ok(None);
        };
        // The fallible challenge issuance runs before any mutation: a failure
        // leaves the session where the operator can simply retry the approval,
        // with no half-committed key or phase (#109).
        let state = issue_server_challenge(&*crypto, &key, &client_challenge)?;
        session.pin_key = Some(key);
        session.server_challenge = Some(state.challenge.clone());
        session.server_proof = Some(state.proof.clone());
        session.server_secret = Some(state.server_secret);
        session.phase = PairingPhase::AwaitingClientSecret;
        Ok(Some(ServerChallenge {
            challenge: state.challenge,
            proof: state.proof,
        }))
    }

    /// Every live pending session, oldest first.
    ///
    /// Used by the operator-facing `pair` command and the panel: the operator
    /// needs the list of requests waiting for a PIN, not just the newest.
    #[must_use]
    pub fn pending(&self, now: SystemTime) -> Vec<PendingInfo> {
        let mut pending: Vec<&PairingSession> = self
            .sessions
            .values()
            .filter(|session| {
                session.phase.is_pending()
                    && session.phase != PairingPhase::AwaitingClientSecret
                    && !session.is_expired(now)
            })
            .collect();
        pending.sort_by_key(|session| session.created);
        pending
            .iter()
            .map(|session| session.pending_info())
            .collect()
    }

    /// The live session opened from a given source address, if any.
    ///
    /// GameStream does not echo the host's pairing id on later phase requests,
    /// so the source address is the only stable correlation the host has. When
    /// more than one session exists for an address the newest wins: an
    /// abandoned attempt from the same client must not shadow a fresh retry.
    #[must_use]
    pub fn find_by_address(&self, address: &str, now: SystemTime) -> Option<&PairingSession> {
        self.sessions
            .values()
            .filter(|session| {
                session.client.address == address
                    && session.phase.is_pending()
                    && !session.is_expired(now)
            })
            .max_by_key(|session| session.created)
    }

    /// Anchor the client certificate on a session.
    ///
    /// The first request normally carries `clientcert`, but a client may only
    /// present its certificate on the connection or with the final request.
    /// Recording it here lets the proof check use it either way.
    ///
    /// # Errors
    ///
    /// [`PairingError::UnknownSession`]/[`PairingError::Expired`] for a dead
    /// session.
    pub fn set_client_certificate(
        &mut self,
        id: &str,
        certificate: Vec<u8>,
        now: SystemTime,
    ) -> Result<(), PairingError> {
        let session = self.mutable(id, now)?;
        session.client_certificate_der = Some(certificate);
        Ok(())
    }

    /// Record the client's encrypted proof (`/serverchallengeresp`).
    ///
    /// The proof is a hash over a secret the client only reveals in the last
    /// phase, so it is stored now and checked in [`Self::verify_client_secret`].
    ///
    /// # Errors
    ///
    /// [`PairingError::OutOfOrder`] when the session is not awaiting the
    /// client's secret.
    pub fn record_client_proof(
        &mut self,
        id: &str,
        proof: Vec<u8>,
        now: SystemTime,
    ) -> Result<(), PairingError> {
        let session = self.mutable(id, now)?;
        session.require(PairingPhase::AwaitingClientSecret)?;
        session.client_proof_encrypted = Some(proof);
        Ok(())
    }

    /// The pairing secret the host sends: `server_secret || signature`.
    ///
    /// The signature is the host's RSA-SHA256 signature over the server secret,
    /// made with the key whose certificate the client fetched. `None` until a
    /// server challenge has been issued.
    ///
    /// # Errors
    ///
    /// [`PairingError::UnknownSession`]/[`PairingError::Expired`] for a dead
    /// session, [`PairingError::Crypto`] when signing fails.
    pub fn server_pairing_secret(
        &self,
        id: &str,
        now: SystemTime,
    ) -> Result<Option<Vec<u8>>, PairingError> {
        let session = self.get(id, now)?;
        let Some(server_secret) = session.server_secret.as_deref() else {
            return Ok(None);
        };
        let signature = self.crypto.sign_server_secret(server_secret)?;
        let mut secret = server_secret.to_vec();
        secret.extend_from_slice(&signature);
        Ok(Some(secret))
    }

    /// Accept the client's proof (`/clientpairingsecret`).
    ///
    /// On a match the session becomes `Complete` and the [`PairedClient`] is
    /// returned for the trust store. On a mismatch the session is left in
    /// `AwaitingClientSecret` so a network-retried request can still succeed,
    /// but the failure is reported.
    ///
    /// # Errors
    ///
    /// - [`PairingError::OutOfOrder`] when the session is not awaiting the
    ///   client's secret;
    /// - [`PairingError::ChallengeRejected`] when the proof does not match.
    pub fn accept_client_secret(
        &mut self,
        id: &str,
        proof: &[u8],
        now: SystemTime,
    ) -> Result<PairedClient, PairingError> {
        let paired = self.verify_client_secret(id, proof, now)?;
        self.complete_client_secret(id, now)?;
        Ok(paired)
    }

    /// Verify the client's proof without mutating pairing session state.
    ///
    /// This is the read-only half of the two-phase client-secret flow. It
    /// checks the session phase, expiry, and proof, returning the paired client
    /// identity on success while leaving the session in
    /// [`PairingPhase::AwaitingClientSecret`]. Call
    /// [`Self::complete_client_secret`] only after any external side effects
    /// required for pairing success (such as persisting the trusted client)
    /// have succeeded.
    ///
    /// # Errors
    ///
    /// - [`PairingError::OutOfOrder`] when the session is not awaiting the
    ///   client's secret;
    /// - [`PairingError::ChallengeRejected`] when the proof does not match.
    pub fn verify_client_secret(
        &self,
        id: &str,
        proof: &[u8],
        now: SystemTime,
    ) -> Result<PairedClient, PairingError> {
        let session = self.get(id, now)?;
        session.require(PairingPhase::AwaitingClientSecret)?;
        let certificate = session
            .client_certificate_der
            .as_deref()
            .ok_or(PairingError::ChallengeRejected)?;
        let key = session
            .pin_key
            .as_ref()
            .ok_or(PairingError::ChallengeRejected)?;
        let server_secret = session
            .server_secret
            .as_deref()
            .ok_or(PairingError::ChallengeRejected)?;
        let encrypted = session
            .client_proof_encrypted
            .as_deref()
            .ok_or(PairingError::ChallengeRejected)?;
        // The client sends `client_secret || RSA-SHA256-sign(secret)`: the
        // signature proves it holds the certificate's key, the secret is what
        // its earlier proof was computed from.
        if proof.len() <= SECRET_LEN {
            return Err(PairingError::ChallengeRejected);
        }
        let (client_secret, signature) = proof.split_at(SECRET_LEN);
        if !self
            .crypto
            .verify_client_secret(certificate, client_secret, signature)
        {
            return Err(PairingError::ChallengeRejected);
        }
        let expected = self
            .crypto
            .client_proof(certificate, client_secret, server_secret)?;
        let received = self.crypto.decrypt(key, encrypted)?;
        if !self.crypto.proofs_match(&expected, &received) {
            return Err(PairingError::ChallengeRejected);
        }
        Ok(PairedClient {
            id: session.id.clone(),
            name: session.client.name.clone(),
            address: session.client.address.clone(),
        })
    }

    /// Mark a verified client-secret exchange as complete.
    ///
    /// This is the mutating half of the two-phase client-secret flow. It should
    /// be called after [`Self::verify_client_secret`] and after any external
    /// side effects required for pairing success have succeeded.
    ///
    /// # Errors
    ///
    /// - [`PairingError::OutOfOrder`] when the session is not awaiting the
    ///   client's secret.
    pub fn complete_client_secret(
        &mut self,
        id: &str,
        now: SystemTime,
    ) -> Result<PairedClient, PairingError> {
        let session = self.mutable(id, now)?;
        session.require(PairingPhase::AwaitingClientSecret)?;
        session.phase = PairingPhase::Complete;
        Ok(PairedClient {
            id: session.id.clone(),
            name: session.client.name.clone(),
            address: session.client.address.clone(),
        })
    }

    /// Count a rejected client proof, cancelling the pairing after too many.
    ///
    /// A four-digit PIN is trivially small: without a cap, a client whose
    /// prompt the operator approved can test every PIN online within the
    /// session TTL, with a clean wrong/right oracle. Returns whether the
    /// session was dropped because the limit was reached.
    ///
    /// # Errors
    ///
    /// [`PairingError::Expired`]/[`PairingError::Unknown`] for a session that
    /// is already gone; callers treat that as "nothing left to cancel".
    pub fn record_failed_proof(&mut self, id: &str, now: SystemTime) -> Result<bool, PairingError> {
        let exhausted = {
            let session = self.mutable(id, now)?;
            session.failed_proofs = session.failed_proofs.saturating_add(1);
            session.failed_proofs >= MAX_PROOF_ATTEMPTS
        };
        if exhausted {
            self.sessions.remove(id);
        }
        Ok(exhausted)
    }

    /// Drop expired sessions and return the ids that were removed.
    ///
    /// The caller turns each id into a rejected `pairing_result` event, so an
    /// abandoned pairing does not leave the panel showing a prompt forever.
    /// Completed sessions are dropped silently instead: their success event
    /// already went out, and a TTL sweep must not turn a trusted client's
    /// pairing into a reported failure (#104).
    pub fn expire(&mut self, now: SystemTime) -> Vec<String> {
        let mut expired = Vec::new();
        self.sessions.retain(|id, session| {
            if !session.is_expired(now) {
                return true;
            }
            if session.phase != PairingPhase::Complete {
                expired.push(id.clone());
            }
            false
        });
        expired
    }

    /// Forget a session outright, whether pending or complete.
    ///
    /// Used when the operator cancels a prompt.
    pub fn remove(&mut self, id: &str) -> Option<PairingSession> {
        self.sessions.remove(id)
    }

    fn mutable(&mut self, id: &str, now: SystemTime) -> Result<&mut PairingSession, PairingError> {
        let session = self
            .sessions
            .get_mut(id)
            .ok_or(PairingError::UnknownSession)?;
        if session.is_expired(now) {
            return Err(PairingError::Expired);
        }
        Ok(session)
    }
}

/// The values derived when a server challenge is issued.
struct IssuedChallenge {
    /// `AES-ECB(key, proof || server_secret)`, sent to the client.
    challenge: Vec<u8>,
    /// `SHA-256(client_secret || server_cert_sig || server_secret)`.
    proof: Vec<u8>,
    /// The host's random secret.
    server_secret: Vec<u8>,
}

fn issue_server_challenge(
    crypto: &dyn PairingCrypto,
    key: &[u8; KEY_LEN],
    client_challenge: &[u8],
) -> Result<IssuedChallenge, PairingError> {
    let client_secret = crypto.decrypt(key, client_challenge)?;
    let server_secret = random_bytes(SECRET_LEN)?;
    let proof = crypto.server_proof(&client_secret, &server_secret)?;
    let mut plaintext = proof.clone();
    plaintext.extend_from_slice(&server_secret);
    let challenge = crypto.encrypt(key, &plaintext)?;
    Ok(IssuedChallenge {
        challenge,
        proof,
        server_secret,
    })
}

/// Random bytes from the platform entropy source, hex-encoded.
fn random_hex(len: usize) -> Result<String, PairingError> {
    Ok(random_bytes(len)?
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Random bytes from the platform entropy source.
fn random_bytes(len: usize) -> Result<Vec<u8>, PairingError> {
    let mut bytes = vec![0u8; len];
    openssl::rand::rand_bytes(&mut bytes)
        .map_err(|error| PairingError::Crypto(error.to_string()))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Identity;
    use crate::pairing::GameStreamCrypto;
    use openssl::hash::MessageDigest;
    use openssl::sign::Signer;
    use std::sync::atomic::AtomicBool;
    use std::time::UNIX_EPOCH;

    const PIN: &str = "1234";
    const SALT: &[u8] = b"0123456789abcdef";
    /// The secret the client encrypts in `/clientchallenge`.
    const CLIENT_SECRET: &[u8] = b"client-secret-01";
    /// The fresh secret the client proves against the server challenge.
    const CLIENT_SECRET2: &[u8] = b"client-secret-02";

    fn crypto() -> GameStreamCrypto {
        let identity = Identity::generate("test-host").unwrap();
        GameStreamCrypto::new(identity.certificate(), identity.key())
    }

    fn manager() -> PairingManager {
        PairingManager::with_defaults(Arc::new(crypto()))
    }

    fn t0() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_000_000)
    }

    fn later(seconds: u64) -> SystemTime {
        t0() + Duration::from_secs(seconds)
    }

    fn pin() -> Pin {
        Pin::parse(PIN).unwrap()
    }

    /// The error from looking a session up, for assertions that do not want to
    /// compare the whole `Result<&PairingSession, _>`.
    fn lookup_error(manager: &PairingManager, id: &str, now: SystemTime) -> PairingError {
        match manager.get(id, now) {
            Ok(_) => panic!("expected an error for {id}"),
            Err(error) => error,
        }
    }

    /// A client identity and the session it opened.
    struct Client {
        identity: Identity,
        id: String,
        salt: Vec<u8>,
    }

    fn open(manager: &mut PairingManager) -> Client {
        let identity = Identity::generate("TV").unwrap();
        let der = identity.certificate_der().unwrap();
        let (info, _, _) = manager
            .begin_with_salt(
                ClientInfo::new("TV", "10.0.0.2"),
                t0(),
                Some(SALT.to_vec()),
                Some(der),
            )
            .unwrap();
        Client {
            identity,
            id: info.id,
            salt: SALT.to_vec(),
        }
    }

    fn key(manager: &PairingManager, client: &Client, pin: &str) -> [u8; KEY_LEN] {
        manager
            .crypto
            .derive_pin_key(&Pin::parse(pin).unwrap(), &client.salt)
            .unwrap()
    }

    /// Send the client challenge, approve with the PIN, return the challenge.
    fn approve(manager: &mut PairingManager, client: &Client, pin: &str) -> ServerChallenge {
        let key = key(manager, client, pin);
        let encrypted = manager.crypto.encrypt(&key, CLIENT_SECRET).unwrap();
        assert!(
            manager
                .accept_client_challenge(&client.id, encrypted, t0())
                .unwrap()
                .is_none()
        );
        manager
            .approve(&client.id, &Pin::parse(pin).unwrap(), later(1))
            .unwrap()
            .expect("challenge should be issued once the client challenge exists")
    }

    /// Record the client's proof and send its final secret and signature.
    fn finish(
        manager: &mut PairingManager,
        client: &Client,
        pin: &str,
        challenge: &ServerChallenge,
    ) -> Result<PairedClient, PairingError> {
        let key = key(manager, client, pin);
        let plaintext = manager.crypto.decrypt(&key, &challenge.challenge).unwrap();
        let server_secret = &plaintext[32..48];
        let certificate = client.identity.certificate_der().unwrap();
        let proof = manager
            .crypto
            .client_proof(&certificate, CLIENT_SECRET2, server_secret)
            .unwrap();
        let encrypted = manager.crypto.encrypt(&key, &proof).unwrap();
        manager.record_client_proof(&client.id, encrypted, later(2))?;
        let mut signer = Signer::new(MessageDigest::sha256(), client.identity.key()).unwrap();
        signer.update(CLIENT_SECRET2).unwrap();
        let signature = signer.sign_to_vec().unwrap();
        let mut blob = CLIENT_SECRET2.to_vec();
        blob.extend_from_slice(&signature);
        manager.accept_client_secret(&client.id, &blob, later(3))
    }

    /// Drive a session to `Complete` and return the paired client.
    fn complete_pairing(manager: &mut PairingManager, pin: &str) -> PairedClient {
        let client = open(manager);
        let challenge = approve(manager, &client, pin);
        finish(manager, &client, pin, &challenge).unwrap()
    }

    #[test]
    fn begin_opens_a_session_and_emits_a_pending_event() {
        let mut manager = manager();
        let (info, event) = manager
            .begin(ClientInfo::new("Living Room TV", "192.168.1.40"), t0())
            .unwrap();
        assert_eq!(info.name, "Living Room TV");
        assert_eq!(info.address, "192.168.1.40");
        assert_eq!(info.id.len(), PAIRING_ID_LEN * 2);
        assert_eq!(event, PairingEvent::pending(&info));
        assert_eq!(
            manager.get(&info.id, t0()).unwrap().phase(),
            PairingPhase::AwaitingClientChallenge
        );
        assert_eq!(manager.pending_count(), 1);
    }

    #[test]
    fn the_happy_path_reaches_complete() {
        let mut manager = manager();
        let client = open(&mut manager);
        let challenge = approve(&mut manager, &client, PIN);
        let paired = finish(&mut manager, &client, PIN, &challenge).unwrap();
        assert_eq!(paired.id, client.id);
        assert_eq!(paired.name, "TV");
        assert_eq!(
            manager.get(&client.id, t0()).unwrap().phase(),
            PairingPhase::Complete
        );
        // A completed session no longer counts against the pending bound.
        assert_eq!(manager.pending_count(), 0);
    }

    #[test]
    fn a_client_challenge_is_refused_out_of_order() {
        let mut manager = manager();
        let client = open(&mut manager);
        let key = key(&manager, &client, PIN);
        let encrypted = manager.crypto.encrypt(&key, CLIENT_SECRET).unwrap();
        manager
            .accept_client_challenge(&client.id, encrypted.clone(), t0())
            .unwrap();
        // The second challenge arrives in AwaitingApproval, not
        // AwaitingClientChallenge.
        assert!(matches!(
            manager.accept_client_challenge(&client.id, encrypted, t0()),
            Err(PairingError::OutOfOrder { .. })
        ));
    }

    #[test]
    fn a_client_secret_before_approval_is_refused_out_of_order() {
        let mut manager = manager();
        let client = open(&mut manager);
        let key = key(&manager, &client, PIN);
        let encrypted = manager.crypto.encrypt(&key, CLIENT_SECRET).unwrap();
        manager
            .accept_client_challenge(&client.id, encrypted, t0())
            .unwrap();
        assert!(matches!(
            manager.accept_client_secret(&client.id, b"proof", t0()),
            Err(PairingError::OutOfOrder { .. })
        ));
    }

    #[test]
    fn approval_before_the_challenge_defers_the_server_challenge() {
        let mut manager = manager();
        let client = open(&mut manager);
        // Approve first: there is nothing to prove against yet.
        assert_eq!(manager.approve(&client.id, &pin(), t0()).unwrap(), None);
        assert_eq!(
            manager.get(&client.id, t0()).unwrap().phase(),
            PairingPhase::AwaitingClientChallenge
        );
        // The client challenge then drives the transition in one step.
        let key = key(&manager, &client, PIN);
        let encrypted = manager.crypto.encrypt(&key, CLIENT_SECRET).unwrap();
        manager
            .accept_client_challenge(&client.id, encrypted, t0())
            .unwrap();
        assert_eq!(
            manager.get(&client.id, t0()).unwrap().phase(),
            PairingPhase::AwaitingClientSecret
        );
    }

    #[test]
    fn a_wrong_client_proof_is_rejected_and_the_session_stays_open() {
        let mut manager = manager();
        let client = open(&mut manager);
        let challenge = approve(&mut manager, &client, PIN);
        let key = key(&manager, &client, PIN);
        let encrypted = manager.crypto.encrypt(&key, b"not-the-proof-16").unwrap();
        manager
            .record_client_proof(&client.id, encrypted, later(2))
            .unwrap();
        let mut blob = CLIENT_SECRET2.to_vec();
        blob.extend_from_slice(&[0u8; 256]);
        assert_eq!(
            manager.accept_client_secret(&client.id, &blob, later(3)),
            Err(PairingError::ChallengeRejected)
        );
        // A retry is still possible.
        assert_eq!(
            manager.get(&client.id, later(3)).unwrap().phase(),
            PairingPhase::AwaitingClientSecret
        );
        let _ = challenge;
    }

    #[test]
    fn a_pin_derived_from_the_wrong_pin_cannot_complete() {
        let mut manager = manager();
        let client = open(&mut manager);
        // The client encrypted with the PIN it shows; the operator typed another.
        let challenge = approve(&mut manager, &client, "9999");
        assert_eq!(
            finish(&mut manager, &client, PIN, &challenge),
            Err(PairingError::ChallengeRejected)
        );
    }

    #[test]
    fn approving_a_completed_session_is_refused() {
        let mut manager = manager();
        let paired = complete_pairing(&mut manager, PIN);
        assert!(matches!(
            manager.approve(&paired.id, &pin(), later(3)),
            Err(PairingError::OutOfOrder { .. })
        ));
    }

    #[test]
    fn unknown_ids_are_reported_as_unknown() {
        let mut manager = manager();
        assert_eq!(
            manager.accept_client_challenge("nope", b"c".to_vec(), t0()),
            Err(PairingError::UnknownSession)
        );
        assert_eq!(
            lookup_error(&manager, "nope", t0()),
            PairingError::UnknownSession
        );
        assert_eq!(
            manager.accept_client_secret("nope", b"p", t0()),
            Err(PairingError::UnknownSession)
        );
    }

    #[test]
    fn a_session_expires_after_the_ttl_and_is_swept() {
        let mut manager = manager();
        let (info, _) = manager
            .begin(ClientInfo::new("TV", "10.0.0.2"), t0())
            .unwrap();
        let just_before = later(PAIRING_SESSION_TTL_SECONDS);
        assert!(manager.get(&info.id, just_before).is_ok());
        let after = later(PAIRING_SESSION_TTL_SECONDS + 1);
        assert_eq!(
            lookup_error(&manager, &info.id, after),
            PairingError::Expired
        );
        assert_eq!(manager.expire(after), vec![info.id.clone()]);
        assert_eq!(
            lookup_error(&manager, &info.id, after),
            PairingError::UnknownSession
        );
    }

    #[test]
    fn a_clock_that_goes_backwards_expires_rather_than_revives() {
        let mut manager = manager();
        let (info, _) = manager
            .begin(ClientInfo::new("TV", "10.0.0.2"), t0())
            .unwrap();
        let before_creation = t0() - Duration::from_secs(5);
        assert_eq!(
            lookup_error(&manager, &info.id, before_creation),
            PairingError::Expired
        );
    }

    #[test]
    fn expiry_reports_every_dropped_id() {
        let mut manager = manager();
        let (a, _) = manager
            .begin(ClientInfo::new("A", "10.0.0.2"), t0())
            .unwrap();
        let (b, _) = manager
            .begin(ClientInfo::new("B", "10.0.0.3"), t0())
            .unwrap();
        let mut removed = manager.expire(later(PAIRING_SESSION_TTL_SECONDS + 1));
        removed.sort();
        let mut expected = vec![a.id, b.id];
        expected.sort();
        assert_eq!(removed, expected);
        assert_eq!(manager.pending_count(), 0);
    }

    #[test]
    fn begin_with_salt_reports_sessions_expired_during_begin() {
        let mut manager = manager();
        let (old, _, _) = manager
            .begin_with_salt(ClientInfo::new("A", "10.0.0.2"), t0(), None, None)
            .unwrap();
        let (fresh, _, expired) = manager
            .begin_with_salt(
                ClientInfo::new("B", "10.0.0.3"),
                later(PAIRING_SESSION_TTL_SECONDS + 1),
                None,
                None,
            )
            .unwrap();
        assert_eq!(expired, vec![old.id.clone()]);
        assert_eq!(
            lookup_error(&manager, &old.id, t0()),
            PairingError::UnknownSession
        );
        assert!(
            manager
                .get(&fresh.id, later(PAIRING_SESSION_TTL_SECONDS + 1))
                .is_ok()
        );
    }

    #[test]
    fn begin_with_salt_keeps_the_client_certificate() {
        let mut manager = manager();
        let der = b"client-der".to_vec();
        let (info, _, _) = manager
            .begin_with_salt(
                ClientInfo::new("TV", "10.0.0.2"),
                t0(),
                None,
                Some(der.clone()),
            )
            .unwrap();
        assert_eq!(
            manager
                .get(&info.id, t0())
                .unwrap()
                .client_certificate_der(),
            Some(der.as_slice())
        );
    }

    #[test]
    fn the_pending_store_is_bounded() {
        let mut manager = PairingManager::new(Arc::new(crypto()), 2);
        manager
            .begin(ClientInfo::new("A", "10.0.0.2"), t0())
            .unwrap();
        manager
            .begin(ClientInfo::new("B", "10.0.0.3"), t0())
            .unwrap();
        assert_eq!(
            manager.begin(ClientInfo::new("C", "10.0.0.4"), t0()),
            Err(PairingError::TooManyPending { max: 2 })
        );
        // Expiring the earlier sessions frees room again.
        manager.expire(later(PAIRING_SESSION_TTL_SECONDS + 1));
        assert!(
            manager
                .begin(ClientInfo::new("D", "10.0.0.5"), t0())
                .is_ok()
        );
    }

    #[test]
    fn remove_forgets_a_pending_session() {
        let mut manager = manager();
        let (info, _) = manager
            .begin(ClientInfo::new("TV", "10.0.0.2"), t0())
            .unwrap();
        assert!(manager.remove(&info.id).is_some());
        assert_eq!(
            lookup_error(&manager, &info.id, t0()),
            PairingError::UnknownSession
        );
        assert!(manager.remove(&info.id).is_none());
    }

    #[test]
    fn two_sessions_get_distinct_ids_and_salts() {
        let mut manager = manager();
        let (a, _) = manager
            .begin(ClientInfo::new("A", "10.0.0.2"), t0())
            .unwrap();
        let (b, _) = manager
            .begin(ClientInfo::new("B", "10.0.0.3"), t0())
            .unwrap();
        assert_ne!(a.id, b.id);
        assert_ne!(
            manager.get(&a.id, t0()).unwrap().salt(),
            manager.get(&b.id, t0()).unwrap().salt()
        );
    }

    #[test]
    fn session_debug_never_prints_key_material() {
        let mut manager = manager();
        let client = open(&mut manager);
        approve(&mut manager, &client, PIN);
        let debug = format!("{:?}", manager.get(&client.id, t0()).unwrap());
        assert!(debug.contains("approved: true"));
        assert!(!debug.contains("client-secret"));
        assert!(!format!("{manager:?}").contains(PIN));
    }

    #[test]
    fn phases_report_their_pending_state() {
        assert!(PairingPhase::AwaitingClientChallenge.is_pending());
        assert!(PairingPhase::AwaitingApproval.is_pending());
        assert!(PairingPhase::AwaitingClientSecret.is_pending());
        assert!(!PairingPhase::Complete.is_pending());
        assert_eq!(PairingPhase::AwaitingApproval.as_str(), "awaiting_approval");
    }

    /// Drive to a recorded client proof and return the final client blob.
    fn prepare_client_secret(
        manager: &mut PairingManager,
        client: &Client,
    ) -> ([u8; KEY_LEN], Vec<u8>) {
        let challenge = approve(manager, client, PIN);
        let key = key(manager, client, PIN);
        let plaintext = manager.crypto.decrypt(&key, &challenge.challenge).unwrap();
        let server_secret = &plaintext[32..48];
        let certificate = client.identity.certificate_der().unwrap();
        let proof = manager
            .crypto
            .client_proof(&certificate, CLIENT_SECRET2, server_secret)
            .unwrap();
        let encrypted = manager.crypto.encrypt(&key, &proof).unwrap();
        manager
            .record_client_proof(&client.id, encrypted, later(2))
            .unwrap();
        let mut signer = Signer::new(MessageDigest::sha256(), client.identity.key()).unwrap();
        signer.update(CLIENT_SECRET2).unwrap();
        let signature = signer.sign_to_vec().unwrap();
        let mut blob = CLIENT_SECRET2.to_vec();
        blob.extend_from_slice(&signature);
        (key, blob)
    }

    #[test]
    fn verify_client_secret_does_not_mutate_session_state() {
        let mut manager = manager();
        let client = open(&mut manager);
        let (_, blob) = prepare_client_secret(&mut manager, &client);
        let paired = manager
            .verify_client_secret(&client.id, &blob, later(3))
            .unwrap();
        assert_eq!(paired.id, client.id);
        assert_eq!(
            manager.get(&client.id, later(3)).unwrap().phase(),
            PairingPhase::AwaitingClientSecret
        );
    }

    #[test]
    fn complete_client_secret_marks_session_complete() {
        let mut manager = manager();
        let client = open(&mut manager);
        let (_, blob) = prepare_client_secret(&mut manager, &client);
        manager
            .verify_client_secret(&client.id, &blob, later(3))
            .unwrap();
        let paired = manager
            .complete_client_secret(&client.id, later(3))
            .unwrap();
        assert_eq!(paired.id, client.id);
        assert_eq!(
            manager.get(&client.id, later(3)).unwrap().phase(),
            PairingPhase::Complete
        );
    }

    #[test]
    fn verify_then_external_failure_allows_retry() {
        let mut manager = manager();
        let client = open(&mut manager);
        let (_, blob) = prepare_client_secret(&mut manager, &client);
        // Simulate external validation/persistence failure after verification:
        // the caller does not complete the session.
        manager
            .verify_client_secret(&client.id, &blob, later(3))
            .unwrap();
        assert_eq!(
            manager.get(&client.id, later(3)).unwrap().phase(),
            PairingPhase::AwaitingClientSecret
        );
        // The client can retry with the same proof once the external issue is
        // resolved.
        let paired = manager
            .accept_client_secret(&client.id, &blob, later(4))
            .unwrap();
        assert_eq!(paired.id, client.id);
        assert_eq!(
            manager.get(&client.id, later(4)).unwrap().phase(),
            PairingPhase::Complete
        );
    }

    #[test]
    fn complete_client_secret_requires_awaiting_client_secret() {
        let mut manager = manager();
        let (info, _) = manager
            .begin(ClientInfo::new("TV", "10.0.0.2"), t0())
            .unwrap();
        assert!(matches!(
            manager.complete_client_secret(&info.id, t0()),
            Err(PairingError::OutOfOrder { .. })
        ));
    }

    /// A crypto handle whose `server_proof` always fails, to inject the
    /// transient crypto/RNG failure from #105.
    #[derive(Debug)]
    struct FailingCrypto(GameStreamCrypto);

    impl PairingCrypto for FailingCrypto {
        fn new_salt(&self) -> Result<Vec<u8>, PairingError> {
            self.0.new_salt()
        }

        fn derive_pin_key(&self, pin: &Pin, salt: &[u8]) -> Result<[u8; KEY_LEN], PairingError> {
            self.0.derive_pin_key(pin, salt)
        }

        fn decrypt(&self, key: &[u8; KEY_LEN], data: &[u8]) -> Result<Vec<u8>, PairingError> {
            self.0.decrypt(key, data)
        }

        fn encrypt(&self, key: &[u8; KEY_LEN], data: &[u8]) -> Result<Vec<u8>, PairingError> {
            self.0.encrypt(key, data)
        }

        fn server_proof(
            &self,
            _client_secret: &[u8],
            _server_secret: &[u8],
        ) -> Result<Vec<u8>, PairingError> {
            Err(PairingError::Crypto(String::from("injected failure")))
        }

        fn client_proof(
            &self,
            certificate: &[u8],
            client_secret: &[u8],
            server_secret: &[u8],
        ) -> Result<Vec<u8>, PairingError> {
            self.0
                .client_proof(certificate, client_secret, server_secret)
        }

        fn sign_server_secret(&self, server_secret: &[u8]) -> Result<Vec<u8>, PairingError> {
            self.0.sign_server_secret(server_secret)
        }

        fn verify_client_secret(
            &self,
            certificate: &[u8],
            client_secret: &[u8],
            signature: &[u8],
        ) -> bool {
            self.0
                .verify_client_secret(certificate, client_secret, signature)
        }
    }

    #[test]
    fn a_crypto_failure_leaves_the_session_retryable() {
        // Approve before the challenge so `accept_client_challenge` runs the
        // fallible server-challenge work that must not commit the session.
        let mut manager = PairingManager::new(Arc::new(FailingCrypto(crypto())), 4);
        let (info, _) = manager
            .begin(ClientInfo::new("TV", "10.0.0.2"), t0())
            .unwrap();
        manager.approve(&info.id, &pin(), t0()).unwrap();
        let key = manager
            .crypto
            .derive_pin_key(&pin(), manager.get(&info.id, t0()).unwrap().salt())
            .unwrap();
        let encrypted = manager
            .crypto
            .encrypt(&key, CLIENT_SECRET)
            .unwrap_or_else(|_| CLIENT_SECRET.to_vec());
        assert_eq!(
            manager.accept_client_challenge(&info.id, encrypted, t0()),
            Err(PairingError::Crypto(String::from("injected failure")))
        );
        // The session never left AwaitingClientChallenge, so the client can
        // simply retry instead of dead-ending.
        assert_eq!(
            manager.get(&info.id, t0()).unwrap().phase(),
            PairingPhase::AwaitingClientChallenge
        );
    }

    /// A crypto handle whose `server_proof` fails exactly once, to inject the
    /// transient crypto failure from #109 and then let a retry succeed.
    #[derive(Debug)]
    struct FlakyCrypto {
        inner: GameStreamCrypto,
        failed: AtomicBool,
    }

    impl PairingCrypto for FlakyCrypto {
        fn new_salt(&self) -> Result<Vec<u8>, PairingError> {
            self.inner.new_salt()
        }

        fn derive_pin_key(&self, pin: &Pin, salt: &[u8]) -> Result<[u8; KEY_LEN], PairingError> {
            self.inner.derive_pin_key(pin, salt)
        }

        fn decrypt(&self, key: &[u8; KEY_LEN], data: &[u8]) -> Result<Vec<u8>, PairingError> {
            self.inner.decrypt(key, data)
        }

        fn encrypt(&self, key: &[u8; KEY_LEN], data: &[u8]) -> Result<Vec<u8>, PairingError> {
            self.inner.encrypt(key, data)
        }

        fn server_proof(
            &self,
            client_secret: &[u8],
            server_secret: &[u8],
        ) -> Result<Vec<u8>, PairingError> {
            if self.failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return self.inner.server_proof(client_secret, server_secret);
            }
            Err(PairingError::Crypto(String::from("injected failure")))
        }

        fn client_proof(
            &self,
            certificate: &[u8],
            client_secret: &[u8],
            server_secret: &[u8],
        ) -> Result<Vec<u8>, PairingError> {
            self.inner
                .client_proof(certificate, client_secret, server_secret)
        }

        fn sign_server_secret(&self, server_secret: &[u8]) -> Result<Vec<u8>, PairingError> {
            self.inner.sign_server_secret(server_secret)
        }

        fn verify_client_secret(
            &self,
            certificate: &[u8],
            client_secret: &[u8],
            signature: &[u8],
        ) -> bool {
            self.inner
                .verify_client_secret(certificate, client_secret, signature)
        }
    }

    #[test]
    fn a_failed_approval_commits_nothing_and_is_retryable() {
        // The client's challenge is already present, so `approve` runs the
        // fallible challenge issuance; `server_proof` fails on the first call.
        let mut manager = PairingManager::new(
            Arc::new(FlakyCrypto {
                inner: crypto(),
                failed: AtomicBool::new(false),
            }),
            4,
        );
        let client = open(&mut manager);
        let key = key(&manager, &client, PIN);
        let encrypted = manager.crypto.encrypt(&key, CLIENT_SECRET).unwrap();
        manager
            .accept_client_challenge(&client.id, encrypted, t0())
            .unwrap();
        assert_eq!(
            manager.approve(&client.id, &pin(), t0()),
            Err(PairingError::Crypto(String::from("injected failure")))
        );
        // Nothing was committed: the phase is unchanged, so the operator can
        // simply approve again instead of wedging the exchange until TTL
        // expiry.
        assert_eq!(
            manager.get(&client.id, t0()).unwrap().phase(),
            PairingPhase::AwaitingApproval
        );
        let challenge = manager
            .approve(&client.id, &pin(), later(1))
            .expect("retry approval should succeed once the crypto recovers")
            .expect("the client challenge is present");
        let paired = finish(&mut manager, &client, PIN, &challenge).unwrap();
        assert_eq!(paired.id, client.id);
        assert_eq!(
            manager.get(&client.id, later(3)).unwrap().phase(),
            PairingPhase::Complete
        );
    }

    #[test]
    fn an_expired_completed_session_is_not_reported_as_a_failure() {
        let mut manager = manager();
        let paired = complete_pairing(&mut manager, PIN);
        // The TTL passes after success: the session is swept, but a success
        // event already went out, so no rejected result may follow it.
        assert_eq!(
            manager.expire(later(PAIRING_SESSION_TTL_SECONDS + 1)),
            Vec::<String>::new()
        );
        assert_eq!(
            lookup_error(&manager, &paired.id, later(PAIRING_SESSION_TTL_SECONDS + 1)),
            PairingError::UnknownSession
        );
    }
}
