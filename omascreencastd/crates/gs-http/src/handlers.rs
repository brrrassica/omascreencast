//! Route handlers.
//!
//! # Client correlation
//!
//! GameStream's pairing phases do not echo a host-issued id, so the daemon
//! correlates a phase request with its session by **source address**. That is
//! sound because only one client may pair at a time in practice (the panel
//! shows one prompt), and a stale session from the same address is superseded
//! by a newer one in [`gs_crypto::PairingManager::find_by_address`].
//!
//! # Idempotence
//!
//! Every phase handler tolerates a retry. A network retry of
//! `/clientchallenge` after approval returns the challenge response again
//! rather than failing out of order, because the alternative is a client that
//! cannot recover from one lost packet.

use std::net::IpAddr;

use gs_crypto::{PairingPhase, Pin};
use gs_proto::dto::{AppList, LaunchParams, LaunchResponse};
use gs_proto::xml::Element;

use crate::request::Request;
use crate::route::Route;
use crate::session::SessionError;
use crate::state::{DaemonState, HttpError};
use crate::xml;

/// A fully-formed HTTP response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    /// Status code.
    pub status: u16,
    /// `Content-Type` header value.
    pub content_type: &'static str,
    /// Response body.
    pub body: Vec<u8>,
}

impl Response {
    /// A `200` XML response.
    #[must_use]
    pub fn xml(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            content_type: "application/xml",
            body: body.into(),
        }
    }

    /// Render an [`HttpError`] the way a captured GameStream host does.
    ///
    /// Two facts from the oracle capture shape this:
    ///
    /// 1. The HTTP status is **`200`** even for a protocol failure. The client
    ///    reads `status_code` out of the XML body, not the HTTP line.
    /// 2. The body is a `<root status_code="…" status_message="…"/>` envelope.
    ///
    /// The informational message for an internal error is withheld: a captured
    /// host does not leak one either, and it keeps the reason in the log rather
    /// than on the wire.
    #[must_use]
    pub fn error(_route: Route, error: &HttpError) -> Self {
        let status = error.status();
        // A captured host emits a bare `<root status_code="404"/>` with no
        // message for an unknown path, so the message is omitted there to stay
        // byte-faithful. Other failures carry the client-facing reason.
        let envelope = match wire_message(error) {
            Some(message) => gs_proto::wire::envelope_message(status, message),
            None => gs_proto::wire::envelope(status),
        };
        let body = match envelope.to_document() {
            Ok(body) => body,
            Err(_) => format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<root status_code=\"{status}\"/>"
            ),
        };
        Self {
            status: 200,
            content_type: "application/xml",
            body: body.into_bytes(),
        }
    }
}

/// Everything about the connection a handler is allowed to see.
#[derive(Debug, Clone, Copy)]
pub struct Peer<'a> {
    /// Source address text, used for pairing correlation and logging.
    pub address: &'a str,
    /// SHA-256 fingerprint of the client certificate, if it presented one.
    pub fingerprint: Option<&'a str>,
    /// The client certificate in DER form, if it presented one.
    pub certificate_der: Option<&'a [u8]>,
}

/// Dispatch one request.
#[must_use]
pub fn handle(state: &DaemonState, request: &Request, peer: Peer<'_>) -> Response {
    let Some(route) = Route::from_path(&request.path) else {
        return Response::error(route_placeholder(), &HttpError::NotFound);
    };
    tracing::debug!(
        method = %request.method,
        path = %request.path,
        address = %peer.address,
        user_agent = request.header("user-agent").unwrap_or("-"),
        "gamestream request"
    );
    // `read_request` upper-cases any method, so dispatch cannot be on the
    // path alone: a `POST /cancel` or `DELETE /launch` is not a request this
    // route answers, and treating it as the route's method would let a
    // mismatched request drive the handler.
    if request.method != route.method() {
        return Response::error(route, &HttpError::MethodNotAllowed);
    }
    if !state.authorize(route, peer.fingerprint) {
        return Response::error(route, &HttpError::Unauthorized);
    }
    let result = match route {
        Route::ServerInfo => server_info(state, peer),
        Route::AppList => app_list(state),
        Route::ServerCertificate => server_certificate(state),
        Route::Pair => pair(state, request, peer),
        Route::ClientChallenge => client_challenge(state, request, peer),
        Route::ServerChallengeResponse => server_challenge_response(state, peer),
        Route::ClientPairingSecret => client_pairing_secret(state, request, peer),
        Route::Unpair => unpair(state, request, peer),
        Route::Launch => launch(state, request, peer),
        Route::Resume => resume(state, request, peer),
        Route::Cancel => cancel(state),
    };
    let response = match result {
        Ok(response) => response,
        Err(error) => Response::error(route, &error),
    };
    // The bodies of the pairing phases are the contract a real client either
    // accepts or refuses, and a refusal shows up only as an opaque client-side
    // failure. Logging what we actually sent is what makes that loop debuggable
    // and is how the captured vectors in `tests/fixtures/pairing/` were derived.
    tracing::debug!(
        route = route.path(),
        status = response.status,
        body = %String::from_utf8_lossy(&response.body),
        "gamestream response"
    );
    response
}

/// A route for error rendering when the path did not match.
const fn route_placeholder() -> Route {
    Route::ServerInfo
}

fn server_info(state: &DaemonState, peer: Peer<'_>) -> Result<Response, HttpError> {
    // Sunshine's rule, and what Moonlight expects: a client is only "paired"
    // once it has presented a certificate the host trusts. On the plaintext
    // discovery port no certificate is presented at all, so the answer is
    // always 0 there and a new client is offered the PIN exchange.
    let pair_status = if state.is_trusted(peer.fingerprint) {
        gs_proto::PAIR_STATUS_PAIRED
    } else {
        gs_proto::PAIR_STATUS_UNPAIRED
    };
    let info = state.server_info(pair_status);
    Ok(xml_response(gs_proto::wire::server_info(&info)))
}

