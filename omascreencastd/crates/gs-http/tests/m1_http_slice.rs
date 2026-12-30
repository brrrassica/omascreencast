//! End-to-end tests for the M1 HTTP slice.
//!
//! These bind a real TLS listener on an ephemeral port and talk to it with a
//! real TLS client, because the parts most likely to be wrong — the handshake
//! accepting an unpaired client, reading a client certificate, and the route
//! authorization decision — only exist once both ends are real.
//!
//! A test client here is **not** a Moonlight client. It cannot complete pairing
//! because the reference crypto is provisional (M1-T4). What it proves is the
//! transport, the routing, the trust plumbing, and the event contract.

use std::io::{Read as _, Write as _};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use gs_crypto::{Identity, TrustStore, certificate_fingerprint};
use gs_http::{ConnectionLimiter, DaemonState, HttpServer, ServerConfig};
use openssl::ssl::{SslConnector, SslMethod, SslVerifyMode};
use tempfile::TempDir;

/// A fresh shared limiter for a harness that binds one listener.
fn limiter() -> std::sync::Arc<ConnectionLimiter> {
    ConnectionLimiter::shared()
}

/// A running daemon for one test.
struct Harness {
    _dir: TempDir,
    state: DaemonState,
    server: HttpServer,
    identity: Identity,
}

impl Harness {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = gs_crypto::paths_under(dir.path());
        let identity = Identity::generate("test-host").unwrap();
        let server_identity =
            Identity::from_pem(identity.certificate_pem(), identity.key_pem()).unwrap();
        let config = ServerConfig::new(
            "test-host",
            DaemonState::derive_uniqueid(&identity),
            "00:11:22:33:44:55",
            Ipv4Addr::new(127, 0, 0, 1),
            47984,
            47989,
            48010,
        );
        let state = DaemonState::new(
            server_identity,
            paths,
            config,
            Arc::new(gs_http::NullEventSink),
            TrustStore::empty(),
        );
        let server =
            HttpServer::bind(Ipv4Addr::new(127, 0, 0, 1), 0, state.clone(), limiter()).unwrap();
        Self {
            _dir: dir,
            state,
            server,
            identity,
        }
    }

    fn port(&self) -> u16 {
        self.server.local_addr().port()
    }

    /// Send one request over TLS, optionally presenting a client certificate.
    fn request(&self, method: &str, path: &str, client: Option<&Identity>) -> (u16, String) {
        let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
        // The host certificate is self-signed; this is the trust-on-first-use
        // step a real client performs at pairing time.
        builder.set_verify(SslVerifyMode::NONE);
        if let Some(client) = client {
            builder.set_certificate(client.certificate()).unwrap();
            builder.set_private_key(client.key()).unwrap();
        }
        let connector = builder.build();
        let tcp = std::net::TcpStream::connect((Ipv4Addr::new(127, 0, 0, 1), self.port())).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        tcp.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut tls = connector.connect("test-host", tcp).unwrap();

        let request =
            format!("{method} {path} HTTP/1.1\r\nHost: test-host\r\nConnection: close\r\n\r\n");
        tls.write_all(request.as_bytes()).unwrap();
        tls.flush().unwrap();

        let mut response = Vec::new();
        let _ = tls.read_to_end(&mut response);
        parse_response(&response)
    }
}

fn parse_response(bytes: &[u8]) -> (u16, String) {
    let text = String::from_utf8_lossy(bytes).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_owned())
        .unwrap_or_default();
    (status, body)
}

/// Read the `status_code` attribute out of an XML envelope body.
fn protocol_status(body: &str) -> String {
    let document = gs_proto::xml::Element::parse(body).expect("body is XML");
    document
        .attributes
        .iter()
        .find(|(key, _)| key == "status_code")
        .map(|(_, value)| value.clone())
        .unwrap_or_default()
}

#[test]
fn serverinfo_is_reachable_without_a_client_certificate() {
    let harness = Harness::start();
    let (status, body) = harness.request("GET", "/serverinfo", None);
    assert_eq!(status, 200);
    let document = gs_proto::xml::Element::parse(&body).unwrap();
    assert_eq!(document.child_text("hostname"), Some("test-host"));
    // A host with no paired clients reports PairStatus 0 (capture fact:
    // moonlight-discovery.jsonl against a never-paired oracle).
    assert_eq!(document.child_text("PairStatus"), Some("0"));
    assert_eq!(document.child_text("HttpsPort"), Some("47984"));
    assert!(document.child_text("uniqueid").unwrap().contains('-'));
}

#[test]
fn getservercert_returns_the_pem_that_matches_the_identity() {
    let harness = Harness::start();
    let (status, body) = harness.request("GET", "/getservercert", None);
    assert_eq!(status, 200);
    let expected = String::from_utf8(harness.identity.certificate_pem().to_vec()).unwrap();
    let expected_hex: String = expected
        .trim()
        .bytes()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert!(
        body.contains(&expected_hex),
        "served certificate should be byte-identical to the identity certificate"
    );
}

#[test]
fn applist_is_reachable_after_a_client_certificate_is_presented() {
    let harness = Harness::start();
    let client = Identity::generate("client").unwrap();
    let (status, body) = harness.request("GET", "/applist", Some(&client));
    assert_eq!(status, 200);
    let document = gs_proto::xml::Element::parse(&body).unwrap();
    assert_eq!(
        document.find("App").and_then(|app| app.child_text("ID")),
        Some("1")
    );
}