fn app_list(_state: &DaemonState) -> Result<Response, HttpError> {
    Ok(xml_response(gs_proto::wire::app_list(
        &AppList::desktop_only(),
    )))
}

fn server_certificate(state: &DaemonState) -> Result<Response, HttpError> {
    let pem = std::str::from_utf8(state.identity().certificate_pem())
        .map_err(|error| HttpError::Internal(error.to_string()))?;
    Ok(xml_response(xml::server_certificate(pem)))
}

fn pair(state: &DaemonState, request: &Request, peer: Peer<'_>) -> Result<Response, HttpError> {
    let name = request
        .query_param("devicename")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| String::from("Unknown device"));
    // `/pair` is not one step: a real Moonlight client drives the whole
    // handshake through this path. The captured first request is
    //
    // ```text
    // GET /pair?…&phrase=getservercert&salt=<hex>&clientcert=<hex>
    // ```
    //
    // Later phases are distinguished by the query key carrying their payload
    // (`clientchallenge`, `serverchallengeresp`, `clientpairingsecret`). Some
    // clients echo those names in `phrase=` too, so both spellings are accepted
    // here. The dedicated routes remain a compatibility surface for clients
    // that still call them.
    if let Some(challenge) = request.query_param("clientchallenge") {
        return pair_client_challenge(state, &challenge, peer.address);
    }
    if let Some(proof) = request.query_param("serverchallengeresp") {
        return pair_server_challenge_response(state, &proof, peer.address);
    }
    if let Some(secret) = request.query_param("clientpairingsecret") {
        return pair_client_pairing_secret(state, request, &secret, peer);
    }
    let phrase = request
        .query_param("phrase")
        .unwrap_or_else(|| String::from("getservercert"));
    match phrase.as_str() {
        // The client wants the host certificate to continue the exchange. It
        // arrives together with the client's own certificate and a client-chosen
        // salt, all on the first request.
        "getservercert" => {
            let pem = std::str::from_utf8(state.identity().certificate_pem())
                .map_err(|error| HttpError::Internal(error.to_string()))?;
            // A client that retries pairing starts the handshake over. Replace
            // a session still waiting for approval instead of keeping it, or
            // the new clientchallenge is rejected as out of order.
            if let Some(id) = state.session_for_address(peer.address) {
                if matches!(
                    state.phase_of(&id),
                    Some(PairingPhase::AwaitingApproval | PairingPhase::AwaitingClientChallenge)
                ) {
                    state.cancel_pairing(&id);
                }
            }
            // Remember the pairing attempt (and the salt the client chose) so the
            // custom-approval and proof phases have a session to hang off.
            if state.session_for_address(peer.address).is_none() {
                state.begin_pairing_with_salt(
                    &name,
                    peer.address,
                    request.query_param("salt").as_deref().map(str::to_owned),
                    request
                        .query_param("clientcert")
                        .as_deref()
                        .map(str::to_owned),
                )?;
            }
            // The approval must happen on this request. moonlight-common sends
            // it with an infinite read timeout and expects a GFE-style host
            // that blocks on user PIN entry before responding, while the later
            // `clientchallenge` leg is sent with a five-second read timeout —
            // far shorter than the operator needs to read the PIN the TV
            // displays and approve it in the panel, so waiting there always
            // ends in the client's "timeout" error. Hold until the approval
            // lands; the challenge leg then answers immediately from the
            // approved PIN key.
            if let Some(id) = state.session_for_address(peer.address) {
                if matches!(
                    state.phase_of(&id),
                    Some(PairingPhase::AwaitingClientChallenge)
                ) {
                    tracing::debug!(
                        address = %peer.address,
                        "pairing: holding getservercert until the operator approves"
                    );
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
                    // The phase stays `AwaitingClientChallenge` when the
                    // operator approves before the challenge arrives, so poll
                    // the approval itself rather than the phase. A cancelled
                    // or expired session also ends the wait.
                    while !state.pairing_approved(&id)
                        && state.phase_of(&id).is_some()
                        && std::time::Instant::now() < deadline
                    {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                    // An approved session falls through with the certificate.
                    // A cancel, an expiry, or a deadline reached without
                    // approval answers paired=0, which the client reads as a
                    // pairing failure instead of hanging forever.
                    if !state.pairing_approved(&id) {
                        return Ok(xml_response(xml::status(false)));
                    }
                }
            }
            Ok(xml_response(xml::server_certificate(pem)))
        }
        // A discovery keep-alive: acknowledge it, but do not disturb the
        // pairing session that may already be waiting for the operator.
        "pairchallenge" => Ok(xml_response(xml::status(true))),
        "clientchallenge" => Err(HttpError::BadRequest(String::from(
            "missing clientchallenge",
        ))),
        "serverchallengeresp" => Err(HttpError::BadRequest(String::from(
            "missing serverchallengeresp",
        ))),
        "clientpairingsecret" => Err(HttpError::BadRequest(String::from(
            "missing clientpairingsecret",
        ))),
        // Unknown phrase: answer the acknowledgement the state machine already
        // models, and log it, because an unseen phrase is a protocol finding.
        other => {
            tracing::warn!(phrase = %other, address = %peer.address, "unhandled pairing phrase");
            if state.session_for_address(peer.address).is_none() {
                state.begin_pairing(&name, peer.address)?;
            }
            Ok(xml_response(xml::status(true)))
        }
    }
}

/// Phase 2 driven by a `/pair?clientchallenge=<hex>` request.
fn pair_client_challenge(
    state: &DaemonState,
    hex: &str,
    address: &str,
) -> Result<Response, HttpError> {
    let challenge = xml::hex_decode(hex)
        .map_err(|error| HttpError::BadRequest(format!("invalid client challenge: {error}")))?;
    let id = ensure_session(state, address)?;
    // A retry after approval already has a response; return it again.
    if let Some(response) = state.challenge_response(&id) {
        return Ok(xml_response(xml::challengeresponse(
            &response.challenge,
            &response.proof,
        )));
    }
    if let Some(response) = state.accept_client_challenge(&id, challenge)? {
        tracing::debug!(
            challenge = %xml::hex_encode(&response.challenge),
            proof = %xml::hex_encode(&response.proof),
            "pairing: clientchallenge answered"
        );
        return Ok(xml_response(xml::challengeresponse(
            &response.challenge,
            &response.proof,
        )));
    }
    // The client is showing the PIN and waiting on this response, so hold the
    // connection open until the operator approves (Sunshine does the same).
    // Bounded so an abandoned request cannot pin a connection thread forever;
    // each connection has its own thread.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        std::thread::sleep(std::time::Duration::from_millis(200));
        if let Some(response) = state.challenge_response(&id) {
            return Ok(xml_response(xml::challengeresponse(
                &response.challenge,
                &response.proof,
            )));
        }
        if state.phase_of(&id).is_none() || std::time::Instant::now() >= deadline {
            break;
        }
    }
    Ok(xml_response(xml::status(false)))
}

/// Phase 3 driven by a `/pair?serverchallengeresp=<hex>` request.
fn pair_server_challenge_response(
    state: &DaemonState,
    hex: &str,
    address: &str,
) -> Result<Response, HttpError> {
    let proof = xml::hex_decode(hex).map_err(|error| {
        HttpError::BadRequest(format!("invalid server challenge response: {error}"))
    })?;
    let Some(id) = state.session_for_address(address) else {
        return Err(HttpError::BadRequest(String::from("no pairing request")));
    };
    match state.phase_of(&id) {
        Some(PairingPhase::AwaitingClientSecret) | Some(PairingPhase::Complete) => {}
        // The operator has not approved yet; the client must poll again.
        Some(PairingPhase::AwaitingApproval) | Some(PairingPhase::AwaitingClientChallenge) => {
            return Ok(xml_response(xml::status(false)));
        }
        None => return Err(HttpError::BadRequest(String::from("no pairing request"))),
    }
    state.record_client_proof(&id, proof)?;
    match state.server_pairing_secret(&id)? {
        Some(secret) => Ok(xml_response(xml::pairingsecret(&secret))),
        None => Ok(xml_response(xml::status(false))),
    }
}

/// Phase 4 driven by a `/pair?clientpairingsecret=<hex>` request.
fn pair_client_pairing_secret(
    state: &DaemonState,
    request: &Request,
    hex: &str,
    peer: Peer<'_>,
) -> Result<Response, HttpError> {
    let proof = xml::hex_decode(hex)
        .map_err(|error| HttpError::BadRequest(format!("invalid pairing secret: {error}")))?;
    let Some(id) = state.session_for_address(peer.address) else {
        return Err(HttpError::BadRequest(String::from("no pairing request")));
    };
    // The first `/pair` request normally carried the certificate; a later
    // query value or the TLS peer certificate can refresh it.
    let query_certificate = request
        .query_param("clientcert")
        .and_then(|pem| xml::hex_decode(&pem).ok());
    let certificate = peer.certificate_der.or(query_certificate.as_deref());
    state.accept_client_secret(&id, &proof, certificate)?;
    Ok(xml_response(xml::status(true)))
}

fn client_challenge(
    state: &DaemonState,
    request: &Request,
    peer: Peer<'_>,
) -> Result<Response, HttpError> {
    let document = parse_body(request)?;
    let Some(challenge) = xml::client_challenge(&document) else {
        return Err(HttpError::BadRequest(String::from(
            "missing client challenge",
        )));
    };
    let id = ensure_session(state, peer.address)?;
    // A retry after approval already has a response; return it again.
    if let Some(response) = state.challenge_response(&id) {
        return Ok(xml_response(xml::challenge_response(
            &response.challenge,
            &response.proof,
        )));
    }
    if let Some(response) = state.accept_client_challenge(&id, challenge)? {
        return Ok(xml_response(xml::challenge_response(
            &response.challenge,
            &response.proof,
        )));
    }
    Ok(xml_response(xml::status(true)))
}

fn server_challenge_response(state: &DaemonState, peer: Peer<'_>) -> Result<Response, HttpError> {
    let Some(id) = state.session_for_address(peer.address) else {
        return Err(HttpError::BadRequest(String::from("no pairing request")));
    };
    match state.phase_of(&id) {
        Some(PairingPhase::AwaitingClientSecret) | Some(PairingPhase::Complete) => {}
        Some(PairingPhase::AwaitingApproval) => {
            return Ok(xml_response(xml::status(false)));
        }
        // A retry before the client challenge has been recorded: nothing to
        // answer yet, but not an error the client can act on.
        Some(PairingPhase::AwaitingClientChallenge) => {
            return Ok(xml_response(xml::status(false)));
        }
        None => return Err(HttpError::BadRequest(String::from("no pairing request"))),
    }
    match state.challenge_response(&id) {
        Some(response) => Ok(xml_response(xml::challenge_response(
            &response.challenge,
            &response.proof,
        ))),
        None => Ok(xml_response(xml::status(false))),
    }
}

fn client_pairing_secret(
    state: &DaemonState,
    request: &Request,
    peer: Peer<'_>,
) -> Result<Response, HttpError> {
    let document = parse_body(request)?;
    let Some(proof) = xml::client_pairing_secret(&document) else {
        return Err(HttpError::BadRequest(String::from(
            "missing client pairing secret",
        )));
    };
    let Some(id) = state.session_for_address(peer.address) else {
        return Err(HttpError::BadRequest(String::from("no pairing request")));
    };
    // Prefer the TLS certificate; fall back to one carried in the body, which
    // some clients send instead.
    let body_certificate = xml::client_certificate(&document)
        .map(str::to_owned)
        .and_then(|pem| pem_to_der(&pem));
    let certificate = peer
        .certificate_der
        .map(<[u8]>::to_vec)
        .or(body_certificate);
    state.accept_client_secret(&id, &proof, certificate.as_deref())?;
    Ok(xml_response(xml::status(true)))
}