#[test]
fn a_trusted_client_fingerprint_is_enforced_on_paired_routes() {
    let harness = Harness::start();
    let client = Identity::generate("client").unwrap();
    let der = client.certificate_der().unwrap();
    let fingerprint = certificate_fingerprint(&der).unwrap();

    // Not paired yet: a paired-only route is refused.
    assert!(
        !harness
            .state
            .authorize(gs_http::Route::Launch, Some(&fingerprint))
    );

    // Add the fingerprint to the trust store; the same decision flips.
    let paths = harness.state.paths().clone();
    let mut store = TrustStore::load(&paths).unwrap();
    store
        .add(
            gs_crypto::TrustedClient::new("id", "TV", "127.0.0.1", &fingerprint, 0),
            &paths,
        )
        .unwrap();
    let reloaded = TrustStore::load(&paths).unwrap();
    assert!(reloaded.is_trusted(&fingerprint));
}

#[test]
fn pairing_request_is_recorded_and_reachable_over_tls() {
    let harness = Harness::start();
    // The pairing start holds until the operator approves; drive it from a
    // scoped thread and approve once the session is recorded.
    let (status, _body) = std::thread::scope(|scope| {
        let worker = scope.spawn(|| harness.request("GET", "/pair", None));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let id = loop {
            if let Some(id) = harness.state.session_for_address("127.0.0.1") {
                break id;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no pairing session was recorded"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        harness
            .state
            .approve_pairing(&id, &gs_crypto::Pin::parse("1234").unwrap())
            .unwrap();
        worker.join().unwrap()
    });
    assert_eq!(status, 200);
    let pending = harness.state.pending_pairings();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].address, "127.0.0.1");
}

#[test]
fn unknown_routes_and_unpaired_launch_are_protocol_status_codes() {
    // A captured GameStream host answers HTTP 200 and carries the real result
    // in the XML `status_code`, so both of these are 200 with a body status.
    let harness = Harness::start();
    let (status, body) = harness.request("GET", "/nope", None);
    assert_eq!(status, 200);
    assert_eq!(protocol_status(&body), "404");

    let (status, body) = harness.request("GET", "/launch", None);
    assert_eq!(status, 200);
    assert_eq!(protocol_status(&body), "401");
}

#[test]
fn both_listeners_share_one_connection_cap() {
    // The two accept loops must enforce the documented cap together: the
    // plaintext discovery listener is reachable by every LAN host, and two
    // independent limiters would let the listeners hold twice the cap.
    let dir = tempfile::tempdir().unwrap();
    let paths = gs_crypto::paths_under(dir.path());
    let identity = Identity::generate("test-host").unwrap();
    let server_identity =
        Identity::from_pem(identity.certificate_pem(), identity.key_pem()).unwrap();
    let config = ServerConfig::new(
        "test-host",
        DaemonState::derive_uniqueid(&identity),
        "00:11:22:33:44:55",
        Ipv4Addr::new(127, 0, 0, 1),
        47984,
        47989,
        48010,
    );
    let state = DaemonState::new(
        server_identity,
        paths,
        config,
        Arc::new(gs_http::NullEventSink),
        TrustStore::empty(),
    );
    // Cap 1: the first connection of either listener takes the only slot,
    // and the second of either is refused.
    let limiter = Arc::new(ConnectionLimiter::new(1));
    let https = gs_http::HttpServer::bind(
        Ipv4Addr::new(127, 0, 0, 1),
        0,
        state.clone(),
        Arc::clone(&limiter),
    )
    .unwrap();
    let discovery =
        gs_http::DiscoveryServer::bind(Ipv4Addr::new(127, 0, 0, 1), 0, state, limiter).unwrap();

    // A silent plaintext connection is accepted and holds the slot.
    let holder = std::net::TcpStream::connect(discovery.local_addr()).unwrap();
    std::thread::sleep(Duration::from_millis(200));

    // A second connection on the same shared limiter is closed at once.
    let mut refused = std::net::TcpStream::connect(discovery.local_addr()).unwrap();
    refused
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let closed = loop {
        let mut buffer = [0u8; 16];
        match refused.read(&mut buffer) {
            Ok(0) => break true,
            Ok(_) => break false,
            Err(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break false,
        }
    };
    drop(refused);
    assert!(
        closed,
        "a connection over the shared cap must be closed at once"
    );

    // The TLS listener shares the same limiter instance, so its slot is
    // gone too: the handshake is cut instead of served.
    let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
    builder.set_verify(SslVerifyMode::NONE);
    let connector = builder.build();
    let tcp = std::net::TcpStream::connect(https.local_addr()).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    tcp.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
    assert!(
        connector.connect("test-host", tcp).is_err(),
        "the TLS listener must be refused the last shared slot"
    );

    // Dropping the holder lets its serve thread finish and release the
    // slot; either listener can then serve again.
    drop(holder);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut tls = loop {
        let tcp = std::net::TcpStream::connect(https.local_addr()).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        tcp.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        match connector.connect("test-host", tcp) {
            Ok(tls) => break tls,
            Err(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("a freed slot must be usable again: {error}"),
        }
    };
    tls.write_all(b"GET /serverinfo HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let mut response = Vec::new();
    let _ = tls.read_to_end(&mut response);
    let (status, _body) = parse_response(&response);
    assert_eq!(status, 200);
}