/// `GET /unpair` — forget a paired client (M1-T8).
///
/// A paired client may only revoke **itself**: the requested `uniqueid` is
/// compared against the caller's own trust record (identified by the peer
/// certificate's fingerprint), and a mismatch is forbidden. Revoking another
/// client is the operator's job, through the panel or the daemon's control
/// path, which stays unrestricted.
fn unpair(state: &DaemonState, request: &Request, peer: Peer<'_>) -> Result<Response, HttpError> {
    let Some(id) = request.query_param("uniqueid") else {
        return Err(HttpError::BadRequest(String::from("missing uniqueid")));
    };
    let caller = state
        .paired_client_for(peer.fingerprint)
        .ok_or(HttpError::Forbidden)?;
    if caller.id != id {
        return Err(HttpError::Forbidden);
    }
    let removed = state.unpair(&id)?;
    Ok(xml_response(xml::status(!removed)))
}

/// `GET /launch` — create the output at the requested mode and return the RTSP
/// URL (M2-T4/T6).
///
/// The session manager clamps the mode to the server caps (D14) and creates the
/// `HEADLESS-*` output *before* this returns. A second concurrent launch is
/// refused with `409` (D17), and an output-creation failure with `503`.
///
/// The caller's IP address is recorded as the session's owner, so the RTSP
/// plane can pin stream ownership to the launcher instead of to whichever host
/// sends the first RTSP request: an unpaired host polling the RTSP port must
/// not be able to adopt a session this client launched.
fn launch(state: &DaemonState, request: &Request, peer: Peer<'_>) -> Result<Response, HttpError> {
    let owner_ip = peer.address.parse::<IpAddr>().ok();
    let params = LaunchParams::from_pairs(request.query_pairs());
    let app_id = params.appid.unwrap_or(u32::from(gs_proto::DESKTOP_APP_ID));
    state
        .events()
        .session_request(params.mode.as_deref().unwrap_or("default"), app_id);
    // A previous attempt that never reached PLAY (or whose client already
    // dropped) is not a stream: a retrying client replaces it instead of
    // getting "host is already streaming" forever.
    match state.sessions().launch(&params, owner_ip) {
        Ok(_) => {}
        Err(SessionError::Busy(_))
            if !state.sessions().has_played() || state.sessions().is_disconnected() =>
        {
            let _ = state.sessions().cancel();
            state.sessions().launch(&params, owner_ip)?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(xml_response(gs_proto::wire::launch_response(
        &LaunchResponse::new(
            &state.config().local_ip.to_string(),
            state.config().rtsp_port,
        ),
    )))
}

/// `GET /resume` — resume a paused session (M2-T8).
///
/// The caller's IP is recorded like on [`launch`] when this call establishes
/// the session; resuming an already live session leaves its owner untouched.
fn resume(state: &DaemonState, request: &Request, peer: Peer<'_>) -> Result<Response, HttpError> {
    let owner_ip = peer.address.parse::<IpAddr>().ok();
    let params = LaunchParams::from_pairs(request.query_pairs());
    state.sessions().resume(&params, owner_ip)?;
    Ok(xml_response(gs_proto::wire::launch_response(
        &LaunchResponse::new(
            &state.config().local_ip.to_string(),
            state.config().rtsp_port,
        ),
    )))
}

/// `GET /cancel` — tear the active session down (M2-T8).
fn cancel(state: &DaemonState) -> Result<Response, HttpError> {
    state.sessions().cancel()?;
    Ok(xml_response(xml::status(true)))
}

fn ensure_session(state: &DaemonState, address: &str) -> Result<String, HttpError> {
    if let Some(id) = state.session_for_address(address) {
        return Ok(id);
    }
    // A phase request with no prior `/pair` is tolerated: some clients skip
    // that call, and refusing here would strand them with no way forward.
    Ok(state.begin_pairing("Unknown device", address)?.id)
}

fn parse_body(request: &Request) -> Result<Element, HttpError> {
    let text = std::str::from_utf8(&request.body)
        .map_err(|_| HttpError::BadRequest(String::from("body is not UTF-8")))?;
    Element::parse(text).map_err(|error| HttpError::BadRequest(error.to_string()))
}

fn pem_to_der(pem: &str) -> Option<Vec<u8>> {
    openssl::x509::X509::from_pem(pem.as_bytes())
        .ok()
        .and_then(|certificate| certificate.to_der().ok())
}

fn xml_response(document: Element) -> Response {
    match document.to_document() {
        Ok(body) => Response::xml(body),
        Err(error) => {
            tracing::error!(%error, "could not serialise response");
            Response::error(Route::Pair, &HttpError::Internal(error.to_string()))
        }
    }
}

/// The client-facing message for an error, in the vocabulary a captured host
/// uses. Internal reasons are logged, never echoed.
///
/// `None` means the captured host sends no `status_message` at all, which is
/// what it does for an unknown path.
fn wire_message(error: &HttpError) -> Option<&str> {
    match error {
        HttpError::Unauthorized => {
            Some("The client is not authorized. Certificate verification failed.")
        }
        HttpError::Forbidden => Some("The client is not authorized."),
        HttpError::MethodNotAllowed => Some("The request method is not allowed."),
        HttpError::BadRequest(_) => Some("Invalid request."),
        HttpError::Busy(_) => Some("The host is already streaming."),
        HttpError::Unavailable(_) => Some("The host could not start a session."),
        HttpError::NotImplemented(_) => Some("Not implemented."),
        HttpError::NotFound => None,
        HttpError::Internal(message) => {
            tracing::error!(%message, "internal error");
            Some("Internal error.")
        }
    }
}

/// Parse the four-digit PIN from an approve claim.
///
/// Exposed for the daemon's `pair` subcommand so the PIN validation rule lives
/// in one place.
///
/// # Errors
///
/// [`HttpError::BadRequest`] when the value is not four decimal digits.
pub fn parse_pin(value: &str) -> Result<Pin, HttpError> {
    Pin::parse(value).map_err(|_| {
        HttpError::BadRequest(String::from(
            "the PIN must be the four digits shown on the TV",
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SessionError;
    use crate::state::{NullEventSink, ServerConfig};
    use gs_crypto::{Identity, TrustStore};
    use std::net::Ipv4Addr;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    /// The fingerprint of the client seeded into a trusted trust store.
    const TRUSTED: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

    /// The fingerprint of a second paired client, so one-client-permits-
    /// another-denies rules are testable.
    const TRUSTED_B: &str = "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";

    fn state_with_trust() -> (TempDir, DaemonState, TrustStore) {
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
        let client = gs_crypto::TrustedClient::new("tv", "TV", "10.0.0.2", TRUSTED, 0);
        trust.add(client, &paths).unwrap();
        let state = DaemonState::new(
            identity,
            paths,
            config,
            Arc::new(NullEventSink),
            trust.clone(),
        );
        (dir, state, trust)
    }

    fn state() -> (TempDir, DaemonState) {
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
        let state = DaemonState::new(
            identity,
            paths,
            config,
            Arc::new(NullEventSink),
            TrustStore::empty(),
        );
        (dir, state)
    }

    /// A paired peer, so the launch route passes authorization.
    fn trusted_peer() -> Peer<'static> {
        Peer {
            address: "10.0.0.2",
            fingerprint: Some(TRUSTED),
            certificate_der: None,
        }
    }

    /// A state with one trusted client and a stub session controller.
    fn trusted_state(
        outcome: Result<crate::LaunchOutcome, SessionError>,
    ) -> (TempDir, DaemonState) {
        let (dir, state, _trust) = state_with_trust();
        let state = state.with_sessions(Arc::new(StubSessions {
            outcome,
            owners: Mutex::new(Vec::new()),
        }));
        (dir, state)
    }

    fn request(method: &str, path: &str, body: &str) -> Request {
        Request {
            method: method.to_owned(),
            path: path.to_owned(),
            query: String::new(),
            headers: Vec::new(),
            body: body.as_bytes().to_vec(),
        }
    }

    fn peer(address: &'static str) -> Peer<'static> {
        Peer {
            address,
            fingerprint: None,
            certificate_der: None,
        }
    }

    /// Wait until a pairing thread has created the session for `address` and
    /// return its id, so the test can approve from outside the held request.
    fn wait_for_session(state: &DaemonState, address: &str) -> String {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(id) = state.session_for_address(address) {
                return id;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the pairing session was never created"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn serverinfo_is_xml_with_the_wire_fields() {
        let (_dir, state) = state();
        let response = handle(&state, &request("GET", "/serverinfo", ""), peer("10.0.0.2"));
        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, "application/xml");
        let text = String::from_utf8(response.body).unwrap();
        assert!(text.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>"));
        let doc = Element::parse(&text).unwrap();
        assert_eq!(doc.child_text("hostname"), Some("host"));
        assert_eq!(doc.child_text("PairStatus"), Some("0"));
        assert_eq!(doc.child_text("HttpsPort"), Some("47984"));
    }

    #[test]
    fn pair_status_is_per_client_not_per_host() {
        // One paired client must not make the host look paired to everyone:
        // Moonlight then skips the PIN exchange and every HTTPS request it
        // makes afterwards fails for the lack of a trusted certificate.
        let (_dir, state, _trust) = state_with_trust();

        let response = handle(&state, &request("GET", "/serverinfo", ""), peer("10.0.0.3"));
        let text = String::from_utf8(response.body).unwrap();
        let doc = Element::parse(&text).unwrap();
        assert_eq!(doc.child_text("PairStatus"), Some("0"));

        let response = handle(&state, &request("GET", "/serverinfo", ""), trusted_peer());
        let text = String::from_utf8(response.body).unwrap();
        let doc = Element::parse(&text).unwrap();
        assert_eq!(doc.child_text("PairStatus"), Some("1"));
    }

    #[test]
    fn applist_has_the_single_desktop_app() {
        let (_dir, state) = state();
        let response = handle(&state, &request("GET", "/applist", ""), peer("10.0.0.2"));
        assert_eq!(response.status, 200);
        let text = String::from_utf8(response.body).unwrap();
        let doc = Element::parse(&text).unwrap();
        let app = doc.find("App").expect("one desktop app");
        assert_eq!(app.child_text("ID"), Some("1"));
    }

    #[test]
    fn getservercert_returns_the_host_certificate() {
        let (_dir, state) = state();
        let response = handle(
            &state,
            &request("GET", "/getservercert", ""),
            peer("10.0.0.2"),
        );
        assert_eq!(response.status, 200);
        let body = String::from_utf8(response.body).unwrap();
        let doc = Element::parse(&body).unwrap();
        assert_eq!(
            doc.attributes
                .first()
                .map(|(k, v)| (k.as_str(), v.as_str())),
            Some(("status_code", "200"))
        );
        assert_eq!(doc.child_text("paired"), Some("1"));
        let cert = crate::xml::hex_decode(doc.child_text("plaincert").unwrap()).unwrap();
        assert!(
            String::from_utf8(cert)
                .unwrap()
                .contains("BEGIN CERTIFICATE")
        );
    }

    #[test]
    fn pair_opens_a_session_and_emits_a_pending_event() {
        let (_dir, state) = state();
        let mut request = request("GET", "/pair", "");
        request.query = String::from("devicename=Living%20Room%20TV");
        // The start holds until the operator approves; drive it from a
        // thread and approve once the session exists.
        let worker_state = state.clone();
        let worker = std::thread::spawn(move || handle(&worker_state, &request, peer("10.0.0.2")));
        let id = wait_for_session(&state, "10.0.0.2");
        state
            .approve_pairing(&id, &Pin::parse("1234").unwrap())
            .unwrap();
        assert_eq!(worker.join().unwrap().status, 200);
        let pending = state.pending_pairings();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].name, "Living Room TV");
    }

    #[test]
    fn pair_stores_the_clientcert_query_parameter() {
        let (_dir, state) = state();
        // A Moonlight client sends its certificate hex-encoded as PEM text;
        // the session stores it as DER.
        let identity = Identity::generate("client").unwrap();
        let mut request = request("GET", "/pair", "");
        request.query = format!(
            "devicename=TV&clientcert={}",
            xml::hex_encode(identity.certificate_pem())
        );
        // The request blocks until the operator approves, so drive it from a
        // thread and approve once the session exists.
        let worker_state = state.clone();
        let worker = std::thread::spawn(move || handle(&worker_state, &request, peer("10.0.0.2")));
        wait_for_session(&state, "10.0.0.2");
        let id = state.session_for_address("10.0.0.2").unwrap();
        state
            .approve_pairing(&id, &Pin::parse("1234").unwrap())
            .unwrap();
        assert_eq!(worker.join().unwrap().status, 200);

        assert_eq!(
            state.client_certificate_der(&id),
            Some(identity.certificate_der().unwrap())
        );
    }

    #[test]
    fn getservercert_holds_until_the_operator_approves() {
        let (_dir, state) = state();
        let mut start = request("GET", "/pair", "");
        start.query = "devicename=TV&phrase=getservercert&salt=0011".to_owned();
        let worker_state = state.clone();
        let (done, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(handle(&worker_state, &start, peer("10.0.0.2")));
        });
        let id = wait_for_session(&state, "10.0.0.2");
        // The client sends this leg with an infinite read timeout and waits
        // for the host-side approval, so nothing may come back before the
        // operator enters the PIN the TV displays.
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(300))
                .is_err(),
            "the certificate was sent before the operator approved"
        );
        state
            .approve_pairing(&id, &Pin::parse("1234").unwrap())
            .unwrap();
        let reply = done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(reply.status, 200);
        let doc = Element::parse(&String::from_utf8(reply.body).unwrap()).unwrap();
        assert_eq!(doc.child_text("paired"), Some("1"));
        assert!(doc.child_text("plaincert").is_some());
    }

    #[test]
    fn getservercert_reports_failure_when_the_request_is_cancelled() {
        let (_dir, state) = state();
        let mut start = request("GET", "/pair", "");
        start.query = "devicename=TV&phrase=getservercert&salt=0011".to_owned();
        let worker_state = state.clone();
        let worker = std::thread::spawn(move || handle(&worker_state, &start, peer("10.0.0.2")));
        let id = wait_for_session(&state, "10.0.0.2");
        // A decline (or an expiry) during the hold must release the client
        // with paired=0, which its stage machine reads as a pairing failure.
        state.cancel_pairing(&id);
        let reply = worker.join().unwrap();
        assert_eq!(reply.status, 200);
        let doc = Element::parse(&String::from_utf8(reply.body).unwrap()).unwrap();
        assert_eq!(doc.child_text("paired"), Some("0"));
    }

    #[test]
    fn pair_phases_drive_the_whole_handshake_on_one_path() {
        use gs_crypto::PairingCrypto as _;

        let (_dir, state) = state();
        let client = Identity::generate("client").unwrap();
        let der = client.certificate_der().unwrap();
        let salt = b"fixed-salt-bytes";
        let pin = Pin::parse("1234").unwrap();

        let mut start = request("GET", "/pair", "");
        start.query = format!(
            "devicename=TV&phrase=getservercert&salt={}&clientcert={}",
            xml::hex_encode(salt),
            xml::hex_encode(&der)
        );
        // The first request holds until the operator approves, so drive it
        // from a thread and approve while it waits — the flow a real client
        // needs, because its later challenge leg only tolerates seconds.
        let worker_state = state.clone();
        let worker = std::thread::spawn(move || handle(&worker_state, &start, peer("10.0.0.2")));
        let id = wait_for_session(&state, "10.0.0.2");

        let crypto = gs_crypto::GameStreamCrypto::new(
            state.identity().certificate(),
            state.identity().key(),
        );
        let key = crypto.derive_pin_key(&pin, salt).unwrap();
        // The operator approves before the client challenge arrives, so the
        // challenge request is answered at once instead of being held for it.
        assert!(state.approve_pairing(&id, &pin).unwrap().is_none());
        let reply = worker.join().unwrap();
        assert_eq!(reply.status, 200);

        let client_secret = b"client-secret-01";
        let mut challenge = request("GET", "/pair", "");
        challenge.query = format!(
            "phrase=clientchallenge&clientchallenge={}",
            xml::hex_encode(&crypto.encrypt(&key, client_secret).unwrap())
        );
        let reply = handle(&state, &challenge, peer("10.0.0.2"));
        assert_eq!(reply.status, 200);
        let doc = Element::parse(&String::from_utf8(reply.body).unwrap()).unwrap();
        assert_eq!(doc.child_text("paired"), Some("1"));
        let response = xml::hex_decode(doc.child_text("challengeresponse").unwrap()).unwrap();
        let plaintext = crypto.decrypt(&key, &response).unwrap();
        let server_secret = &plaintext[32..48];

        let client_secret2 = b"client-secret-02";
        let proof = crypto
            .client_proof(&der, client_secret2, server_secret)
            .unwrap();
        let encrypted_proof = crypto.encrypt(&key, &proof).unwrap();
        let mut response = request("GET", "/pair", "");
        response.query = format!(
            "phrase=serverchallengeresp&serverchallengeresp={}",
            xml::hex_encode(&encrypted_proof)
        );
        let reply = handle(&state, &response, peer("10.0.0.2"));
        assert_eq!(reply.status, 200);
        let doc = Element::parse(&String::from_utf8(reply.body).unwrap()).unwrap();
        assert_eq!(doc.child_text("paired"), Some("1"));
        let pairing_secret = xml::hex_decode(doc.child_text("pairingsecret").unwrap()).unwrap();
        assert_eq!(&pairing_secret[..16], server_secret);
        assert!(pairing_secret.len() > 16, "the signature is appended");

        let mut signer =
            openssl::sign::Signer::new(openssl::hash::MessageDigest::sha256(), client.key())
                .unwrap();
        signer.update(client_secret2).unwrap();
        let signature = signer.sign_to_vec().unwrap();
        let mut blob = client_secret2.to_vec();
        blob.extend_from_slice(&signature);
        let mut secret = request("GET", "/pair", "");
        secret.query = format!(
            "phrase=clientpairingsecret&clientpairingsecret={}",
            xml::hex_encode(&blob)
        );
        let reply = handle(&state, &secret, peer("10.0.0.2"));
        assert_eq!(reply.status, 200);
        let doc = Element::parse(&String::from_utf8(reply.body).unwrap()).unwrap();
        assert_eq!(doc.child_text("paired"), Some("1"));
        assert_eq!(state.phase_of(&id), Some(PairingPhase::Complete));
        assert!(state.is_paired());
    }

    #[test]
    fn pair_challenge_phrase_is_an_acknowledgement_without_a_session() {
        let (_dir, state) = state();
        let mut request = request("GET", "/pair", "");
        request.query = String::from("phrase=pairchallenge");
        let response = handle(&state, &request, peer("10.0.0.2"));
        assert_eq!(response.status, 200);
        let doc = Element::parse(&String::from_utf8(response.body).unwrap()).unwrap();
        assert_eq!(doc.child_text("paired"), Some("1"));
        assert!(state.pending_pairings().is_empty());
    }

    #[test]
    fn pair_rejects_a_malformed_phase_payload() {
        let (_dir, state) = state();
        let mut request = request("GET", "/pair", "");
        request.query = String::from("clientchallenge=not-hex");
        let response = handle(&state, &request, peer("10.0.0.2"));
        assert_eq!(response.status, 200);
        assert_eq!(protocol_status(&response), "400");
    }

    #[test]
    fn a_retried_pair_does_not_duplicate_the_session() {
        let (_dir, state) = state();
        // Each start holds until the operator approves, so drive both
        // attempts from threads: the retry replaces the held session, the
        // replaced attempt is released, and approval releases the survivor.
        let first_request = request("GET", "/pair", "");
        let first_state = state.clone();
        let first =
            std::thread::spawn(move || handle(&first_state, &first_request, peer("10.0.0.2")));
        let _ = wait_for_session(&state, "10.0.0.2");
        let retry_request = request("GET", "/pair", "");
        let retry_state = state.clone();
        let second =
            std::thread::spawn(move || handle(&retry_state, &retry_request, peer("10.0.0.2")));
        assert_eq!(first.join().unwrap().status, 200);
        let id = wait_for_session(&state, "10.0.0.2");
        state
            .approve_pairing(&id, &Pin::parse("1234").unwrap())
            .unwrap();
        assert_eq!(second.join().unwrap().status, 200);
        assert_eq!(state.pending_pairings().len(), 1);
    }

    #[test]
    fn client_challenge_advances_to_awaiting_approval() {
        let (_dir, state) = state();
        let body = "<root><client-challenge><challenge>0a0b</challenge></client-challenge></root>";
        let response = handle(
            &state,
            &request("POST", "/clientchallenge", body),
            peer("10.0.0.2"),
        );
        assert_eq!(response.status, 200);
        let id = state.session_for_address("10.0.0.2").unwrap();
        assert_eq!(state.phase_of(&id), Some(PairingPhase::AwaitingApproval));
    }

    #[test]
    fn launch_without_pairing_returns_a_200_xml_401_envelope() {
        // A captured host answers HTTP 200 and carries the protocol status in
        // the XML body; the client reads `status_code`, not the HTTP line.
        let (_dir, state) = state();
        let response = handle(&state, &request("GET", "/launch", ""), peer("10.0.0.2"));
        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, "application/xml");
        let text = String::from_utf8(response.body).unwrap();
        let doc = Element::parse(&text).unwrap();
        assert_eq!(
            doc.attributes,
            vec![
                (String::from("status_code"), String::from("401")),
                (
                    String::from("status_message"),
                    String::from("The client is not authorized. Certificate verification failed."),
                ),
            ]
        );
    }

    #[test]
    fn not_found_is_a_self_closing_envelope_without_a_message() {
        // Byte-faithful to the capture: `<root status_code="404"/>`, no message.
        let (_dir, state) = state();
        let response = handle(&state, &request("GET", "/nope", ""), peer("10.0.0.2"));
        let text = String::from_utf8(response.body).unwrap();
        assert_eq!(
            text,
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<root status_code=\"404\"/>"
        );
    }

    #[test]
    fn launch_success_returns_the_session_url() {
        let (_dir, state) = trusted_state(Ok(crate::LaunchOutcome {
            mode: gs_proto::StreamMode {
                width: 1280,
                height: 720,
                fps: 60,
            },
            session_url: String::new(),
        }));
        let mut request = request("GET", "/launch", "");
        request.query = String::from("appid=1&mode=1280x720x60");
        let response = handle(&state, &request, trusted_peer());
        assert_eq!(response.status, 200);
        let text = String::from_utf8(response.body).unwrap();
        let doc = Element::parse(&text).unwrap();
        assert_eq!(doc.child_text("gamesession"), Some("1"));
        assert_eq!(
            doc.child_text("sessionUrl0"),
            Some("rtsp://192.168.1.2:48010")
        );
    }

    #[test]
    fn launch_records_the_caller_as_the_session_owner() {
        // The RTSP plane pins stream ownership to the HTTPS peer that
        // launched the session, so `/launch` must forward the peer's IP
        // instead of leaving the pin to whichever host sends the first RTSP
        // request.
        let (_dir, state, _trust) = state_with_trust();
        let stub = Arc::new(StubSessions {
            outcome: Ok(crate::LaunchOutcome {
                mode: gs_proto::StreamMode {
                    width: 1280,
                    height: 720,
                    fps: 60,
                },
                session_url: String::new(),
            }),
            owners: Mutex::new(Vec::new()),
        });
        let state = state.with_sessions(Arc::clone(&stub) as Arc<dyn crate::SessionController>);
        let mut request = request("GET", "/launch", "");
        request.query = String::from("appid=1&mode=1280x720x60");
        let response = handle(&state, &request, trusted_peer());
        assert_eq!(response.status, 200);
        assert_eq!(
            *stub.owners.lock().unwrap(),
            vec![Some(IpAddr::from([10, 0, 0, 2]))]
        );
    }

    fn protocol_status(response: &Response) -> String {
        let text = String::from_utf8(response.body.clone()).unwrap();
        let doc = Element::parse(&text).unwrap();
        doc.attributes
            .iter()
            .find(|(key, _)| key == "status_code")
            .map(|(_, value)| value.clone())
            .unwrap_or_default()
    }

    #[test]
    fn a_busy_session_is_a_409_in_the_protocol_status() {
        let (_dir, state) =
            trusted_state(Err(SessionError::Busy(String::from("already streaming"))));
        let mut request = request("GET", "/launch", "");
        request.query = String::from("mode=1920x1080x60");
        let response = handle(&state, &request, trusted_peer());
        assert_eq!(response.status, 200);
        assert_eq!(protocol_status(&response), "409");
    }

    #[test]
    fn an_unavailable_session_is_a_503_in_the_protocol_status() {
        let (_dir, state) = trusted_state(Err(SessionError::Unavailable(String::from(
            "no compositor",
        ))));
        let mut request = request("GET", "/launch", "");
        request.query = String::from("mode=1920x1080x60");
        let response = handle(&state, &request, trusted_peer());
        assert_eq!(response.status, 200);
        assert_eq!(protocol_status(&response), "503");
    }

    /// A [`crate::SessionController`] with a fixed result, recording the
    /// owner IP each launch was given.
    #[derive(Debug)]
    struct StubSessions {
        outcome: Result<crate::LaunchOutcome, SessionError>,
        owners: Mutex<Vec<Option<IpAddr>>>,
    }

    impl crate::SessionController for StubSessions {
        fn launch(
            &self,
            _params: &gs_proto::dto::LaunchParams,
            owner_ip: Option<IpAddr>,
        ) -> Result<crate::LaunchOutcome, SessionError> {
            self.owners.lock().unwrap().push(owner_ip);
            self.outcome.clone()
        }

        fn cancel(&self) -> Result<(), SessionError> {
            Ok(())
        }

        fn is_streaming(&self) -> bool {
            self.outcome.is_ok()
        }
    }

    #[test]
    fn a_wrong_method_is_rejected_before_the_route_runs() {
        // `read_request` upper-cases any method, so dispatch cannot be on
        // the path alone: POST /cancel must not tear a session down, and
        // DELETE /launch must not start one.
        let (_dir, state) = state();
        let response = handle(&state, &request("POST", "/cancel", ""), peer("10.0.0.2"));
        assert_eq!(protocol_status(&response), "405");
        let text = String::from_utf8(response.body).unwrap();
        let doc = Element::parse(&text).unwrap();
        assert_eq!(
            doc.attributes,
            vec![
                (String::from("status_code"), String::from("405")),
                (
                    String::from("status_message"),
                    String::from("The request method is not allowed."),
                ),
            ]
        );

        let response = handle(&state, &request("DELETE", "/launch", ""), peer("10.0.0.2"));
        assert_eq!(protocol_status(&response), "405");

        // The dedicated pairing routes are POST-only.
        let response = handle(
            &state,
            &request("GET", "/clientchallenge", ""),
            peer("10.0.0.2"),
        );
        assert_eq!(protocol_status(&response), "405");

        // Correct methods are untouched: an unauthorized GET /launch still
        // answers with the 401 protocol envelope, not a 405.
        let response = handle(&state, &request("GET", "/launch", ""), peer("10.0.0.2"));
        assert_eq!(protocol_status(&response), "401");
    }

    #[test]
    fn unknown_routes_are_a_404_envelope() {
        let (_dir, state) = state();
        let response = handle(&state, &request("GET", "/nope", ""), peer("10.0.0.2"));
        assert_eq!(response.status, 200);
        assert_eq!(protocol_status(&response), "404");
    }

    #[test]
    fn a_client_may_only_unpair_itself() {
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
                gs_crypto::TrustedClient::new("client-a", "TV A", "10.0.0.2", TRUSTED, 0),
                &paths,
            )
            .unwrap();
        trust
            .add(
                gs_crypto::TrustedClient::new("client-b", "TV B", "10.0.0.3", TRUSTED_B, 1),
                &paths,
            )
            .unwrap();
        let state = DaemonState::new(identity, paths, config, Arc::new(NullEventSink), trust);
        let caller_a = Peer {
            address: "10.0.0.2",
            fingerprint: Some(TRUSTED),
            certificate_der: None,
        };

        // A paired client asking to revoke another one is forbidden, and the
        // other client survives.
        let mut revoke_other = request("GET", "/unpair", "");
        revoke_other.query = String::from("uniqueid=client-b");
        let response = handle(&state, &revoke_other, caller_a);
        assert_eq!(protocol_status(&response), "403");
        assert_eq!(state.paired_count(), 2, "the other client must survive");

        // Unpairing its own id works.
        let mut revoke_self = request("GET", "/unpair", "");
        revoke_self.query = String::from("uniqueid=client-a");
        let response = handle(&state, &revoke_self, caller_a);
        assert_eq!(protocol_status(&response), "200");
        assert_eq!(state.paired_count(), 1);
        assert!(
            state.is_trusted(Some(TRUSTED_B)),
            "only the caller was removed"
        );
        assert!(!state.is_trusted(Some(TRUSTED)));
    }
}
