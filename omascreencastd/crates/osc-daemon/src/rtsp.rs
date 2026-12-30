//! The RTSP control listener: `OPTIONS`/`DESCRIBE`/`SETUP`/`PLAY`/`TEARDOWN`
//! (M2-T4).
//!
//! # What this lands and what it does not
//!
//! This server turns the `gs-rtsp` message layer into a live control
//! conversation: it answers `DESCRIBE` with the SDP for the mode the session
//! manager committed to, binds a UDP media socket on `SETUP`, reports the port
//! back, and transitions to streaming on `PLAY`. On `PLAY` it starts the real
//! capture -> VAAPI encode -> RTP pipeline, plus the Opus audio path when the
//! client set up `streamid=1`.
//!
//! The test-pattern capture backend still exists for pipeline tests, but it is
//! no longer what `PLAY` runs. A successful `PLAY` means the pipeline started;
//! it does not by itself prove that a client decoded pixels, which is why the
//! live interop status is tracked separately in `docs/protocol.md`.
//!
//! # Encrypted RTSP
//!
//! `rtspenc` is offered by the client on `/launch` (`rikey`), and the
//! [`gs_rtsp::RtspCipher`] framing exists, but the byte-exact key derivation is
//! still provisional (M2-T2, blocked on M0-T5). This listener therefore speaks
//! plaintext RTSP and logs that an encrypted offer was seen but not honoured;
//! M6-T10 makes `rtspenc` mandatory once the capture pins the derivation.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use gs_capture::{Capture, WaylandShm};
use gs_encode::{
    Encoder, EncoderConfig, FfmpegChild, OggOpusDemuxer, PixelFormat,
    annexb::{contains_idr, strip_filler_nals},
    bgra_to_nv12, default_vaapi_device,
};
use gs_http::SessionController as _;
use gs_proto::constants::{DEFAULT_AUDIO_PORT, DEFAULT_VIDEO_PORT};
use gs_proto::ipc::{IpcEvent, phase};
use gs_rtsp::message::parse_request;
use gs_rtsp::sdp::VideoSdp;
use gs_rtsp::{Method, Response, RtspError as MessageError};
use gs_stream::{
    AudioPacketizer, ControlDecoder, ControlKey, ControlKind, ControlMessage, EncodedFrame, Pacer,
    TimestampOrder, TimestampTracker, VideoPacketizer, rtp::video_frame_header, timestamp_48k,
    timestamp_90k,
};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use rustix::process::{Pid, Signal};
use rusty_enet::{Event, Host, HostSettings};

use crate::ipc::IpcHub;
use crate::session::SessionManager;

/// How long a read may block before the connection re-checks shutdown.
pub const IO_TIMEOUT: Duration = Duration::from_millis(200);

/// How soon after one IDR restart another may be requested.
const IDR_RESTART_MIN_INTERVAL: Duration = Duration::from_secs(2);

/// How long a dropped client's output is kept before it is reaped (M6-T3).
///
/// Long enough for Moonlight to reconnect after a network blip, short enough
/// that a forgotten session cannot pin a virtual monitor forever.
pub const RECONNECT_GRACE: Duration = Duration::from_secs(30);

/// How long the accept loop sleeps between polls while shutting down.
pub const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// How long an RTSP connection may sit without a single byte before it is
/// closed.
///
/// Moonlight opens a fresh connection per request, so a connection lives for
/// milliseconds; one that stays silent is a dribbler pinning a thread, and
/// N dribbling connections would otherwise pin N threads forever.
const RTSP_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long an RTSP connection may live in total, from accept.
///
/// The idle timeout above resets on every byte, so a client trickling one
/// byte at a time never looks idle and could hold a connection slot and a
/// thread forever. This server answers exactly one request per connection
/// (Moonlight opens a fresh connection per request and waits for the
/// close), so a connection that is still unfinished this long after accept
/// is never a legitimate handshake: the whole OPTIONS → DESCRIBE → SETUP →
/// PLAY chain happens on separate connections that each complete in
/// milliseconds.
const RTSP_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);

/// How many RTSP connections may be served at once.
///
/// Each connection is one thread. The cap bounds a dribbling client's
/// ability to pin threads; a real client holds at most a handful of
/// connections for milliseconds each.
const MAX_RTSP_CONNECTIONS: usize = 64;

/// How long the end-of-input drain waits for one access unit before giving
/// up on the encoder.
///
/// After `close_input`, a healthy `ffmpeg` flushes its remaining access
/// units in well under a second; a wedged-but-alive one (a VAAPI driver
/// stall) never reaches stdout EOF, and an unbounded wait here would block
/// the encode-thread join and every teardown path behind it. The timeout is
/// reported as an encoder failure and `Encoder::stop` reaps the child within
/// its own bounded grace.
const ENCODER_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// How often the encode watchdog re-examines the encoder.
const WATCHDOG_POLL: Duration = Duration::from_millis(250);

/// How long the encode watchdog waits for the encoder child before logging
/// that the start is running late. `encoder.start` spawns `ffmpeg` in
/// milliseconds, so a wait this long is a slow spawn under load, not a sign
/// the child will never come: the watchdog keeps waiting until the child
/// appears, the start fails, or the run stops, because standing down here
/// would leave the rest of the run unwatched.
const WATCHDOG_START_TIMEOUT: Duration = Duration::from_secs(5);

/// How long an encoder may produce no access unit while the capture side is
/// still producing frames before the watchdog treats it as wedged and kills
/// the child. A healthy encoder emits one access unit per frame; a stall
/// this long means the client sees no video while the panel still says
/// CASTING, so turning the wedge into an ordinary encoder failure is the
/// honest report.
const ENCODER_STALL_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the capture side may produce no frame before the watchdog stops
/// comparing. With nothing coming in — a static screen, or the end-of-input
/// drain — there is no evidence the encoder is wedged, and killing it would
/// tear down a session that might just be idle.
const CAPTURE_QUIET_TIMEOUT: Duration = Duration::from_secs(10);

/// Where the client receives a media stream.
///
/// The authority is the source address of the pings the client sends on the
/// stream's UDP socket (Sunshine learns it the same way), so it is shared with
/// the thread that drains those pings. The `Transport` header is only the
/// initial guess.
type ClientAddr = Arc<Mutex<Option<SocketAddr>>>;

/// Current client address, ignoring a poisoned lock.
fn client_addr(slot: &ClientAddr) -> Option<SocketAddr> {
    *slot.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a media datagram or `SETUP` may update the client's address.
///
/// The stream's UDP sockets are shared by every RTSP client, so only the
/// host the session belongs to may point them anywhere: a datagram from any
/// other IP must be ignored, or a single spoofed ping would redirect the
/// video and audio to an attacker. A `None` pin (no session peer seen yet)
/// adopts the first source, and a reconnect from the same host — with any
/// source port — is always allowed.
fn media_address_allowed(expected: Option<Ipv4Addr>, source: SocketAddr) -> bool {
    match expected {
        None => true,
        Some(expected) => source.ip() == IpAddr::V4(expected),
    }
}

/// The IPv4 address of a peer, or `None` for a non-IPv4 peer.
fn peer_ipv4(peer: SocketAddr) -> Option<Ipv4Addr> {
    match peer {
        SocketAddr::V4(v4) => Some(*v4.ip()),
        SocketAddr::V6(_) => None,
    }
}

/// Whether a peer that produced a control event is the pinned client itself.
///
/// The control channel is one UDP port any LAN host may send datagrams to, so
/// an `Event::Disconnect` (which tears the whole live stream down) is only
/// honoured when it comes from the host the session was pinned to at
/// `SETUP`; anything else is noise from a foreign host. With no pin yet —
/// before any session or `SETUP` — nothing is owned and no peer qualifies,
/// which leaves the event harmless exactly when there is nothing to tear
/// down.
fn disconnect_owner(pinned: Option<Ipv4Addr>, peer: Option<Ipv4Addr>) -> bool {
    matches!((pinned, peer), (Some(pinned), Some(peer)) if pinned == peer)
}

/// Whether a request arriving on this connection may act on the stream.
///
/// RTSP is unauthenticated TCP, and one [`Connection`] is shared by every
/// client, so a `PLAY` or `TEARDOWN` from any LAN host would start or kill
/// the live stream. The session is pinned to its client's host in
/// `client_ip` at `SETUP`, so afterwards only that host may drive the
/// stream — the same rule the control channel applies with
/// [`disconnect_owner`]. With no pin yet nothing is owned and no peer
/// qualifies.
fn request_is_owner(connection: &Connection) -> bool {
    disconnect_owner(connection.client_ip, connection.peer.and_then(peer_ipv4))
}

/// The refusal a non-owner receives for a stream request.
///
/// `404 Not Found` matches what a `DESCRIBE` for a session the requester
/// does not have gets: the live session is not this peer's, and nothing
/// about it is revealed. Moonlight sends `PLAY` only for a session it
/// launched itself and never sends `TEARDOWN`, so no real client sees this.
fn refusal(wrap: impl FnOnce(Response) -> Response) -> Response {
    wrap(Response::new(404, "Not Found"))
}

/// Drain pings from a media socket and remember where they came from.
///
/// Only sources from the session's pinned peer IP are adopted; anything else
/// is logged and ignored, so another host cannot claim the stream.
fn spawn_ping_reader(
    socket: Arc<UdpSocket>,
    client: ClientAddr,
    stop: Arc<AtomicBool>,
    expected: Option<Ipv4Addr>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name(String::from("osc-ping"))
        .spawn(move || {
            let mut buffer = [0u8; 64];
            while !stop.load(Ordering::SeqCst) {
                // The socket has a read timeout, so a silent client just loops
                // back and re-checks the stop flag.
                if let Ok((_, address)) = socket.recv_from(&mut buffer) {
                    if !media_address_allowed(expected, address) {
                        tracing::debug!(%address, "ignoring a ping from a non-client source");
                        continue;
                    }
                    let mut slot = client.lock().unwrap_or_else(PoisonError::into_inner);
                    if *slot != Some(address) {
                        tracing::debug!(%address, "client media address");
                        *slot = Some(address);
                    }
                }
            }
        })
}

/// One PLAY capture run: everything the pipeline thread needs, owned so it can
/// outlive the RTSP connection object.
#[derive(Debug, Clone)]
struct Pipeline {
    hub: Arc<IpcHub>,
    output: String,
    width: u32,
    height: u32,
    fps: u32,
    /// CBR bitrate tier for the committed mode, in kbit/s.
    bitrate_kbps: u32,
    video: Arc<UdpSocket>,
    client: ClientAddr,
    stop: Arc<AtomicBool>,
    /// RTP packet ceiling the client asked for on SETUP.
    mtu: usize,
    /// Codec the client negotiated; HEVC when it asked for it.
    codec: gs_encode::Codec,
    /// CLOCK_MONOTONIC at PLAY, shared with the audio thread so both RTP
    /// timelines have the same origin.
    session_start: Duration,
}

/// Injection point for the PLAY capture thread, so a spawn failure is testable.
type CaptureSpawner = fn(Pipeline) -> io::Result<JoinHandle<()>>;

/// How many captured frames may wait for the encoder before capture drops one.
const FRAME_QUEUE: usize = 2;

/// One captured frame on its way to the encoder.
///
/// The capture timestamp travels with the pixels: the RTP timestamp must be
/// taken at capture, never at send (plan §2.4), and dropping the timestamp in
/// the channel would silently turn it into a send-time stamp.
#[derive(Debug, Clone)]
struct CapturedFrame {
    captured_at: Duration,
    data: Vec<u8>,
}

/// IPv4 and UDP headers that sit outside the RTP payload.
const UDP_IP_HEADER_LEN: usize = 20 + 8;

/// Path MTU we assume when sizing RTP packets.
///
/// 1400 is the smallest MTU found on ordinary Ethernet/VLAN paths and matches
/// this host's uplink. Using the common 1500 here would emit 1428-byte IP
/// packets that a 1400-byte link fragments, and a single lost fragment costs
/// the client the whole frame.
const PATH_MTU: usize = 1400;

/// Largest RTP packet (UDP payload) that fits the assumed path MTU without IP
/// fragmentation. This is the ceiling the packetiser treats as its MTU.
const RTP_MTU: usize = PATH_MTU - UDP_IP_HEADER_LEN;

/// RTP synchronisation source for this host's video stream.
const VIDEO_SSRC: u32 = 0x4F4D_4153; // "OMAS"

/// RTP synchronisation source for this host's audio stream.
const AUDIO_SSRC: u32 = 0x4F4D_4154; // "OMAT"

/// Opus frame duration used when the client does not announce one, in
/// milliseconds.
///
/// Moonlight configures its Opus decoder with `samplesPerFrame =
/// 48 * AudioPacketDuration` and picks 5 ms unless its decoder is slow, so a
/// packet longer than this cannot be decoded into the client's buffer.
const DEFAULT_AUDIO_FRAME_MS: u64 = 5;

/// Opus frame durations libopus can encode, in milliseconds.
///
/// The client's `x-nv-aqos.packetDuration` must match one of these; anything
/// else is ignored rather than handed to the encoder.
const SUPPORTED_AUDIO_FRAME_MS: [u64; 6] = [5, 10, 20, 40, 60, 120];

/// PipeWire node name of the sink the stream captures.
const AUDIO_SINK_NAME: &str = "omascreencast_sink";

/// Human-readable name of that sink, as shown by audio applets.
const AUDIO_SINK_DESCRIPTION: &str = "Omascreencast Audio Sink";

/// `NVFF_AUDIO_ENCRYPTION` in the client's `x-nv-general.featureFlags`.
///
/// Moonlight sets this whenever it wants audio payloads encrypted (today it
/// opts in by default), and then refuses every packet it cannot decrypt.
const NVFF_AUDIO_ENCRYPTION: u32 = 0x20;

/// AES-128-CBC key material for the audio payloads.
///
/// The client sends the key as `rikey` and the IV base as `rikeyid` on
/// `/launch`. Each packet is encrypted on its own with PKCS#7 padding and an
/// IV whose first four bytes are `big_endian(rikeyid + sequence)`, exactly as
/// Sunshine does and as Moonlight's decoder reconstructs it.
#[derive(Clone)]
struct AudioEncryption {
    key: [u8; 16],
    key_id: u32,
}

impl std::fmt::Debug for AudioEncryption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AudioEncryption(<redacted>)")
    }
}

impl AudioEncryption {
    fn new(key: &[u8; 16], key_id: u32) -> Self {
        Self { key: *key, key_id }
    }

    /// Encrypt one Opus frame for the given RTP sequence number.
    fn encrypt(&self, opus: &[u8], sequence: u16) -> Option<Vec<u8>> {
        let mut iv = [0u8; 16];
        iv[..4].copy_from_slice(&self.key_id.wrapping_add(u32::from(sequence)).to_be_bytes());
        openssl::symm::encrypt(
            openssl::symm::Cipher::aes_128_cbc(),
            &self.key,
            Some(&iv),
            opus,
        )
        .ok()
    }
}

/// One audio run: the hub, the output name, the socket, the client, the
/// shared session clock, and the Opus frame duration the client's decoder
/// expects.
#[derive(Debug, Clone)]
struct AudioPipeline {
    /// Where audio (and video) failures are reported.
    hub: Arc<IpcHub>,
    /// The output the session streams, named in failure events.
    output: String,
    socket: Arc<UdpSocket>,
    client: ClientAddr,
    stop: Arc<AtomicBool>,
    session_start: Duration,
    /// Opus frame duration, in milliseconds, from the client's ANNOUNCE.
    packet_ms: u64,
    /// AES-CBC parameters when the client asked for encrypted audio.
    encryption: Option<AudioEncryption>,
}

/// Why the RTSP listener could not start or stop.
#[derive(Debug, thiserror::Error)]
pub enum RtspServerError {
    /// The TCP socket could not be bound.
    #[error("rtsp listener: {0}")]
    Io(#[from] std::io::Error),
}

/// A bound RTSP listener and its accept thread.
pub struct RtspServer {
    address: SocketAddr,
    control_address: Option<SocketAddr>,
    shutdown: Arc<AtomicBool>,
    /// Stream state shared by every RTSP connection.
    ///
    /// Moonlight opens a new TCP connection for each RTSP request, so the
    /// sockets bound at `SETUP` and the capture thread started at `PLAY` must
    /// outlive the connection that created them.
    connection: Arc<Mutex<Connection>>,
    thread: Option<JoinHandle<()>>,
    control_thread: Option<JoinHandle<()>>,
    reaper_thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for RtspServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtspServer")
            .field("address", &self.address)
            .field("control_address", &self.control_address)
            .finish_non_exhaustive()
    }
}

impl RtspServer {
    /// Bind `bind:port` and serve RTSP `DESCRIBE`/`SETUP`/`PLAY`.
    ///
    /// # Errors
    ///
    /// [`RtspServerError::Io`] when the socket cannot be bound.
    pub fn bind(
        bind: Ipv4Addr,
        port: u16,
        control_port: u16,
        sessions: Arc<SessionManager>,
        hub: IpcHub,
    ) -> Result<Self, RtspServerError> {
        let listener = TcpListener::bind(SocketAddr::from((bind, port)))?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let control = UdpSocket::bind(SocketAddr::from((bind, control_port)))?;
        control.set_read_timeout(Some(POLL_INTERVAL))?;
        let control_address = control.local_addr().ok();
        let shutdown = Arc::new(AtomicBool::new(false));
        let connection = Arc::new(Mutex::new(Connection::new(sessions.clone(), hub.clone())));
        connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .control_port = control_port;
        // Cancellation wiring. HTTP /cancel, IPC SessionCancel and the
        // reaper free the slot and remove the output without touching this
        // module, so the capture run would keep encoding against a
        // destroyed output for up to a full teardown cycle — and a client
        // that relaunches and PLAYs inside that window would get a `200
        // OK` behind a dying run. The hook only signals the current run's
        // stop flag: it never joins threads and never takes the connection
        // mutex, because a cancel can arrive from a TEARDOWN handler that
        // already holds it (joining would trade the stall for a lock-order
        // deadlock with the capture thread). The signalled run unwinds on
        // its own, `reap_finished_capture` cleans it up, and the next
        // `PLAY` starts a fresh pipeline.
        let stop_signal = {
            let state = connection.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(&state.stop_signal)
        };
        sessions.set_cancel_hook(Box::new(move || {
            if let Some(stop) = stop_signal
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
            {
                stop.store(true, Ordering::SeqCst);
            }
        }));
        let thread = {
            let shutdown = Arc::clone(&shutdown);
            let connection = Arc::clone(&connection);
            thread::Builder::new()
                .name(String::from("osc-rtsp"))
                .spawn(move || accept_loop(listener, connection, shutdown, bind))?
        };
        let control_thread = {
            let shutdown = Arc::clone(&shutdown);
            let sessions = Arc::clone(&sessions);
            let connection = Arc::clone(&connection);
            thread::Builder::new()
                .name(String::from("osc-control"))
                .spawn(move || control_loop(control, sessions, shutdown, connection))?
        };
        let reaper_thread = {
            let shutdown = Arc::clone(&shutdown);
            let sessions = Arc::clone(&sessions);
            thread::Builder::new()
                .name(String::from("osc-reaper"))
                .spawn(move || {
                    while !shutdown.load(Ordering::SeqCst) {
                        thread::sleep(Duration::from_secs(1));
                        sessions.reap(std::time::Instant::now(), RECONNECT_GRACE);
                    }
                })?
        };
        Ok(Self {
            address,
            control_address,
            shutdown,
            connection,
            thread: Some(thread),
            control_thread: Some(control_thread),
            reaper_thread: Some(reaper_thread),
        })
    }

    /// The address the listener is bound to.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }

    /// The UDP control-channel address, when it was bound.
    #[must_use]
    pub fn control_address(&self) -> Option<SocketAddr> {
        self.control_address
    }

    /// Stop accepting and join the accept thread. Idempotent.
    pub fn shutdown(&mut self) {
        if self.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.control_thread.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.reaper_thread.take() {
            let _ = thread.join();
        }
        // The capture thread is owned by the shared connection, not by the
        // listener threads, so join it here or the process could exit with it
        // still sending frames.
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .reset();
    }
}

impl Drop for RtspServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn accept_loop(
    listener: TcpListener,
    connection: Arc<Mutex<Connection>>,
    shutdown: Arc<AtomicBool>,
    bind: Ipv4Addr,
) {
    // Live connection count, so a dribbling client cannot pin an unbounded
    // number of threads.
    let live = Arc::new(AtomicUsize::new(0));
    while !shutdown.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _address)) => {
                // Reserve a slot, and give it back if the cap is already
                // full. `fetch_add` returns the previous count, so the
                // check-and-reserve is atomic without a separate load.
                if live.fetch_add(1, Ordering::SeqCst) >= MAX_RTSP_CONNECTIONS {
                    live.fetch_sub(1, Ordering::SeqCst);
                    tracing::warn!(
                        cap = MAX_RTSP_CONNECTIONS,
                        "too many RTSP connections; closing the new one"
                    );
                    continue;
                }
                let connection = Arc::clone(&connection);
                let shutdown = Arc::clone(&shutdown);
                let guard = ConnectionGuard {
                    live: Arc::clone(&live),
                };
                let _ = thread::Builder::new()
                    .name(String::from("osc-rtsp-conn"))
                    .spawn(move || {
                        serve_connection(stream, connection, shutdown, bind, guard);
                    });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(POLL_INTERVAL);
            }
            Err(_) => thread::sleep(POLL_INTERVAL),
        }
    }
}

/// Releases one accept-loop connection slot when the connection ends.
///
/// Every exit path of `serve_stream` drops this, so no path leaks a slot.
struct ConnectionGuard {
    live: Arc<AtomicUsize>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::SeqCst);
    }
}

fn serve_connection(
    mut stream: TcpStream,
    connection: Arc<Mutex<Connection>>,
    shutdown: Arc<AtomicBool>,
    bind: Ipv4Addr,
    _guard: ConnectionGuard,
) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let peer = stream.peer_addr().ok();
    serve_stream(
        &mut stream,
        &connection,
        shutdown,
        peer,
        bind,
        RTSP_IDLE_TIMEOUT,
        RTSP_TOTAL_TIMEOUT,
    );
}

/// Serve the GameStream control channel.
///
/// The channel is ENet over UDP, and every application message on it is
/// AES-GCM encrypted with the `rikey` from `/launch`. An unrecognised message
/// is discarded rather than treated as a protocol error: a newer client must
/// not be able to wedge the host.
fn control_loop(
    socket: UdpSocket,
    sessions: Arc<SessionManager>,
    shutdown: Arc<AtomicBool>,
    connection: Arc<Mutex<Connection>>,
) {
    let mut host = match Host::new(socket, HostSettings::default()) {
        Ok(host) => host,
        Err(error) => {
            tracing::warn!(?error, "control channel could not start");
            return;
        }
    };
    // One decoder per launch key: the sequence space restarts with every
    // session, so the replay window must not survive a new key.
    let mut decoder: Option<ControlDecoder> = None;
    while !shutdown.load(Ordering::SeqCst) {
        loop {
            match host.service() {
                Ok(Some(event)) => {
                    handle_control_event(event, &sessions, &connection, &mut decoder)
                }
                Ok(None) => break,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => {
                    tracing::warn!(%error, "control channel failed");
                    break;
                }
            }
        }
        host.flush();
        // Wait for the next datagram (or the shutdown flag) instead of
        // spinning; the ENet socket is non-blocking.
        let mut fds = [PollFd::new(host.socket().as_fd(), PollFlags::POLLIN)];
        let _ = poll(&mut fds, PollTimeout::from(20u16));
    }
}

/// The ENet disconnect path: mark the session for the reconnect window and
/// release the media pin.
///
/// The client may be reconnecting: keep the output for the grace window
/// instead of tearing the session down immediately. Only the pinned
/// client's own disconnect may reach this — see [`disconnect_owner`] —
/// because a foreign host connecting to the control port and leaving must
/// not abort a live session.
///
/// The pin is released with the mark. With the `keep` drop policy a pinned
/// client IP would survive a client IP change (DHCP renewal, Wi-Fi to
/// Ethernet), and the reconnecting client's `SETUP` would then be rejected
/// and its pings ignored — a black stream no path ever recovers from. The
/// tradeoff is that during the reconnect window another host may pin the
/// media, but no media is flowing there and the window is exactly the one
/// an ENet disconnect already opens — consistent with this module's LAN
/// threat model, where authorisation happens at pairing time.
fn handle_control_disconnect(sessions: &SessionManager, connection: &Mutex<Connection>) {
    if sessions.is_streaming() {
        sessions.mark_disconnected(Instant::now());
        let mut state = connection.lock().unwrap_or_else(PoisonError::into_inner);
        state.pinned_session = None;
        state.client_ip = None;
        state.reset();
    }
}

/// Whether a control datagram that cannot be authenticated still proves the
/// client is alive.
///
/// A session launched without `rikey` (it is optional on `/launch`) cannot
/// authenticate any control traffic: there is no key to check a GCM tag
/// with, so authenticity is IP-bound — exactly the rule the `Connect` arm
/// applies. A datagram from the pinned client IP therefore counts as
/// liveness for such a session; with a `rikey` present the stricter
/// decrypt-success requirement below stands and this gate never fires.
/// Without it, a rikey-less session whose only liveness mark predates
/// `PLAY` is reaped 30 s after `PLAY` even while its media streams fine.
fn unauthenticated_liveness_counts(
    rikeyless: bool,
    pinned: Option<Ipv4Addr>,
    peer: Option<Ipv4Addr>,
) -> bool {
    rikeyless && disconnect_owner(pinned, peer)
}

fn handle_control_event(
    event: Event<'_, UdpSocket>,
    sessions: &SessionManager,
    connection: &Mutex<Connection>,
    decoder: &mut Option<ControlDecoder>,
) {
    match event {
        Event::Connect { peer, data } => {
            tracing::debug!(connect_data = data, "control channel connected");
            let peer_ip = peer.address().and_then(peer_ipv4);
            let pinned = connection
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .client_ip;
            // The control channel is the only disconnect signal, so a
            // pinned client's connect proves it is there (session.rs
            // never-connected detection counts from `PLAY`). A connect from
            // any other host says nothing about the client and must not
            // keep a dead session pinned.
            if disconnect_owner(pinned, peer_ip) {
                sessions.mark_control_activity(Instant::now());
            } else {
                tracing::debug!(
                    ?peer_ip,
                    "ignoring a connect from a host that is not the session's client"
                );
            }
            // Match the client's own patience: a silent peer is gone.
            peer.set_timeout(2, 10_000, 10_000);
        }
        Event::Disconnect { peer, data } => {
            let peer_ip = peer.address().and_then(peer_ipv4);
            let pinned = connection
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .client_ip;
            // Tearing the stream down is a state change any LAN host could
            // otherwise trigger by connecting to the control port and
            // disconnecting; only the pinned client's disconnect counts.
            if disconnect_owner(pinned, peer_ip) {
                tracing::info!(data, "control channel disconnected");
                handle_control_disconnect(sessions, connection);
            } else {
                tracing::debug!(
                    ?peer_ip,
                    data,
                    "ignoring a disconnect from a host that is not the session's client"
                );
            }
        }
        Event::Receive { peer, packet, .. } => {
            let peer_ip = peer.address().and_then(peer_ipv4);
            let pinned = connection
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .client_ip;
            let active = sessions.active();
            let key = active
                .as_ref()
                .and_then(|session| session.rikey.as_ref())
                .and_then(|key| ControlKey::from_bytes(key.as_bytes()).ok());
            let Some(key) = key else {
                if active
                    .as_ref()
                    .is_some_and(|session| session.rikey.is_none())
                    && unauthenticated_liveness_counts(true, pinned, peer_ip)
                {
                    // A rikey-less session cannot authenticate anything, but
                    // a datagram from the pinned client IP is still proof
                    // the client is there (see
                    // [`unauthenticated_liveness_counts`]); without this the
                    // session would be reaped 30 s after `PLAY` even while
                    // its media streams fine.
                    sessions.mark_control_activity(Instant::now());
                } else if active
                    .as_ref()
                    .is_some_and(|session| session.rikey.is_none())
                {
                    tracing::debug!(
                        ?peer_ip,
                        "undecryptable control traffic from a host that is not the \
                         session's client; not counted as liveness"
                    );
                } else {
                    tracing::warn!("control message arrived without a usable launch key");
                }
                return;
            };
            // A new launch key starts a new sequence space: replace the
            // decoder so the replay window cannot reject the fresh session's
            // low sequences.
            if decoder
                .as_ref()
                .is_none_or(|existing| existing.key() != &key)
            {
                *decoder = Some(ControlDecoder::new(key));
            }
            let Some(decoder) = decoder.as_mut() else {
                return;
            };
            match decoder.decrypt(packet.data()) {
                Ok(Some(message)) => {
                    // Liveness from authentic traffic only: the datagram
                    // decrypted with the session rikey (the GCM tag
                    // verified, so its sender holds the key) *and* its
                    // source is the pinned client. Counting anything
                    // earlier — any datagram, decrypted or not — let a
                    // foreign host keep a dead client's session pinned
                    // forever with undecryptable filler. `Ok(None)` does
                    // not authenticate either: the decoder returns it for
                    // an unsupported envelope before any tag check.
                    if disconnect_owner(pinned, peer_ip) {
                        sessions.mark_control_activity(Instant::now());
                        // Commands change shared state (`Termination` ends the
                        // session, `RequestIdr` restarts capture), so they follow
                        // the same owner rule as liveness. The rikey is
                        // client-chosen and only delivered to the launcher over
                        // HTTPS, which makes "holds the key" equivalent to
                        // "owns the session" today; the explicit gate keeps
                        // that true if key material ever leaks.
                        handle_control_message(&message, sessions, connection);
                    } else {
                        tracing::debug!(
                            ?peer_ip,
                            "decryptable control traffic from a host that is not the \
                             session's client; ignoring liveness and commands"
                        );
                    }
                }
                Ok(None) => tracing::debug!("control envelope not supported"),
                Err(error) => tracing::warn!(%error, "control message rejected"),
            }
        }
    }
}

fn handle_control_message(
    message: &ControlMessage,
    sessions: &SessionManager,
    connection: &Mutex<Connection>,
) {
    match message.kind() {
        ControlKind::Ping => tracing::debug!("control ping"),
        ControlKind::LossStats => {}
        ControlKind::RequestIdr => {
            tracing::debug!("client requested an IDR");
            // The client lost frames and cannot recover from them without a
            // new keyframe: restart the capture run (rate-limited) so it
            // receives a fresh IDR.
            connection
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .restart_capture();
        }
        ControlKind::Termination => {
            tracing::info!("control channel asked to end the session");
            let _ = sessions.cancel();
            connection
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .reset();
        }
        ControlKind::Input | ControlKind::Unknown(_) => {}
    }
}

/// Per-connection streaming state.
struct Connection {
    sessions: Arc<SessionManager>,
    hub: IpcHub,
    video_socket: Option<Arc<UdpSocket>>,
    /// Where the client asked for RTP, learned from `SETUP` and the RTSP peer.
    client_video_addr: Option<SocketAddr>,
    audio_socket: Option<Arc<UdpSocket>>,
    client_audio_addr: Option<SocketAddr>,
    audio_thread: Option<JoinHandle<()>>,
    /// The RTSP peer, used to complete the client's RTP address.
    peer: Option<SocketAddr>,
    /// The host the active session belongs to, pinned from its RTSP peer.
    client_ip: Option<Ipv4Addr>,
    /// The output of the session `client_ip` was pinned for, so a new
    /// session from a different host re-pins instead of inheriting the old
    /// client's address.
    pinned_session: Option<String>,
    /// The default-route interface every socket binds to (D16).
    bind: Ipv4Addr,
    /// UDP port of the control channel, reported to `SETUP streamid=2`.
    control_port: u16,
    /// RTP packet ceiling, lowered to what the client asked for on SETUP.
    video_mtu: usize,
    /// Codec the client negotiated in ANNOUNCE.
    video_codec: gs_encode::Codec,
    /// Opus frame duration the client's decoder is configured for, from
    /// `x-nv-aqos.packetDuration` in ANNOUNCE.
    audio_packet_ms: u64,
    /// Whether the client asked for AES-CBC encrypted audio in ANNOUNCE.
    audio_encryption: bool,
    /// When the capture run was last restarted for an `RequestIdr`.
    last_idr_restart: Option<Instant>,
    stop_capture: Arc<AtomicBool>,
    capture_thread: Option<JoinHandle<()>>,
    /// The stop flag of the current capture run, visible to the session
    /// cancellation hook.
    ///
    /// A `/cancel` may arrive from a path that already holds the connection
    /// mutex (an RTSP `TEARDOWN` handler), so the hook must never take that
    /// mutex; it signals the flag in this cell instead. `start_pipeline`
    /// fills the cell when a run starts and `stop_capture` empties it, so
    /// the hook can only ever signal a run that exists.
    stop_signal: Arc<Mutex<Option<Arc<AtomicBool>>>>,
}

impl Connection {
    fn new(sessions: Arc<SessionManager>, hub: IpcHub) -> Self {
        Self {
            sessions,
            hub,
            video_socket: None,
            client_video_addr: None,
            audio_socket: None,
            client_audio_addr: None,
            audio_thread: None,
            peer: None,
            client_ip: None,
            pinned_session: None,
            bind: Ipv4Addr::UNSPECIFIED,
            control_port: gs_proto::DEFAULT_CONTROL_PORT,
            video_mtu: RTP_MTU,
            video_codec: gs_encode::Codec::H264,
            audio_packet_ms: DEFAULT_AUDIO_FRAME_MS,
            audio_encryption: false,
            last_idr_restart: None,
            stop_capture: Arc::new(AtomicBool::new(false)),
            capture_thread: None,
            stop_signal: Arc::new(Mutex::new(None)),
        }
    }

    /// Drop the whole stream: capture threads, media sockets and addresses.
    ///
    /// The next session starts from a clean slate instead of inheriting the
    /// previous client's RTP ports.
    fn reset(&mut self) {
        self.stop_capture();
        self.video_socket = None;
        self.audio_socket = None;
        self.client_video_addr = None;
        self.client_audio_addr = None;
        self.video_mtu = RTP_MTU;
        self.video_codec = gs_encode::Codec::H264;
        self.audio_packet_ms = DEFAULT_AUDIO_FRAME_MS;
        self.audio_encryption = false;
        // A fresh session may ask for an IDR restart at once.
        self.last_idr_restart = None;
    }

    fn stop_capture(&mut self) {
        self.stop_capture.store(true, Ordering::SeqCst);
        if let Some(thread) = self.capture_thread.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.audio_thread.take() {
            let _ = thread.join();
        }
        // A fresh flag is needed if PLAY comes again after TEARDOWN.
        self.stop_capture = Arc::new(AtomicBool::new(false));
        // The fresh flag belongs to no run yet, and the cancellation hook
        // must not signal it: a PLAY after TEARDOWN would otherwise start
        // a pipeline that is already told to stop.
        *self
            .stop_signal
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Reap a capture run that already ended on its own, keeping the rest of
    /// the stream state.
    ///
    /// A capture thread that finished — a compositor error ended the run, or
    /// the session was cancelled through `/cancel` or IPC without any client
    /// sending `TEARDOWN` — still occupies the slot, and a `PLAY` that saw
    /// `Some` would answer `200 OK` without ever starting an encoder: the
    /// client hangs on a black stream. The dead run is joined and its
    /// ping-learned addresses are cleared, while the sockets and the
    /// SETUP-negotiated settings stay: a reconnecting client reuses the same
    /// preferred media ports on its next `SETUP`, so the next `PLAY` can
    /// start a fresh pipeline without one.
    fn reap_finished_capture(&mut self) {
        let finished = self
            .capture_thread
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
            || self
                .audio_thread
                .as_ref()
                .is_some_and(JoinHandle::is_finished);
        if finished {
            // This stops the run's ping readers with the same flag and joins
            // every thread of it, live or not: an audio thread that outlived
            // a dead capture would otherwise compete with the next run's
            // readers for the same socket's pings.
            self.stop_capture();
            self.client_video_addr = None;
            self.client_audio_addr = None;
        }
    }

    /// Restart the capture run so the client receives a fresh IDR.
    ///
    /// `RequestIdr` is the client's only loss-recovery request, and this
    /// encoder cannot honour it in-stream (`request_keyframe` is unsupported
    /// on the `ffmpeg` child) — so with no FEC parity, one lost RTP packet
    /// froze the client until the GOP boundary. The restart reuses the
    /// reconnect machinery — stop the pipeline, respawn it on the sockets
    /// the client already set up — without cancelling the session or
    /// clearing session state, and the fresh keyframe reaches the client
    /// through the reconnect-tolerant behaviour it already shows.
    ///
    /// Rate-limited to one restart every [`IDR_RESTART_MIN_INTERVAL`], so a
    /// burst of requests cannot churn the pipeline. Full FEC parity
    /// generation is the proper fix for single-packet loss and is tracked
    /// for later.
    ///
    /// Runs inside the connection mutex and joins the old run, so it can
    /// take a moment — the same cost a `TEARDOWN` pays.
    fn restart_capture(&mut self) {
        let now = Instant::now();
        if let Some(last) = self.last_idr_restart
            && now.duration_since(last) < IDR_RESTART_MIN_INTERVAL
        {
            tracing::debug!("IDR restart requested inside the rate-limit window; ignoring");
            return;
        }
        self.last_idr_restart = Some(now);
        if self.capture_thread.is_none() {
            tracing::debug!("IDR restart requested with no capture run; ignoring");
            return;
        }
        tracing::info!("client requested an IDR; restarting the capture run");
        // The same path a finished run and a fresh `PLAY` take: join the old
        // pipeline, clear what its pings learned, and start a fresh one that
        // re-learns the client address and sends a fresh IDR.
        self.stop_capture();
        self.client_video_addr = None;
        self.client_audio_addr = None;
        let Some(active) = self.sessions.active() else {
            return;
        };
        match start_pipeline(self, &active, spawn_capture) {
            Ok(()) => {}
            Err(StartError::NoVideoSocket) => {
                tracing::warn!("IDR restart found no video socket");
            }
            Err(StartError::Spawn(error)) => {
                tracing::warn!(%error, "IDR restart could not respawn the capture");
                self.hub.emit(&IpcEvent::session_phase(
                    &active.output,
                    phase::ERROR,
                    Some(format!("capture could not restart: {error}")),
                ));
            }
        }
    }
}

/// Whether a connection has been silent longer than the idle deadline.
///
/// `last_bytes_at` is when the connection last delivered bytes, or when it
/// was opened if it never delivered any. Moonlight sends one request per
/// connection, so a connection that stays silent for the deadline is a
/// dribbler pinning a thread, not a client mid-request.
fn connection_idle(last_bytes_at: Instant, now: Instant, idle_timeout: Duration) -> bool {
    now.duration_since(last_bytes_at) >= idle_timeout
}

/// Whether a connection has lived longer than its total deadline.
///
/// The idle clock resets on every byte, so a byte-by-byte trickling client
/// never looks idle and could otherwise hold a slot and thread forever.
/// The deadline is absolute: measured from accept, immune to trickling.
fn connection_expired(accepted_at: Instant, now: Instant, total_timeout: Duration) -> bool {
    now.duration_since(accepted_at) >= total_timeout
}

/// Serve one RTSP request on one TCP connection.
///
/// Moonlight opens a fresh connection per request and reads the response
/// until the server closes it, exactly like Sunshine, which shuts the socket
/// down after every message. The stream state therefore lives in the shared
/// [`Connection`], not here: closing this socket must not stop a capture that
/// `PLAY` started.
///
/// A connection that delivers no bytes for `idle_timeout` is closed (F4):
/// the read loop would otherwise spin on `WouldBlock` forever for an idle
/// peer, pinning one thread per dribbling connection. A connection that
/// has lived `total_timeout` since accept is closed too: the idle clock
/// resets on every byte, so only the total deadline bounds a client that
/// trickles one byte at a time.
fn serve_stream(
    stream: &mut (impl Read + Write),
    connection: &Arc<Mutex<Connection>>,
    shutdown: Arc<AtomicBool>,
    peer: Option<SocketAddr>,
    bind: Ipv4Addr,
    idle_timeout: Duration,
    total_timeout: Duration,
) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    // Bytes reset the idle clock; a connection that never delivered any is
    // idle from the moment it was accepted.
    let mut last_bytes_at = Instant::now();
    // The total deadline is not reset by anything: a connection that is
    // still unfinished this long after accept is a dribbler, not a client
    // mid-request.
    let accepted_at = Instant::now();

    loop {
        if shutdown.load(Ordering::SeqCst) {
            return;
        }
        if connection_expired(accepted_at, Instant::now(), total_timeout) {
            tracing::debug!(?peer, "closing an RTSP connection past its total deadline");
            return;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(count) => {
                last_bytes_at = Instant::now();
                buffer.extend_from_slice(&chunk[..count]);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if connection_idle(last_bytes_at, Instant::now(), idle_timeout) {
                    tracing::debug!(?peer, "closing an idle RTSP connection");
                    return;
                }
                continue;
            }
            Err(_) => return,
        }

        match parse_request(&buffer) {
            Ok((request, _consumed)) => {
                let response = {
                    let mut state = connection.lock().unwrap_or_else(PoisonError::into_inner);
                    // Ownership gate, before any state mutation: a session
                    // whose `/launch` recorded the launcher's IP belongs to
                    // that launcher, not to whichever host sends the first
                    // parsed RTSP request. An unpaired host polling the RTSP
                    // port could otherwise win the pin after another client's
                    // `/launch`, then `SETUP` and `PLAY` into the live screen
                    // while the real client is refused. The refusal is the
                    // same `404` a non-owner already gets for `PLAY` and
                    // `TEARDOWN`; it applies to every method, `OPTIONS`
                    // included, because a capability list reveals nothing the
                    // refuser should not learn and answering it would still
                    // single out a live session for a foreign peer.
                    let owner = state.sessions.active().and_then(|active| active.owner_ip);
                    let peer_is_owner = match owner {
                        // No recorded owner: the historical first-request pin
                        // below still applies, so every request is handled.
                        None => true,
                        Some(owner) => peer.is_some_and(|peer| peer.ip() == owner),
                    };
                    if !peer_is_owner {
                        tracing::debug!(
                            peer = ?peer,
                            owner = ?owner,
                            "refusing an RTSP request from a host that did not \
                             launch the session"
                        );
                        let cseq = request.cseq();
                        refusal(move |response| match cseq {
                            Some(cseq) => response.with_cseq(cseq),
                            None => response,
                        })
                    } else {
                        state.peer = peer;
                        state.bind = bind;
                        // Pin the media peer for the session this request
                        // belongs to. One Connection is shared by every RTSP
                        // client, so the media address must only ever be
                        // learned from the host the active session belongs to;
                        // a new session (a fresh output) may come from a
                        // different host and re-pins. With a recorded owner
                        // only the owner passes the gate above, so the pin is
                        // adopted from its IP on any source port — which is
                        // what keeps a reconnect after the grace-window
                        // release working.
                        if let Some(output) = state.sessions.active().map(|active| active.output) {
                            if state.pinned_session.as_deref() != Some(output.as_str()) {
                                state.pinned_session = Some(output);
                                state.client_ip = peer.and_then(peer_ipv4);
                            }
                        }
                        handle_request(&mut state, &request)
                    }
                };
                let _ = stream.write_all(&response.serialize());
                let _ = stream.flush();
                // One request per connection: the client is waiting for this
                // close to finish reading the response.
                return;
            }
            Err(MessageError::Incomplete) => {
                if connection_idle(last_bytes_at, Instant::now(), idle_timeout) {
                    tracing::debug!(?peer, "closing an idle RTSP connection");
                    return;
                }
                continue;
            }
            Err(error) => {
                let response = Response::new(400, "Bad Request");
                let _ = stream.write_all(&response.serialize());
                tracing::debug!(%error, "rejected malformed RTSP request");
                return;
            }
        }
    }
}

fn handle_request(connection: &mut Connection, request: &gs_rtsp::Request) -> Response {
    let cseq = request.cseq();
    let with_cseq = |response: Response| match cseq {
        Some(cseq) => response.with_cseq(cseq),
        None => response,
    };

    tracing::debug!(method = %request.method.as_str(), uri = %request.uri, "rtsp request");

    match request.method {
        Method::Options => {
            let mut response = Response::ok();
            response
                .headers
                .insert("Public", "OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN");
            with_cseq(response)
        }
        Method::Describe => describe(connection, with_cseq),
        Method::Setup => setup(connection, request, with_cseq),
        Method::Play => {
            if request_is_owner(connection) {
                play(connection, with_cseq)
            } else {
                tracing::debug!(
                    peer = ?connection.peer,
                    "refusing a PLAY from a host that is not the session's client"
                );
                refusal(with_cseq)
            }
        }
        Method::Teardown => {
            if request_is_owner(connection) {
                connection.reset();
                let _ = connection.sessions.cancel();
                with_cseq(Response::ok())
            } else {
                // Tearing the stream down is a state change any LAN host
                // with one TCP connection could otherwise trigger; only
                // the host the session was pinned to may send it. Moonlight
                // does not send TEARDOWN, so this cannot strand a real
                // client's stream.
                tracing::debug!(
                    peer = ?connection.peer,
                    "refusing a TEARDOWN from a host that is not the session's client"
                );
                refusal(with_cseq)
            }
        }
        Method::Announce => {
            // Moonlight puts `x-nv-video[0].packetSize` in the ANNOUNCE SDP,
            // not in SETUP. It is the client's receive buffer size; a larger
            // RTP packet is truncated and the frame discarded as corrupt.
            if let Some(size) = parse_packet_size(&request.body) {
                connection.video_mtu = size.clamp(200, RTP_MTU);
                tracing::debug!(
                    packet_size = size,
                    using = connection.video_mtu,
                    "client packet size (ANNOUNCE)"
                );
            }
            // Moonlight announces the codec it picked from the SDP: 0 H.264,
            // 1 HEVC. Anything else falls back to H.264.
            if let Some(format) = parse_bit_stream_format(&request.body) {
                connection.video_codec = gs_encode::Codec::from_bit_stream_format(format);
                tracing::debug!(
                    bit_stream_format = format,
                    codec = ?connection.video_codec,
                    "client video codec (ANNOUNCE)"
                );
            }
            // Moonlight's Opus decoder is configured for a fixed frame
            // duration; a longer packet fails to decode and the stream is
            // silent. It tells us the duration here, so the encoder must match.
            if let Some(ms) = parse_audio_packet_duration(&request.body) {
                connection.audio_packet_ms = ms;
                tracing::debug!(packet_ms = ms, "client audio packet duration (ANNOUNCE)");
            }
            // Moonlight enables audio decryption when it sets this bit, and
            // then drops every packet that is not AES-CBC encrypted.
            if let Some(flags) = parse_feature_flags(&request.body) {
                connection.audio_encryption = flags & NVFF_AUDIO_ENCRYPTION != 0;
                tracing::debug!(
                    flags,
                    encrypted = connection.audio_encryption,
                    "client feature flags (ANNOUNCE)"
                );
            }
            with_cseq(Response::ok())
        }
    }
}

fn describe(connection: &Connection, wrap: impl FnOnce(Response) -> Response) -> Response {
    let Some(active) = connection.sessions.active() else {
        return Response::new(404, "Not Found");
    };
    // The `o=` origin host is informational; the client connects to the address
    // it already used, so a loopback placeholder is honest here and the mode is
    // what actually matters.
    let sdp = VideoSdp::new("omascreencast", active.mode)
        .with_audio()
        .to_sdp();
    let mut response = Response::ok();
    response.headers.insert("Content-Type", "application/sdp");
    response.headers.insert("Content-Base", "rtsp://localhost/");
    response.body = sdp.into_bytes();
    wrap(response)
}

fn setup(
    connection: &mut Connection,
    request: &gs_rtsp::Request,
    wrap: impl FnOnce(Response) -> Response,
) -> Response {
    // Moonlight sets up each stream separately, naming it in the URI:
    // streamid=audio, streamid=video and streamid=control (older clients use
    // the numeric streamid=1/0/2 instead), each with its own UDP port pair.
    // The control socket is already bound for the whole daemon lifetime, so
    // report its port instead of binding another one.
    if request.uri.contains("streamid=control") || request.uri.contains("streamid=2") {
        let mut transport = format!(
            "RTP/AVP/UDP;unicast;server_port={}",
            connection.control_port
        );
        if let Some(client_port) = parse_client_port(request.headers.get("transport")) {
            transport.push_str(";client_port=");
            transport.push_str(&client_port);
        }
        let mut response = Response::ok();
        response.headers.insert("Transport", transport);
        response.headers.insert("Session", "1");
        return wrap(response);
    }
    let is_audio = request.uri.contains("streamid=audio") || request.uri.contains("streamid=1");
    let slot = if is_audio {
        &mut connection.audio_socket
    } else {
        &mut connection.video_socket
    };
    if slot.is_none() {
        // Bind the GameStream media ports (video 47998, audio 48000) rather
        // than an ephemeral one: clients send their RTP pings to the advertised
        // `server_port`, and host firewalls (UFW here allows 47998:48010) only
        // let those through. The Transport header still reports the actual
        // port, so falling back to an ephemeral one keeps the stream working
        // when the preferred port is taken on an unfiltered network.
        let preferred = if is_audio {
            DEFAULT_AUDIO_PORT
        } else {
            DEFAULT_VIDEO_PORT
        };
        let socket = match UdpSocket::bind(SocketAddr::from((connection.bind, preferred))) {
            Ok(socket) => socket,
            Err(error) => {
                tracing::warn!(
                    %error,
                    port = preferred,
                    "preferred media port unavailable; using an ephemeral port"
                );
                match UdpSocket::bind(SocketAddr::from((connection.bind, 0))) {
                    Ok(socket) => socket,
                    Err(error) => {
                        tracing::warn!(%error, "could not bind a media UDP socket");
                        return Response::new(500, "Internal Server Error");
                    }
                }
            }
        };
        let _ = socket.set_read_timeout(Some(Duration::from_millis(50)));
        // Audio goes first on the wire: EF/DSCP marking lets a Wi-Fi access
        // point put it in the voice class, and SO_PRIORITY selects the
        // high band in pfifo_fast. Video is marked as bulk AF41.
        let class = if is_audio {
            crate::priority::TrafficClass::Audio
        } else {
            crate::priority::TrafficClass::Video
        };
        crate::priority::mark_media_socket(&socket, class);
        *slot = Some(Arc::new(socket));
    }
    let port = slot
        .as_ref()
        .and_then(|socket| socket.local_addr().ok())
        .map_or(0, |address| address.port());
    if !is_audio && let Some(size) = parse_packet_size(&request.body) {
        // The client's receive buffer is exactly this size; a larger RTP
        // packet would be truncated and the frame discarded as corrupt.
        connection.video_mtu = size.clamp(200, RTP_MTU);
        tracing::debug!(
            packet_size = size,
            using = connection.video_mtu,
            "client packet size"
        );
    }
    let client_port = parse_client_port(request.headers.get("transport"));
    if let (Some(peer), Some(client_port)) = (connection.peer, client_port.as_deref())
        && let Some(rtp_port) = parse_rtp_port(client_port)
    {
        let address = SocketAddr::new(peer.ip(), rtp_port);
        if media_address_allowed(connection.client_ip, address) {
            if is_audio {
                connection.client_audio_addr = Some(address);
            } else {
                connection.client_video_addr = Some(address);
            }
        } else {
            tracing::warn!(
                client = %address,
                "SETUP from a host other than the session's client; ignoring"
            );
        }
    }
    tracing::debug!(
        audio = is_audio,
        server_port = port,
        client = ?if is_audio { connection.client_audio_addr } else { connection.client_video_addr },
        "media SETUP"
    );
    let mut transport = format!("RTP/AVP/UDP;unicast;server_port={port}");
    if let Some(client_port) = &client_port {
        transport.push_str(";client_port=");
        transport.push_str(client_port);
    }
    let mut response = Response::ok();
    response.headers.insert("Transport", transport);
    response.headers.insert("Session", "1");
    wrap(response)
}

/// Encode progress shared by the capture, encode, and watchdog threads.
///
/// The watchdog exists because a wedged-but-alive encoder is invisible to
/// every control path: the client stops receiving video, the ENet channel is
/// healthy, and `write_frame` blocks forever on a full stdin pipe, so a live
/// session freezes with the panel still showing CASTING. The watchdog kills
/// the child in that case, which turns the wedge into an ordinary encoder
/// failure with the existing terminal-phase emission — no new states.
#[derive(Debug)]
struct EncodeWatchdog {
    /// Guarded state; capture and encode write it while the watchdog reads.
    state: Mutex<WatchdogState>,
}

/// The state [`encoder_stalled`] decides on.
#[derive(Debug, Clone)]
struct WatchdogState {
    /// When the capture run began, anchoring the stall clock for an encoder
    /// that has never emitted an access unit.
    started: Instant,
    /// When capture last produced a frame, sent or dropped.
    last_captured: Option<Instant>,
    /// When the encoder last emitted an access unit.
    last_access_unit: Option<Instant>,
    /// Whether the input pipe is closed and the run is draining its tail.
    input_closed: bool,
    /// The encoder child's pid while it runs; `None` before the encoder
    /// started and after it was reaped, which is the watchdog's stop signal.
    child_pid: Option<u32>,
    /// Whether the encoder's start attempt failed before any child existed,
    /// so the wait-for-start phase knows a still-missing pid will never
    /// appear and can stop waiting.
    start_failed: bool,
}

impl EncodeWatchdog {
    /// A fresh tracker for one capture run.
    fn shared() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(WatchdogState {
                started: Instant::now(),
                last_captured: None,
                last_access_unit: None,
                input_closed: false,
                child_pid: None,
                start_failed: false,
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WatchdogState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record that capture produced a frame, whether or not the encoder
    /// accepted it (a dropped frame is still capture-side progress).
    fn note_captured(&self, at: Instant) {
        self.lock().last_captured = Some(at);
    }

    /// Record that the encoder emitted an access unit.
    fn note_access_unit(&self, at: Instant) {
        self.lock().last_access_unit = Some(at);
    }

    /// Record that the run began draining the encoder's tail.
    fn note_input_closed(&self) {
        self.lock().input_closed = true;
    }

    /// Record the running encoder child, starting the watch.
    fn note_child(&self, pid: u32) {
        self.lock().child_pid = Some(pid);
    }

    /// Record that the encoder child has been reaped; the watchdog exits on
    /// the next poll.
    fn clear_child(&self) {
        self.lock().child_pid = None;
    }

    /// Record that the encoder's start attempt failed, so no child will ever
    /// appear: the wait-for-start phase ends instead of waiting forever.
    fn note_start_failed(&self) {
        self.lock().start_failed = true;
    }

    /// A consistent read of the state the watchdog decides on.
    fn snapshot(&self) -> WatchdogState {
        self.lock().clone()
    }
}

/// Whether the encoder looks wedged and the watchdog should kill the child.
///
/// The encoder is wedged when capture is still producing frames but no
/// access unit has been emitted for [`ENCODER_STALL_TIMEOUT`]: a healthy
/// encoder emits one per frame, orders of magnitude more often. An encoder
/// that has never emitted anything is counted from the run start, so a wedge
/// before the first keyframe is caught too. When capture stopped producing
/// — a static screen, or the end-of-input drain (`input_closed`, which has
/// its own receive timeout) — there is no evidence of a wedge, and the
/// watchdog stands down rather than killing an idle or already-failing run.
///
/// A full wedged-`ffmpeg` integration test would need a child that consumes
/// stdin while refusing to emit; the predicate this decides on is unit
/// tested instead.
fn encoder_stalled(
    started: Instant,
    last_captured: Option<Instant>,
    last_access_unit: Option<Instant>,
    now: Instant,
    input_closed: bool,
) -> bool {
    if input_closed {
        return false;
    }
    let Some(last_captured) = last_captured else {
        return false;
    };
    if now.duration_since(last_captured) > CAPTURE_QUIET_TIMEOUT {
        return false;
    }
    let reference = last_access_unit.unwrap_or(started);
    now.duration_since(reference) > ENCODER_STALL_TIMEOUT
}

/// Spawn the encode watchdog for one capture run.
///
/// Mirrors the audio thread: spawned with the pipeline, joined by the
/// capture thread once the encoder thread has been joined.
fn spawn_encoder_watchdog(
    watchdog: Arc<EncodeWatchdog>,
    stop: Arc<AtomicBool>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name(String::from("osc-encode-watch"))
        .spawn(move || encoder_watchdog_loop(watchdog, stop))
}

/// Watch the encoder for a wedge and kill the child when one is found.
///
/// Killing the child closes its stdout, which ends the output reader and
/// unblocks the encode thread; its blocked `write_frame` fails with `EPIPE`
/// and the run ends through the ordinary encoder-error path. The watchdog
/// exits on its own once the child is reaped (its pid slot clears), the
/// start attempt fails before any child exists, or the run's stop flag
/// flips, so the capture thread's join is bounded by the poll interval.
fn encoder_watchdog_loop(watchdog: Arc<EncodeWatchdog>, stop: Arc<AtomicBool>) {
    // The encoder starts a moment after the capture thread; wait for its
    // pid before watching.
    if wait_for_encoder_start(&watchdog, &stop, Instant::now() + WATCHDOG_START_TIMEOUT) {
        while !stop.load(Ordering::SeqCst) {
            thread::sleep(WATCHDOG_POLL);
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let state = watchdog.snapshot();
            let Some(pid) = state.child_pid else {
                return;
            };
            if encoder_stalled(
                state.started,
                state.last_captured,
                state.last_access_unit,
                Instant::now(),
                state.input_closed,
            ) {
                tracing::warn!(
                    pid,
                    "encoder produced no access unit while capture kept producing; \
                     killing the wedged encoder"
                );
                // The pid is a real child pid, so the conversions cannot fail in
                // practice; a failure here simply skips the kill.
                if let Some(raw) = i32::try_from(pid).ok().and_then(Pid::from_raw) {
                    let _ = rustix::process::kill_process(raw, Signal::KILL);
                }
                return;
            }
        }
    }
}

/// Wait for the encoder child to appear, and report whether it did.
///
/// A start that outlasts `deadline` is slow — a spawn under load — not
/// absent: past the deadline the wait only logs and goes on, because
/// standing down here would leave the rest of the run unwatched, invisible
/// to the very wedge protection the watchdog exists for. The wait ends
/// when the child appears (the caller starts watching), the start attempt
/// fails before any child exists, or the run's stop flag flips.
fn wait_for_encoder_start(watchdog: &EncodeWatchdog, stop: &AtomicBool, deadline: Instant) -> bool {
    let mut reported_late = false;
    loop {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        let state = watchdog.snapshot();
        if state.child_pid.is_some() {
            return true;
        }
        if state.start_failed {
            return false;
        }
        if !reported_late && Instant::now() >= deadline {
            reported_late = true;
            tracing::debug!(
                "encoder start has not produced a child within the expected \
                 window; the watchdog keeps waiting"
            );
        }
        thread::sleep(WATCHDOG_POLL);
    }
}

fn spawn_capture(pipeline: Pipeline) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name(String::from("osc-capture"))
        .spawn(move || capture_loop(pipeline))
}

fn play(connection: &mut Connection, wrap: impl Fn(Response) -> Response) -> Response {
    play_with(connection, wrap, spawn_capture)
}

/// Why a capture pipeline could not be started.
enum StartError {
    /// `SETUP` never bound the video socket, so there is nothing to stream.
    NoVideoSocket,
    /// The capture thread could not be spawned.
    Spawn(io::Error),
}

/// Start the capture pipeline for `active` when no run occupies the slot.
///
/// Shared by `PLAY` and the IDR restart, so a restart is literally the same
/// machinery a fresh play uses: the ping readers, the pipeline, and the
/// `CASTING` phase event.
///
/// # Errors
///
/// [`StartError`] when the video socket is missing or the capture thread
/// cannot be spawned; the caller decides what the client and the panel see.
fn start_pipeline(
    connection: &mut Connection,
    active: &crate::session::ActiveSession,
    spawn: CaptureSpawner,
) -> Result<(), StartError> {
    // A reconnecting client clears the window as soon as it plays again.
    connection.sessions.clear_disconnected();
    let Some(video) = connection.video_socket.as_ref().map(Arc::clone) else {
        return Err(StartError::NoVideoSocket);
    };
    let stop = Arc::clone(&connection.stop_capture);
    let hub = Arc::new(connection.hub.clone());
    let output = active.output.clone();
    let session_start = monotonic_now();
    // The client's RTP port is where its pings come from, not what the
    // `Transport` header claims, so the socket is drained for them while
    // the stream runs.
    let video_client: ClientAddr = Arc::new(Mutex::new(connection.client_video_addr));
    if let Err(error) = spawn_ping_reader(
        Arc::clone(&video),
        Arc::clone(&video_client),
        Arc::clone(&stop),
        connection.client_ip,
    ) {
        tracing::warn!(%error, "video ping reader could not be spawned");
    }
    let pipeline = Pipeline {
        hub: Arc::clone(&hub),
        output: output.clone(),
        width: u32::from(active.mode.width),
        height: u32::from(active.mode.height),
        fps: u32::from(active.mode.fps),
        bitrate_kbps: active.mode.bitrate_kbps(),
        video,
        client: video_client,
        stop: Arc::clone(&stop),
        mtu: connection.video_mtu,
        codec: connection.video_codec,
        session_start,
    };
    let thread = spawn(pipeline).map_err(StartError::Spawn)?;
    connection.capture_thread = Some(thread);
    // The run is cancellable from now on: the session cancellation hook
    // signals exactly this flag.
    *connection
        .stop_signal
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&stop));
    if let Some(socket) = connection.audio_socket.as_ref().map(Arc::clone) {
        let audio_client: ClientAddr = Arc::new(Mutex::new(connection.client_audio_addr));
        if let Err(error) = spawn_ping_reader(
            Arc::clone(&socket),
            Arc::clone(&audio_client),
            Arc::clone(&connection.stop_capture),
            connection.client_ip,
        ) {
            tracing::warn!(%error, "audio ping reader could not be spawned");
        }
        // The client decrypts audio with the key it sent on
        // `/launch`, not with a separate audio key. Without both
        // halves the packets would be undecryptable, so fall back
        // to plaintext and say so rather than send garbage.
        let encryption = if connection.audio_encryption {
            match (active.rikey.as_ref(), active.rikeyid) {
                (Some(key), Some(key_id)) => Some(AudioEncryption::new(key.as_bytes(), key_id)),
                _ => {
                    tracing::warn!("client asked for encrypted audio without a launch key");
                    None
                }
            }
        } else {
            None
        };
        let audio = AudioPipeline {
            hub: Arc::clone(&hub),
            output: output.clone(),
            socket,
            client: audio_client,
            stop: Arc::clone(&connection.stop_capture),
            session_start,
            packet_ms: connection.audio_packet_ms,
            encryption,
        };
        match spawn_audio(audio) {
            Ok(thread) => connection.audio_thread = Some(thread),
            Err(error) => tracing::warn!(%error, "audio thread could not be spawned"),
        }
    }
    hub.emit(&IpcEvent::session_phase(
        &output,
        phase::CASTING,
        Some(String::from("PLAY")),
    ));
    Ok(())
}

fn play_with(
    connection: &mut Connection,
    wrap: impl Fn(Response) -> Response,
    spawn: CaptureSpawner,
) -> Response {
    let Some(active) = connection.sessions.active() else {
        return Response::new(404, "Not Found");
    };
    // A capture run that ended on its own still occupies the slot; reap it
    // so this PLAY starts a fresh pipeline instead of answering `200 OK`
    // with nothing behind it.
    connection.reap_finished_capture();
    // A run whose stop flag is already set — a `/cancel`, IPC cancel or
    // reaper fired through the cancellation hook while the thread is still
    // unwinding — must not be reused either: it is about to stop, and a
    // `200 OK` behind it would be a black stream recoverable only by the
    // client's `RequestIdr`. `reap_finished_capture` only reaps runs that
    // already finished, so the signalled-but-alive run is joined here
    // instead. This is safe and bounded: the join runs under the connection
    // mutex (as a `TEARDOWN`'s join does), the capture and audio threads
    // take no lock the connection mutex is ordered before, and the run was
    // already told to stop, so the join waits only for its unwind — bounded
    // by the capture loop's next-frame deadline.
    if connection.capture_thread.is_some() && connection.stop_capture.load(Ordering::SeqCst) {
        tracing::debug!("a signalled capture run is still unwinding; joining it before PLAY");
        connection.stop_capture();
    }
    if connection.capture_thread.is_none() {
        match start_pipeline(connection, &active, spawn) {
            Ok(()) => {}
            Err(StartError::NoVideoSocket) => {
                return wrap(Response::new(500, "Internal Server Error"));
            }
            Err(StartError::Spawn(error)) => {
                // #96: never tell the client playback started when there is no
                // capture loop. The panel gets a terminal error event instead.
                tracing::warn!(%error, "capture thread could not be spawned");
                connection.hub.emit(&IpcEvent::session_phase(
                    &active.output,
                    phase::ERROR,
                    Some(format!("capture thread could not be spawned: {error}")),
                ));
                return wrap(Response::new(500, "Internal Server Error"));
            }
        }
    }
    connection.sessions.mark_played();
    let mut response = Response::ok();
    response.headers.insert("Session", "1");
    wrap(response)
}

/// Capture the headless output, encode it, and send RTP until stopped.
///
/// The frame hand-off is a bounded channel: when the encoder is behind, the
/// capture drops the frame instead of growing a queue (§2.4). The encoder
/// thread owns the pacer and the UDP socket so capture never blocks on the
/// network.
fn capture_loop(pipeline: Pipeline) {
    // Audio must win when the machine is loaded: a late frame is invisible,
    // a late audio packet is a click.
    crate::priority::demote_current_thread("capture");
    if pipeline.width == 0 || pipeline.height == 0 || pipeline.fps == 0 {
        pipeline.hub.emit(&IpcEvent::session_phase(
            &pipeline.output,
            phase::ERROR,
            Some(String::from(
                "capture could not start: dimensions and framerate must be non-zero",
            )),
        ));
        return;
    }
    let mut capture = match WaylandShm::connect(&pipeline.output) {
        Ok(capture) => capture,
        Err(error) => {
            tracing::warn!(%error, "capture could not connect");
            pipeline.hub.emit(&IpcEvent::session_phase(
                &pipeline.output,
                phase::ERROR,
                Some(format!("capture could not start: {error}")),
            ));
            return;
        }
    };
    if let Err(error) = capture.start() {
        pipeline.hub.emit(&IpcEvent::session_phase(
            &pipeline.output,
            phase::ERROR,
            Some(format!("capture could not start: {error}")),
        ));
        return;
    }

    let (sender, receiver) = sync_channel::<CapturedFrame>(FRAME_QUEUE);
    // Frame buffers travel to the encoder with the pixels and come back empty,
    // so a steady stream reuses a couple of buffers instead of allocating and
    // copying a full frame every 16 ms.
    let (recycle_sender, recycle_receiver) = sync_channel::<Vec<u8>>(FRAME_QUEUE + 1);
    let encoder_pipeline = pipeline.clone();
    let watchdog = EncodeWatchdog::shared();
    let encode_watchdog = Arc::clone(&watchdog);
    let encoder_thread = thread::Builder::new()
        .name(String::from("osc-encode"))
        .spawn(move || encode_loop(encoder_pipeline, receiver, recycle_sender, encode_watchdog));
    // The watchdog joins after the encoder thread: it exits once the
    // encoder child is reaped, the start attempt fails, or the stop flag
    // flips, so this join stays bounded by its poll interval.
    let watchdog_thread = spawn_encoder_watchdog(Arc::clone(&watchdog), Arc::clone(&pipeline.stop));

    let mut dropped: u64 = 0;
    // The compositor stamps every completed copy with the present time of the
    // frame it copied. A copy that finishes between presents returns the frame
    // we already have; encoding it again would put two frames on the wire with
    // the same RTP timestamp, and Moonlight's depacketiser reads the repeat as
    // a retransmission and drops it — with enough duplicates the client waits
    // forever for a frame it can start on and shows a black screen. When the
    // encoder got fast enough to outrun the compositor, this is exactly what
    // happened. Wait for the next present instead of re-encoding.
    let frame_interval = Duration::from_nanos(1_000_000_000 / u64::from(pipeline.fps.max(1)));
    let mut last_present = Duration::ZERO;
    let mut stale: u32 = 0;
    while !pipeline.stop.load(Ordering::SeqCst) {
        // Reclaim what the encoder has finished with before capturing again.
        for buffer in recycle_receiver.try_iter() {
            capture.recycle_frame_data(buffer);
        }
        match capture.next_frame() {
            Ok(Some(meta)) => {
                // Capture-side progress, for the encode watchdog: a frame the
                // encoder never accepted (dropped) still proves the capture
                // is alive.
                watchdog.note_captured(Instant::now());
                if meta.captured_at <= last_present && stale < 2 * pipeline.fps.max(1) {
                    // Hand the buffer straight back so the next copy reuses it
                    // rather than growing a fresh one, then sleep until the
                    // present that should follow the one we already have.
                    stale += 1;
                    let data = capture.take_frame_data();
                    capture.recycle_frame_data(data);
                    let due = last_present + frame_interval;
                    let nap = due
                        .saturating_sub(monotonic_now())
                        .min(frame_interval)
                        .max(Duration::from_millis(1));
                    thread::sleep(nap);
                    continue;
                }
                if meta.captured_at > last_present {
                    stale = 0;
                }
                // A compositor that never advanced its timestamps would
                // freeze the stream here, so after a second of unchanged
                // stamps send the frame anyway: a dropped duplicate costs
                // nothing, a frozen stream does. The duplicate is stamped one
                // frame interval after the last present — reusing its older
                // capture time would rewind the RTP timestamp, and
                // Moonlight's depacketiser reads a regression as a
                // retransmission and drops it.
                let captured_at = present_stamp(meta.captured_at, last_present, frame_interval);
                last_present = captured_at;
                let frame = CapturedFrame {
                    captured_at,
                    data: capture.take_frame_data(),
                };
                match sender.try_send(frame) {
                    Ok(()) => {}
                    Err(TrySendError::Full(frame)) => {
                        // The encoder is behind: drop the frame but keep its
                        // buffer for the next read, and count the drop.
                        capture.recycle_frame_data(frame.data);
                        dropped = dropped.wrapping_add(1);
                        if dropped % u64::from(pipeline.fps.max(1)) == 0 {
                            tracing::debug!(
                                module = "capture",
                                dropped,
                                "encoder is behind; dropped frames"
                            );
                        }
                    }
                    Err(TrySendError::Disconnected(_)) => break,
                }
            }
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(%error, "capture ended");
                pipeline.hub.emit(&IpcEvent::session_phase(
                    &pipeline.output,
                    phase::ERROR,
                    Some(format!("capture ended: {error}")),
                ));
                break;
            }
        }
    }
    drop(sender);
    if let Ok(thread) = encoder_thread {
        let _ = thread.join();
    }
    // The watchdog exits once the encoder child is reaped, so this join is
    // bounded by its poll interval.
    if let Ok(thread) = watchdog_thread {
        let _ = thread.join();
    }
    let _ = capture.stop();
    pipeline.hub.emit(&IpcEvent::session_phase(
        &pipeline.output,
        phase::DISCONNECTED,
        Some(String::from("capture stopped")),
    ));
}

/// Encode frames from `receiver`, packetise them, and pace them onto the wire.
///
/// `watchdog` is the shared progress tracker the encode watchdog decides on:
/// it records the running child and every emitted access unit, and is
/// cleared when the child is reaped so the watchdog stands down.
fn encode_loop(
    pipeline: Pipeline,
    receiver: std::sync::mpsc::Receiver<CapturedFrame>,
    recycle: SyncSender<Vec<u8>>,
    watchdog: Arc<EncodeWatchdog>,
) {
    // The video encoder shares the CPU with the audio path; let audio preempt
    // it. The `ffmpeg` child is demoted too, after it starts.
    crate::priority::demote_current_thread("encode");
    // NV12 halves what crosses the pipe, but converting it costs CPU on every
    // frame. At 1080p that trade is still a win; above 1080p the conversion was
    // measured at 3.9 ms per frame and does not leave room for 1440p60, so feed
    // BGRA and let VAAPI's video processor do the colour conversion instead.
    let pixel_format = if pipeline.width * pipeline.height <= 1920 * 1080
        && pipeline.width % 2 == 0
        && pipeline.height % 2 == 0
    {
        PixelFormat::Nv12
    } else {
        PixelFormat::Bgra
    };
    let config = EncoderConfig {
        width: pipeline.width,
        height: pipeline.height,
        fps: pipeline.fps,
        bitrate_kbps: pipeline.bitrate_kbps,
        gop_frames: u16::try_from(pipeline.fps).unwrap_or(60),
        vaapi_device: default_vaapi_device(),
        pixel_format,
        codec: pipeline.codec,
        preset: gs_encode::QualityPreset::LowLatency,
    };
    let mut encoder = FfmpegChild::new();
    if let Err(error) = encoder.start(&config) {
        // No child will ever exist for the watchdog to watch; tell it so
        // its wait-for-start phase ends instead of parking the capture
        // thread's join on a run that is already over.
        watchdog.note_start_failed();
        pipeline.hub.emit(&IpcEvent::session_phase(
            &pipeline.output,
            phase::ERROR,
            Some(format!("encoder could not start: {error}")),
        ));
        return;
    }
    if let Some(pid) = encoder.pid() {
        crate::priority::demote_process(pid, "video encoder");
        // The watchdog may now watch the child; it stands down again when
        // `clear_child` marks the child reaped.
        watchdog.note_child(pid);
    }
    // Wait briefly for the client's first media ping so the opening IDR
    // (which carries SPS/PPS) is not sent before we know where to send it.
    let deadline = Instant::now() + Duration::from_secs(1);
    while client_addr(&pipeline.client).is_none()
        && !pipeline.stop.load(Ordering::SeqCst)
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(10));
    }
    let mut output = EncoderOutput {
        pipeline: &pipeline,
        // A CBR encoder produces a whole GOP's worth of bits as one IDR burst
        // (0.5 MB at 20 Mbps with a 60-frame GOP). A bucket smaller than the
        // frame trickles the keyframe out, starving the client's decoder. One
        // second of bitrate lets the keyframe leave at link rate; 300 ms keeps
        // audio from waiting behind a large keyframe while still fitting the
        // usual IDR, and the encoder's CBR still bounds the average.
        pacer: Pacer::new(config.bitrate_kbps, 300, Duration::ZERO),
        packetizer: VideoPacketizer::new(VIDEO_SSRC, pipeline.mtu),
        start: Instant::now(),
        // Moonlight's video depacketizer starts at frame 1 and rejects frame 0.
        frame_index: 1,
        timestamps: TimestampTracker::default(),
        pending: std::collections::VecDeque::new(),
        last_captured_at: Duration::ZERO,
    };
    let mut failed = false;
    let mut converted = Vec::new();
    while let Ok(frame) = receiver.recv() {
        if pipeline.stop.load(Ordering::SeqCst) {
            break;
        }
        let captured_at = frame.captured_at;
        let payload = if pixel_format == PixelFormat::Nv12 {
            converted.resize(config.frame_bytes(), 0);
            match bgra_to_nv12(
                &frame.data,
                pipeline.width as usize,
                pipeline.height as usize,
                &mut converted,
            ) {
                Ok(()) => converted.as_slice(),
                Err(error) => {
                    let _ = recycle.try_send(frame.data);
                    emit_encoder_error(&pipeline, &gs_encode::EncodeError::Color(error));
                    failed = true;
                    break;
                }
            }
        } else {
            frame.data.as_slice()
        };
        if let Err(error) = encoder.write_frame(payload) {
            let _ = recycle.try_send(frame.data);
            emit_encoder_error(&pipeline, &error);
            failed = true;
            break;
        }
        // The encoder copied the pixels into its pipe, so the capture thread
        // can refill this buffer while the access unit is packetised.
        let _ = recycle.try_send(frame.data);
        output.pending.push_back(captured_at);
        // The encoder holds a frame or two before emitting an access unit, so
        // blocking here after every write would deadlock: nothing is ready
        // yet, and the encoder waits for more input. Drain whatever is ready
        // and keep feeding it instead.
        loop {
            match encoder.try_next_access_unit() {
                Ok(Some(nal)) => {
                    watchdog.note_access_unit(Instant::now());
                    output.send(&nal);
                }
                Ok(None) => break,
                Err(error) => {
                    emit_encoder_error(&pipeline, &error);
                    failed = true;
                    break;
                }
            }
        }
        if failed {
            break;
        }
    }
    if !failed {
        // End of input: close stdin so the encoder flushes, then take the
        // tail. The drain is bounded: a wedged-but-alive encoder never
        // reaches stdout EOF, and an unbounded `recv` here would block the
        // capture thread's join and every teardown path behind it (they hold
        // the shared connection mutex). A timeout is an encoder failure, and
        // `stop` below reaps the child within its own bounded grace.
        watchdog.note_input_closed();
        encoder.close_input();
        loop {
            match encoder.next_access_unit_timeout(ENCODER_DRAIN_TIMEOUT) {
                Ok(Some(nal)) => {
                    watchdog.note_access_unit(Instant::now());
                    output.send(&nal);
                }
                Ok(None) => break,
                Err(error) => {
                    emit_encoder_error(&pipeline, &error);
                    break;
                }
            }
        }
    }
    let _ = encoder.stop();
    // The child is reaped; the watchdog exits on its next poll.
    watchdog.clear_child();
}

fn emit_encoder_error(pipeline: &Pipeline, error: &gs_encode::EncodeError) {
    pipeline.hub.emit(&IpcEvent::session_phase(
        &pipeline.output,
        phase::ERROR,
        Some(format!("encoder stopped: {error}")),
    ));
}

/// Packetise and pace encoded access units onto the video RTP socket.
struct EncoderOutput<'a> {
    pipeline: &'a Pipeline,
    pacer: Pacer,
    packetizer: VideoPacketizer,
    start: Instant,
    frame_index: u32,
    timestamps: TimestampTracker,
    /// Capture time of each frame written but not yet turned into an access
    /// unit, so a buffered unit is stamped with the frame that produced it.
    pending: std::collections::VecDeque<Duration>,
    /// Capture time of the last frame that produced an access unit, used for
    /// the tail flushed after end of input.
    last_captured_at: Duration,
}

impl EncoderOutput<'_> {
    fn send(&mut self, nal: &[u8]) {
        // Drop VAAPI's CBR filler NALs. They precede the parameter sets in an
        // IDR access unit, and Moonlight treats a leading filler NAL as picture
        // data: the decode unit then starts without SPS/PPS and the client
        // asks for a new IDR. Sunshine never sends filler data either.
        let stripped = strip_filler_nals(nal, self.pipeline.codec);
        let nal = stripped.as_slice();
        let captured_at = match self.pending.pop_front() {
            Some(captured_at) => {
                self.last_captured_at = captured_at;
                captured_at
            }
            None => self.last_captured_at,
        };
        // Stamp at capture: the timestamp comes from the frame that produced
        // this access unit, not from when it was read.
        let timestamp = timestamp_90k(captured_at.saturating_sub(self.pipeline.session_start));
        if self.timestamps.observe(timestamp) == TimestampOrder::Regressed {
            tracing::warn!(
                module = "encode",
                timestamp,
                regressions = self.timestamps.regressions(),
                "non-monotonic RTP timestamp"
            );
        }
        let keyframe = contains_idr(nal, self.pipeline.codec);
        let max_payload = self.packetizer.max_payload().max(1);
        let total_payload = nal.len() + gs_stream::rtp::VIDEO_FRAME_HEADER_LEN;
        let last_payload_len = (total_payload - 1) % max_payload + 1;
        let mut payload = Vec::with_capacity(gs_stream::rtp::VIDEO_FRAME_HEADER_LEN + nal.len());
        video_frame_header(
            &mut payload,
            keyframe,
            0,
            u16::try_from(last_payload_len).unwrap_or(0),
        );
        payload.extend_from_slice(nal);
        let packets = self.packetizer.packetize(
            EncodedFrame {
                frame_index: self.frame_index,
                data: &payload,
                is_keyframe: keyframe,
            },
            timestamp,
        );
        if self.frame_index % 60 == 0 {
            tracing::debug!(
                frame = self.frame_index,
                timestamp,
                client = ?client_addr(&self.pipeline.client),
                packets = packets.len(),
                "video RTP"
            );
        }
        self.frame_index = self.frame_index.wrapping_add(1);
        for packet in packets {
            let delay = self.pacer.delay_for(packet.len(), self.start.elapsed());
            if !delay.is_zero() {
                thread::sleep(delay);
            }
            if let Some(client) = client_addr(&self.pipeline.client)
                && let Err(error) = self.pipeline.video.send_to(&packet, client)
            {
                tracing::warn!(%error, "video RTP send failed");
            }
        }
    }
}

/// The capture stamp an outgoing frame is sent with.
///
/// A frame the compositor presented again is stamped one frame interval
/// after the last present instead of with its (older) capture time, so the
/// escape hatch that sends such a duplicate keeps the 90k RTP timestamps
/// monotonic.
fn present_stamp(
    captured_at: Duration,
    last_present: Duration,
    frame_interval: Duration,
) -> Duration {
    if captured_at > last_present {
        captured_at
    } else {
        last_present + frame_interval
    }
}

/// CLOCK_MONOTONIC, the clock `wlr-screencopy` timestamps frames with.
fn monotonic_now() -> Duration {
    nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC)
        .map(|time| Duration::new(time.tv_sec() as u64, time.tv_nsec() as u32))
        .unwrap_or_default()
}

fn spawn_audio(pipeline: AudioPipeline) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name(String::from("osc-audio"))
        .spawn(move || audio_loop(pipeline))
}

/// Capture the stream's own sink, encode Opus, and send RTP audio.
///
/// The stream plays into a dedicated PipeWire sink (`Omascreencast Audio
/// Sink`) that becomes the default for the session, so the host's speakers
/// stay quiet without muting the user's real sink, and everything the desktop
/// plays is captured from its monitor. The previous default sink is restored
/// when the session ends.
fn audio_loop(pipeline: AudioPipeline) {
    use nix::poll::{PollFd, PollFlags, poll};

    // Ask for the highest scheduling class this user is allowed. Even when
    // refused, the video threads are demoted, so audio still runs first.
    crate::priority::request_audio_priority("audio");

    let sink = AudioSink::create();
    let monitor = sink.monitor();

    let mut child = match spawn_audio_child(&monitor, pipeline.packet_ms) {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(%error, "audio capture could not start");
            emit_audio_failure(&pipeline, format!("audio capture failed to start: {error}"));
            return;
        }
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };
    let mut reader = stdout;
    let mut demuxer = OggOpusDemuxer::new();
    let mut packetizer = AudioPacketizer::new(AUDIO_SSRC);
    let mut next_timestamp: Option<Duration> = None;
    let mut chunk = [0u8; 256];

    while !pipeline.stop.load(Ordering::SeqCst) {
        let mut descriptors = [PollFd::new(reader.as_fd(), PollFlags::POLLIN)];
        match poll(&mut descriptors, 50u16) {
            Ok(0) => continue, // no audio for 50 ms: re-check the stop flag
            Ok(_) => {}
            Err(_) => break,
        }
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => demuxer.push(&chunk[..count]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
        while let Some(packet) = demuxer.next_packet() {
            // Anchor the first packet near its capture time, then advance by
            // the fixed frame duration: a counter cannot jitter the way
            // read-time stamps would. The exact offset is M5-T4's job.
            let timestamp = *next_timestamp.get_or_insert_with(|| {
                monotonic_now()
                    .saturating_sub(pipeline.session_start)
                    .saturating_sub(Duration::from_millis(pipeline.packet_ms))
            });
            next_timestamp = Some(timestamp + Duration::from_millis(pipeline.packet_ms));
            // The IV is derived from the sequence number, so encrypt before
            // `packetize` advances it.
            let payload = match pipeline.encryption.as_ref() {
                Some(encryption) => match encryption.encrypt(&packet, packetizer.sequence()) {
                    Some(ciphertext) => ciphertext,
                    None => {
                        tracing::warn!("audio packet encryption failed");
                        continue;
                    }
                },
                None => packet,
            };
            let rtp = packetizer.packetize(&payload, timestamp_48k(timestamp));
            if let Some(client) = client_addr(&pipeline.client)
                && let Err(error) = pipeline.socket.send_to(&rtp, client)
            {
                tracing::warn!(%error, "audio RTP send failed");
            }
        }
    }

    let _ = child.kill();
    let _ = child.wait();
}

/// Report an audio failure the way video failures are reported: a terminal
/// phase event with the reason, so an audio path that never started is
/// visible in the panel instead of a stream that just has no sound.
/// Non-fatal: video keeps streaming.
fn emit_audio_failure(pipeline: &AudioPipeline, detail: String) {
    pipeline.hub.emit(&IpcEvent::session_phase(
        &pipeline.output,
        phase::ERROR,
        Some(detail),
    ));
}

/// The monitor source of the default sink, used when the dedicated sink cannot
/// be created.
fn default_monitor() -> String {
    let sink = std::process::Command::new("pactl")
        .args(["get-default-sink"])
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    match sink {
        Some(sink) => format!("{sink}.monitor"),
        None => String::from("default"),
    }
}

/// Spawn the PCM-to-Opus-to-Ogg child.
///
/// `packet_ms` is the Opus frame duration the client's decoder expects (from
/// `x-nv-aqos.packetDuration`): libopus refuses to decode a packet longer than
/// the output buffer the client configured, so the encoder must not exceed it.
fn spawn_audio_child(monitor: &str, packet_ms: u64) -> io::Result<std::process::Child> {
    std::process::Command::new("ffmpeg")
        .args(audio_child_args(monitor, packet_ms))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .spawn()
}

/// Build the `ffmpeg` argument list that captures and encodes one sink.
///
/// The defaults are tuned for a live stream rather than a file:
///
/// - `-vbr off` makes every Opus frame the same size. Moonlight reassembles
///   audio into fixed-size FEC shards and drops a packet whose size differs
///   from the rest of its block ("Audio block size mismatch"), which is an
///   audible click. CBR also keeps AES-CBC padding constant.
/// - `-flush_packets 1` writes each Ogg page to the pipe immediately. Without
///   it libavformat buffers 32 KB (seconds of audio) and the client receives
///   it in bursts that overflow its 150 ms queue.
/// - `-fragment_size` keeps the PulseAudio capture buffer small, so a fresh
///   sample reaches the encoder in milliseconds.
/// - `-use_wallclock_as_timestamps 1` stamps each captured fragment with the
///   wall clock, and `aresample=async=1` stretches the sample clock onto that
///   timebase. A null sink's graph clock lags a loaded machine by a fraction
///   of a percent, and Opus would then produce slightly less than one frame
///   per five milliseconds while the RTP timestamps still advance at a full
///   48 kHz. The client drains its small queue and underruns; async resampling
///   keeps the delivered sample rate equal to real time.
/// - `-application lowdelay` selects the low-delay CELT mode.
fn audio_child_args(monitor: &str, packet_ms: u64) -> Vec<String> {
    vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostdin".into(),
        "-fragment_size".into(),
        "1024".into(),
        "-use_wallclock_as_timestamps".into(),
        "1".into(),
        "-f".into(),
        "pulse".into(),
        "-i".into(),
        monitor.into(),
        "-af".into(),
        "aresample=async=1:first_pts=0".into(),
        "-ac".into(),
        "2".into(),
        "-ar".into(),
        "48000".into(),
        "-c:a".into(),
        "libopus".into(),
        "-b:a".into(),
        "128k".into(),
        "-application".into(),
        "lowdelay".into(),
        "-compression_level".into(),
        "5".into(),
        "-vbr".into(),
        "off".into(),
        "-frame_duration".into(),
        packet_ms.to_string(),
        "-page_duration".into(),
        (packet_ms * 1000).to_string(),
        "-flush_packets".into(),
        "1".into(),
        "-f".into(),
        "ogg".into(),
        "-".into(),
    ]
}

/// A PipeWire null sink owned by one stream session.
///
/// Created through `pw-cli` rather than `pactl load-module` because the pulse
/// module argument parser stops the description at the first space, which
/// would leave the sink called just "Omascreencast". Removed on drop, before
/// which the previous default sink is restored so the user's audio goes back
/// where it was.
struct AudioSink {
    /// PipeWire global id of the sink node, absent if creation failed.
    node_id: Option<u64>,
    /// The default sink to restore on drop.
    previous: Option<String>,
}

impl AudioSink {
    fn create() -> Self {
        // A sink left behind by a killed daemon is still the default and would
        // be re-captured by mistake; remove it first.
        if let Some(id) = find_sink_node(AUDIO_SINK_NAME) {
            let _ = run_quiet("pw-cli", &["destroy", &id.to_string()]);
        }
        let previous =
            command_stdout("pactl", &["get-default-sink"]).filter(|name| name != AUDIO_SINK_NAME);
        let properties = format!(
            "factory.name=support.null-audio-sink node.name={AUDIO_SINK_NAME} \
             node.description=\"{AUDIO_SINK_DESCRIPTION}\" media.class=Audio/Sink \
             object.linger=true audio.position=[ FL FR ]"
        );
        let created = run_quiet("pw-cli", &["create-node", "adapter", &properties]);
        let node_id = if created {
            find_sink_node(AUDIO_SINK_NAME)
        } else {
            None
        };
        if node_id.is_some() {
            let _ = run_quiet("pactl", &["set-default-sink", AUDIO_SINK_NAME]);
            move_streams_to(AUDIO_SINK_NAME);
        }
        Self { node_id, previous }
    }

    /// The monitor source to capture.
    fn monitor(&self) -> String {
        if self.node_id.is_some() {
            format!("{AUDIO_SINK_NAME}.monitor")
        } else {
            default_monitor()
        }
    }
}

impl Drop for AudioSink {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            let _ = run_quiet("pactl", &["set-default-sink", &previous]);
        }
        if let Some(id) = self.node_id.take() {
            // Removing the sink moves its streams to the restored default.
            let _ = run_quiet("pw-cli", &["destroy", &id.to_string()]);
        }
    }
}

/// Move every existing playback stream onto `sink`.
///
/// A new default only affects streams started afterwards; anything already
/// playing would stay on the hardware sink and be missing from the stream.
fn move_streams_to(sink: &str) {
    let Some(list) = command_stdout("pactl", &["list", "short", "sink-inputs"]) else {
        return;
    };
    for line in list.lines() {
        if let Some(id) = line.split_whitespace().next() {
            let _ = run_quiet("pactl", &["move-sink-input", id, sink]);
        }
    }
}

/// Run a command and return its trimmed stdout when it succeeds.
fn command_stdout(program: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Run a command for its exit status, discarding its output.
fn run_quiet(program: &str, args: &[&str]) -> bool {
    std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The PipeWire global id of the node with this `node.name`.
fn find_sink_node(name: &str) -> Option<u64> {
    let output = std::process::Command::new("pw-dump").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let objects: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    for object in objects.as_array()? {
        let Some(properties) = object.get("info").and_then(|info| info.get("props")) else {
            continue;
        };
        if properties.get("node.name").and_then(|value| value.as_str()) == Some(name) {
            return object.get("id").and_then(serde_json::Value::as_u64);
        }
    }
    None
}

/// Extract the client RTP port from a `Transport` header.
///
/// Returns the raw `client_port=` value unchanged when present so the response
/// can echo it; a client that sends none gets a transport without one, which is
/// still a valid `SETUP` reply.
fn parse_client_port(transport: Option<&str>) -> Option<String> {
    let transport = transport?;
    transport
        .split(';')
        .find_map(|part| part.trim().strip_prefix("client_port="))
        .map(|value| value.trim().to_owned())
}

/// The RTP half of a `client_port=NNNN-NNNN` pair.
fn parse_rtp_port(client_port: &str) -> Option<u16> {
    client_port.split('-').next()?.trim().parse().ok()
}

/// The client's `x-nv-video[0].packetSize` from the SETUP body, if sent.
fn parse_packet_size(body: &[u8]) -> Option<usize> {
    let text = std::str::from_utf8(body).ok()?;
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("a=").unwrap_or(line);
        if let Some(value) = line.strip_prefix("x-nv-video[0].packetSize:") {
            return value.trim().parse().ok();
        }
    }
    None
}

/// The client's `x-nv-vqos[0].bitStreamFormat` from the ANNOUNCE SDP, if sent.
fn parse_bit_stream_format(body: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(body).ok()?;
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("a=").unwrap_or(line);
        if let Some(value) = line.strip_prefix("x-nv-vqos[0].bitStreamFormat:") {
            return value.trim().parse().ok();
        }
    }
    None
}

/// The client's `x-nv-aqos.packetDuration` from the ANNOUNCE SDP, if it is a
/// duration libopus can encode.
///
/// Moonlight sizes its Opus decoder buffer from this value, so a packet longer
/// than it is rejected with `OPUS_BUFFER_TOO_SMALL` and the client plays
/// nothing. Only known-good durations are accepted; a malformed or unsupported
/// value keeps the default.
fn parse_audio_packet_duration(body: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(body).ok()?;
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("a=").unwrap_or(line);
        if let Some(value) = line.strip_prefix("x-nv-aqos.packetDuration:") {
            let ms = value.trim().parse().ok()?;
            return SUPPORTED_AUDIO_FRAME_MS.contains(&ms).then_some(ms);
        }
    }
    None
}

/// The client's `x-nv-general.featureFlags` from the ANNOUNCE SDP.
///
/// The value is a decimal bit field; [`NVFF_AUDIO_ENCRYPTION`] says the client
/// will decrypt audio, so the host must encrypt it. A missing or malformed
/// value keeps the historical plaintext behaviour.
fn parse_feature_flags(body: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(body).ok()?;
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("a=").unwrap_or(line);
        if let Some(value) = line.strip_prefix("x-nv-general.featureFlags:") {
            return value.trim().parse().ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::{OutputError, OutputManager};
    use gs_http::SessionController;
    use gs_proto::StreamMode;
    use gs_proto::dto::LaunchParams;
    use std::sync::Mutex;

    #[derive(Debug, Default)]
    struct CountingOutputs {
        created: Mutex<u32>,
    }

    impl OutputManager for CountingOutputs {
        fn create_headless(&self, _mode: StreamMode) -> Result<String, OutputError> {
            let mut created = self.created.lock().unwrap();
            *created += 1;
            Ok(format!("HEADLESS-{created}"))
        }

        fn remove_output(&self, _name: &str) -> Result<(), OutputError> {
            Ok(())
        }

        fn list_outputs(&self) -> Result<Vec<String>, OutputError> {
            Ok(Vec::new())
        }
    }

    fn connection() -> (Arc<SessionManager>, Connection) {
        let sessions = Arc::new(SessionManager::with_outputs(
            Arc::new(CountingOutputs::default()),
            IpcHub::new(),
        ));
        let connection = Connection::new(sessions.clone(), IpcHub::new());
        (sessions, connection)
    }

    fn params() -> LaunchParams {
        LaunchParams::from_pairs([("mode", "1280x720x30")])
    }

    #[test]
    fn options_lists_the_supported_methods() {
        let (_sessions, mut connection) = connection();
        let request = gs_rtsp::Request::new(Method::Options, "*");
        let response = handle_request(&mut connection, &request);
        assert_eq!(response.status, 200);
        let public = response.headers.get("public").unwrap();
        assert!(public.contains("DESCRIBE"));
        assert!(public.contains("PLAY"));
    }

    /// A helper that serves one request and returns the response text.
    fn serve_one(shared: &Arc<Mutex<Connection>>, request: &[u8], peer: SocketAddr) -> String {
        let mut stream = MemoryStream::new(request);
        serve_stream(
            &mut stream,
            shared,
            Arc::new(AtomicBool::new(false)),
            Some(peer),
            Ipv4Addr::new(127, 0, 0, 2),
            RTSP_IDLE_TIMEOUT,
            RTSP_TOTAL_TIMEOUT,
        );
        String::from_utf8(stream.output).unwrap()
    }

    #[test]
    fn the_recorded_owner_owns_the_rtsp_plane() {
        // The session's owner is the HTTPS peer that launched it, recorded on
        // `/launch`. The RTSP plane must pin the stream to that host and
        // refuse every other one before any state mutation: an unpaired host
        // that polls the port first must not win the pin from the real
        // client.
        let owner = Ipv4Addr::new(192, 168, 1, 40);
        let (sessions, connection) = connection();
        sessions.launch(&params(), Some(IpAddr::V4(owner))).unwrap();
        let shared = Arc::new(Mutex::new(connection));
        let setup = b"SETUP rtsp://host/streamid=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP/UDP;unicast;client_port=5000-5001\r\n\r\n";

        // A foreign host polling first: refused 404, nothing pinned, no
        // media address adopted.
        let response = serve_one(
            &shared,
            setup,
            SocketAddr::from((Ipv4Addr::new(10, 9, 9, 9), 40001)),
        );
        assert!(response.starts_with("RTSP/1.0 404"), "{response}");
        let state = shared.lock().unwrap();
        assert_eq!(
            state.client_ip, None,
            "a foreign first request must not pin the session"
        );
        assert_eq!(state.pinned_session, None);
        assert_eq!(state.client_video_addr, None);
        drop(state);

        // The launcher itself, from any source port, is answered: DESCRIBE
        // exposes the SDP only to the owner, and the owner's SETUP is
        // honoured and pins the session.
        let describe = b"DESCRIBE rtsp://host RTSP/1.0\r\nCSeq: 2\r\n\r\n";
        let response = serve_one(&shared, describe, SocketAddr::from((owner, 40000)));
        assert!(response.starts_with("RTSP/1.0 200"), "{response}");
        let response = serve_one(&shared, setup, SocketAddr::from((owner, 40000)));
        assert!(response.starts_with("RTSP/1.0 200"), "{response}");
        let state = shared.lock().unwrap();
        assert_eq!(state.client_ip, Some(owner));
        assert_eq!(
            state.client_video_addr,
            Some(SocketAddr::from((owner, 5000)))
        );
        drop(state);

        // The same foreign host still gets nothing, and cannot re-pin: the
        // owner's pin and media address survive.
        for request in [
            describe.as_slice(),
            b"ANNOUNCE rtsp://host RTSP/1.0\r\nCSeq: 3\r\n\r\n",
            setup.as_slice(),
        ] {
            let response = serve_one(
                &shared,
                request,
                SocketAddr::from((Ipv4Addr::new(10, 9, 9, 9), 40001)),
            );
            assert!(response.starts_with("RTSP/1.0 404"), "{response}");
        }
        let state = shared.lock().unwrap();
        assert_eq!(state.client_ip, Some(owner));
        assert_eq!(
            state.client_video_addr,
            Some(SocketAddr::from((owner, 5000))),
            "a foreign SETUP must not hijack the media address"
        );
        drop(state);

        // A foreign TEARDOWN cannot cancel the session.
        let teardown = b"TEARDOWN rtsp://host RTSP/1.0\r\nCSeq: 4\r\n\r\n";
        let response = serve_one(
            &shared,
            teardown,
            SocketAddr::from((Ipv4Addr::new(10, 9, 9, 9), 40001)),
        );
        assert!(response.starts_with("RTSP/1.0 404"), "{response}");
        assert!(sessions.is_streaming());

        // The owner tears it down from another source port.
        let response = serve_one(&shared, teardown, SocketAddr::from((owner, 55555)));
        assert!(response.starts_with("RTSP/1.0 200"), "{response}");
        assert!(!sessions.is_streaming());
    }

    #[test]
    fn after_a_disconnect_only_the_recorded_owner_may_repin() {
        // The reconnect-grace release clears the pin while the session lives
        // on for the grace window. With a recorded owner, re-pinning inside
        // that window is reserved to the owner from any source port — the
        // first-come adoption the legacy pin allowed is gone.
        let owner = Ipv4Addr::new(192, 168, 1, 40);
        let (sessions, connection) = connection();
        sessions.launch(&params(), Some(IpAddr::V4(owner))).unwrap();
        let shared = Arc::new(Mutex::new(connection));
        let setup = b"SETUP rtsp://host/streamid=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP/UDP;unicast;client_port=5000-5001\r\n\r\n";
        let response = serve_one(&shared, setup, SocketAddr::from((owner, 40000)));
        assert!(response.starts_with("RTSP/1.0 200"), "{response}");

        // The owner's ENet disconnect marks the reconnect window and
        // releases the pin.
        handle_control_disconnect(&sessions, &shared);
        assert!(sessions.is_disconnected());
        assert_eq!(shared.lock().unwrap().client_ip, None);

        // A foreign host inside the window cannot adopt the pin.
        let response = serve_one(
            &shared,
            setup,
            SocketAddr::from((Ipv4Addr::new(10, 9, 9, 9), 40001)),
        );
        assert!(response.starts_with("RTSP/1.0 404"), "{response}");
        assert_eq!(
            shared.lock().unwrap().client_ip,
            None,
            "a foreign SETUP must not pin a session that has an owner"
        );

        // The owner reconnects from another source port and re-pins.
        let response = serve_one(&shared, setup, SocketAddr::from((owner, 55555)));
        assert!(response.starts_with("RTSP/1.0 200"), "{response}");
        let state = shared.lock().unwrap();
        assert_eq!(state.client_ip, Some(owner));
        assert_eq!(
            state.client_video_addr,
            Some(SocketAddr::from((owner, 5000)))
        );
    }

    #[test]
    fn describe_without_a_session_is_404() {
        let (_sessions, mut connection) = connection();
        let request = gs_rtsp::Request::new(Method::Describe, "rtsp://host");
        let response = handle_request(&mut connection, &request);
        assert_eq!(response.status, 404);
    }

    #[test]
    fn describe_returns_the_committed_sdp() {
        let (sessions, mut connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let request = gs_rtsp::Request::new(Method::Describe, "rtsp://host");
        let response = handle_request(&mut connection, &request);
        assert_eq!(response.status, 200);
        let body = String::from_utf8(response.body).unwrap();
        assert!(body.contains("m=video 0 RTP/AVP 96"));
        assert!(body.contains("a=x-omascreencast-mode:1280x720x30"));
    }

    #[test]
    fn setup_binds_a_udp_socket_and_reports_its_port() {
        let (sessions, mut connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let mut request = gs_rtsp::Request::new(Method::Setup, "rtsp://host/streamid=0");
        request
            .headers
            .insert("Transport", "RTP/AVP/UDP;unicast;client_port=5000-5001");
        let response = handle_request(&mut connection, &request);
        assert_eq!(response.status, 200);
        let transport = response.headers.get("transport").unwrap();
        assert!(transport.contains("client_port=5000-5001"));
        let port: u16 = transport
            .split("server_port=")
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert_ne!(port, 0);
        assert!(connection.video_socket.is_some());
    }

    #[test]
    fn play_starts_capture_and_teardown_stops_it() {
        let (sessions, mut connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let mut setup = gs_rtsp::Request::new(Method::Setup, "rtsp://host/streamid=0");
        setup
            .headers
            .insert("Transport", "RTP/AVP/UDP;unicast;client_port=5000-5001");
        assert_eq!(handle_request(&mut connection, &setup).status, 200);
        // The pin `serve_stream` records from the request peer: both the
        // `PLAY` and the `TEARDOWN` below come from the session's client,
        // which is the only peer the ownership gate lets through.
        connection.peer = Some(SocketAddr::from((Ipv4Addr::new(192, 168, 1, 40), 40000)));
        connection.client_ip = Some(Ipv4Addr::new(192, 168, 1, 40));
        let play = gs_rtsp::Request::new(Method::Play, "rtsp://host");
        let response = handle_request(&mut connection, &play);
        assert_eq!(response.status, 200);
        assert!(connection.capture_thread.is_some());

        let teardown = gs_rtsp::Request::new(Method::Teardown, "rtsp://host");
        let response = handle_request(&mut connection, &teardown);
        assert_eq!(response.status, 200);
        assert!(connection.capture_thread.is_none());
        // Teardown also cancels the session, freeing the slot.
        assert!(!sessions.is_streaming());
    }

    #[test]
    fn only_the_session_owner_may_drive_the_stream() {
        // The gate the `PLAY`/`TEARDOWN` arms share with the control
        // channel: the request peer must match the session's pinned client
        // host, which any source port of that host may present.
        let (_sessions, mut connection) = connection();
        let owner = Ipv4Addr::new(192, 168, 1, 40);
        connection.client_ip = Some(owner);
        connection.peer = Some(SocketAddr::from((owner, 40000)));
        assert!(request_is_owner(&connection));
        connection.peer = Some(SocketAddr::from((owner, 55555)));
        assert!(request_is_owner(&connection), "a reconnect keeps ownership");
        // A foreign host does not own the stream, and with no pin yet
        // (nothing was set up from anywhere) no peer does either.
        connection.peer = Some(SocketAddr::from((Ipv4Addr::new(10, 9, 9, 9), 40001)));
        assert!(!request_is_owner(&connection));
        connection.client_ip = None;
        assert!(!request_is_owner(&connection));
    }

    #[test]
    fn a_foreign_teardown_is_refused_and_the_owner_teardown_still_works() {
        let (sessions, connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let shared = Arc::new(Mutex::new(connection));
        let setup = b"SETUP rtsp://host/streamid=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP/UDP;unicast;client_port=5000-5001\r\n\r\n";
        serve_stream(
            &mut MemoryStream::new(setup),
            &shared,
            Arc::new(AtomicBool::new(false)),
            Some(SocketAddr::from((Ipv4Addr::new(192, 168, 1, 40), 40000))),
            Ipv4Addr::new(127, 0, 0, 2),
            RTSP_IDLE_TIMEOUT,
            RTSP_TOTAL_TIMEOUT,
        );

        // A foreign host with one TCP connection must not be able to kill
        // the live stream.
        let mut foreign =
            MemoryStream::new(b"TEARDOWN rtsp://host RTSP/1.0\r\nCSeq: 2\r\n\r\n".as_slice());
        serve_stream(
            &mut foreign,
            &shared,
            Arc::new(AtomicBool::new(false)),
            Some(SocketAddr::from((Ipv4Addr::new(10, 9, 9, 9), 40001))),
            Ipv4Addr::new(127, 0, 0, 2),
            RTSP_IDLE_TIMEOUT,
            RTSP_TOTAL_TIMEOUT,
        );
        let response = String::from_utf8(foreign.output).unwrap();
        assert!(response.starts_with("RTSP/1.0 404"), "{response}");
        assert!(
            sessions.is_streaming(),
            "a foreign TEARDOWN must not cancel the session"
        );
        assert_eq!(
            shared.lock().unwrap().client_ip,
            Some(Ipv4Addr::new(192, 168, 1, 40)),
            "a foreign TEARDOWN must not release the pin"
        );

        // The pinned client's own TEARDOWN (any source port) tears it down.
        let mut owner =
            MemoryStream::new(b"TEARDOWN rtsp://host RTSP/1.0\r\nCSeq: 2\r\n\r\n".as_slice());
        serve_stream(
            &mut owner,
            &shared,
            Arc::new(AtomicBool::new(false)),
            Some(SocketAddr::from((Ipv4Addr::new(192, 168, 1, 40), 55555))),
            Ipv4Addr::new(127, 0, 0, 2),
            RTSP_IDLE_TIMEOUT,
            RTSP_TOTAL_TIMEOUT,
        );
        let response = String::from_utf8(owner.output).unwrap();
        assert!(response.starts_with("RTSP/1.0 200"), "{response}");
        assert!(!sessions.is_streaming(), "the owner's TEARDOWN must cancel");
    }

    #[test]
    fn a_foreign_play_is_refused_without_starting_or_marking_the_stream() {
        let (sessions, mut connection) = connection();
        sessions.launch(&params(), None).unwrap();
        // The pin `serve_stream` records from the owner's SETUP.
        connection.client_ip = Some(Ipv4Addr::new(192, 168, 1, 40));
        connection.video_socket = Some(Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()));
        let play = gs_rtsp::Request::new(Method::Play, "rtsp://host");

        // A foreign PLAY must not refresh the played clock (a dead client's
        // session would otherwise never expire) nor start any pipeline for
        // the foreign peer.
        connection.peer = Some(SocketAddr::from((Ipv4Addr::new(10, 9, 9, 9), 40001)));
        let response = handle_request(&mut connection, &play);
        assert_eq!(response.status, 404);
        assert!(connection.capture_thread.is_none());
        assert!(!sessions.has_played());

        // The pinned client itself (any source port) still plays.
        connection.peer = Some(SocketAddr::from((Ipv4Addr::new(192, 168, 1, 40), 40000)));
        let response = play_with(&mut connection, |response| response, spawn_parked_run);
        assert_eq!(response.status, 200);
        assert!(sessions.has_played());
        // Join the parked run so the test leaves no thread behind.
        connection.reset();
    }

    #[test]
    fn play_reports_error_when_capture_thread_cannot_spawn() {
        let hub = IpcHub::new();
        let events = hub.subscribe();
        let sessions = Arc::new(SessionManager::with_outputs(
            Arc::new(CountingOutputs::default()),
            IpcHub::new(),
        ));
        sessions.launch(&params(), None).unwrap();
        let mut connection = Connection::new(sessions, hub);
        connection.video_socket = Some(Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()));

        let response = play_with(
            &mut connection,
            |response| response,
            |_| Err(io::Error::other("no threads")),
        );

        assert_eq!(response.status, 500);
        assert!(connection.capture_thread.is_none());
        match events.try_recv().unwrap() {
            IpcEvent::Phase {
                phase: event_phase,
                detail,
                ..
            } => {
                assert_eq!(event_phase, phase::ERROR);
                assert!(detail.unwrap().contains("no threads"));
            }
            other => panic!("unexpected IPC event: {other:?}"),
        }
        assert!(events.try_recv().is_err());
    }

    /// A capture spawner that stands in for a run which finishes at once: the
    /// compositor-error or cancelled-session shape the `PLAY` path must
    /// recover from.
    fn spawn_instant_run(pipeline: Pipeline) -> io::Result<JoinHandle<()>> {
        thread::Builder::new()
            .name(String::from("osc-capture-test"))
            .spawn(move || {
                let _ = pipeline;
            })
    }

    /// A capture spawner whose run stays alive until its stop flag flips, so
    /// a running pipeline can be told apart from a dead one.
    fn spawn_parked_run(pipeline: Pipeline) -> io::Result<JoinHandle<()>> {
        thread::Builder::new()
            .name(String::from("osc-capture-test"))
            .spawn(move || {
                while !pipeline.stop.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(5));
                }
            })
    }

    /// How many test runs have completed their unwind; lets a test prove a
    /// signalled run was joined, not abandoned.
    static UNWOUND_RUNS: AtomicUsize = AtomicUsize::new(0);

    /// A capture spawner whose run is slow to stop: once the flag flips it
    /// still takes an unwind moment to exit — the shape of a cancelled run
    /// mid-teardown when the next `PLAY` arrives.
    fn spawn_slow_unwind_run(pipeline: Pipeline) -> io::Result<JoinHandle<()>> {
        thread::Builder::new()
            .name(String::from("osc-capture-test"))
            .spawn(move || {
                while !pipeline.stop.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(5));
                }
                thread::sleep(Duration::from_millis(100));
                UNWOUND_RUNS.fetch_add(1, Ordering::SeqCst);
            })
    }

    #[test]
    fn play_after_a_finished_capture_reaps_the_dead_run_and_starts_a_new_one() {
        let (sessions, mut connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let mut setup = gs_rtsp::Request::new(Method::Setup, "rtsp://host/streamid=0");
        setup
            .headers
            .insert("Transport", "RTP/AVP/UDP;unicast;client_port=5000-5001");
        assert_eq!(handle_request(&mut connection, &setup).status, 200);

        let first = play_with(&mut connection, |response| response, spawn_instant_run);
        assert_eq!(first.status, 200);
        // The run ends on its own (a compositor error, or the session was
        // cancelled through /cancel or IPC, which never touch the
        // Connection): the slot stays filled but the thread is done.
        loop {
            if connection
                .capture_thread
                .as_ref()
                .is_some_and(JoinHandle::is_finished)
            {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        // What a finished run leaves behind: an address learned from its
        // pings, and the slot a naive PLAY would refuse to start.
        connection.client_video_addr =
            Some(SocketAddr::from((Ipv4Addr::new(198, 51, 100, 9), 5000)));

        let second = play_with(&mut connection, |response| response, spawn_parked_run);
        assert_eq!(second.status, 200);
        // The slot now holds a live run, not the finished one: a fresh
        // pipeline started instead of answering `200 OK` with nothing behind
        // it.
        assert!(
            !connection.capture_thread.as_ref().unwrap().is_finished(),
            "the dead run must be reaped, not answered with a black stream"
        );
        // The stale address is cleared, so the fresh run learns it from the
        // reconnecting client's pings instead.
        assert_eq!(connection.client_video_addr, None);
        // Join the fresh run so the test leaves no thread behind.
        connection.reset();
    }

    #[test]
    fn play_while_a_capture_is_running_keeps_it() {
        let (sessions, mut connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let mut setup = gs_rtsp::Request::new(Method::Setup, "rtsp://host/streamid=0");
        setup
            .headers
            .insert("Transport", "RTP/AVP/UDP;unicast;client_port=5000-5001");
        assert_eq!(handle_request(&mut connection, &setup).status, 200);
        assert_eq!(
            play_with(&mut connection, |response| response, spawn_parked_run).status,
            200
        );
        let stop_of_the_run = Arc::clone(&connection.stop_capture);
        assert_eq!(
            play_with(&mut connection, |response| response, spawn_parked_run).status,
            200
        );
        // A duplicate PLAY must not tear the live run down: the stop flag the
        // run holds is still the one the connection holds, and the learned
        // address is untouched.
        assert!(Arc::ptr_eq(&connection.stop_capture, &stop_of_the_run));
        assert!(!connection.capture_thread.as_ref().unwrap().is_finished());
        // Join the parked run so the test leaves no thread behind.
        connection.reset();
    }

    #[test]
    fn a_capture_that_cannot_start_reports_an_error_phase() {
        // #110: even when the thread itself spawns fine, a capture that
        // cannot start (invalid dimensions here) must surface a terminal
        // error event instead of leaving a phantom CASTING state.
        let hub = IpcHub::new();
        let events = hub.subscribe();
        let stop = Arc::new(AtomicBool::new(false));
        capture_loop(Pipeline {
            hub: Arc::new(hub),
            output: String::from("HEADLESS-1"),
            width: 0,
            height: 720,
            fps: 30,
            bitrate_kbps: gs_proto::BITRATE_1080P_KBPS,
            video: Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
            client: Arc::new(Mutex::new(None)),
            stop,
            mtu: RTP_MTU,
            codec: gs_encode::Codec::H264,
            session_start: Duration::ZERO,
        });
        match events.try_recv().unwrap() {
            IpcEvent::Phase {
                phase: event_phase,
                detail,
                ..
            } => {
                assert_eq!(event_phase, phase::ERROR);
                assert!(detail.unwrap().contains("could not start"));
            }
            other => panic!("unexpected IPC event: {other:?}"),
        }
        assert!(events.try_recv().is_err());
    }

    /// A TCP stand-in: serves preloaded request bytes and records the reply.
    struct MemoryStream {
        input: Vec<u8>,
        output: Vec<u8>,
    }

    impl MemoryStream {
        fn new(request: &[u8]) -> Self {
            Self {
                input: request.to_vec(),
                output: Vec::new(),
            }
        }
    }

    impl Read for MemoryStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let count = self.input.len().min(buf.len());
            buf[..count].copy_from_slice(&self.input[..count]);
            self.input.drain(..count);
            Ok(count)
        }
    }

    impl Write for MemoryStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_setup_survives_the_connection_that_served_it() {
        // Moonlight sends every RTSP request on its own TCP connection, so
        // the UDP socket bound by SETUP must live in the shared state, not in
        // the connection that handled the request.
        let (sessions, connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let shared = Arc::new(Mutex::new(connection));
        let mut stream = MemoryStream::new(
            b"SETUP rtsp://host/streamid=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP/UDP;unicast;client_port=5000-5001\r\n\r\n",
        );

        serve_stream(
            &mut stream,
            &shared,
            Arc::new(AtomicBool::new(false)),
            Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 12345))),
            Ipv4Addr::LOCALHOST,
            RTSP_IDLE_TIMEOUT,
            RTSP_TOTAL_TIMEOUT,
        );

        let response = String::from_utf8(stream.output).unwrap();
        assert!(response.starts_with("RTSP/1.0 200 OK"), "{response}");
        let state = shared.lock().unwrap();
        assert!(state.video_socket.is_some());
        assert_eq!(state.client_video_addr.unwrap().port(), 5000);
    }

    #[test]
    fn a_control_client_completes_the_enet_handshake() {
        let sessions = Arc::new(SessionManager::with_outputs(
            Arc::new(CountingOutputs::default()),
            IpcHub::new(),
        ));
        let server = RtspServer::bind(Ipv4Addr::LOCALHOST, 0, 0, sessions, IpcHub::new()).unwrap();
        let control = server.control_address().unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut client = Host::new(socket, HostSettings::default()).unwrap();
        client.connect(control, 2, 0).unwrap();
        let mut connected = false;
        for _ in 0..100 {
            while let Some(event) = client.service().unwrap() {
                if matches!(event, Event::Connect { .. }) {
                    connected = true;
                }
            }
            if connected {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(connected, "the ENet connect handshake never completed");
    }

    #[test]
    fn announce_lowers_the_video_mtu_to_the_client_packet_size() {
        let (sessions, mut connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let mut request = gs_rtsp::Request::new(Method::Announce, "rtsp://host");
        request.body =
            b"v=0\r\na=x-nv-video[0].packetSize:1392\r\na=x-nv-vqos[0].bitStreamFormat:1\r\na=x-nv-aqos.packetDuration:5\r\na=x-nv-general.featureFlags:162\r\n"
                .to_vec();
        assert_eq!(handle_request(&mut connection, &request).status, 200);
        // 1392 is within the client's buffer but the packetiser ceiling keeps
        // the RTP packet inside the path MTU.
        assert_eq!(connection.video_mtu, RTP_MTU);
        const { assert!(RTP_MTU + UDP_IP_HEADER_LEN <= PATH_MTU) };
        // The client picked HEVC, so the encoder must produce it.
        assert_eq!(connection.video_codec, gs_encode::Codec::Hevc);
        // The audio encoder must match the client decoder's frame duration.
        assert_eq!(connection.audio_packet_ms, 5);
        // 162 includes NVFF_AUDIO_ENCRYPTION (0x20), so the payloads must be
        // encrypted or Moonlight discards every one.
        assert!(connection.audio_encryption);
    }

    #[test]
    fn audio_packet_duration_is_read_from_the_announce() {
        assert_eq!(
            parse_audio_packet_duration(b"a=x-nv-aqos.packetDuration:5\r\n"),
            Some(5)
        );
        assert_eq!(
            parse_audio_packet_duration(b"x-nv-aqos.packetDuration:10"),
            Some(10)
        );
        // Durations libopus cannot encode are ignored, not passed through.
        assert_eq!(
            parse_audio_packet_duration(b"a=x-nv-aqos.packetDuration:7"),
            None
        );
        assert_eq!(
            parse_audio_packet_duration(b"a=x-nv-aqos.packetDuration:nope"),
            None
        );
        assert_eq!(
            parse_audio_packet_duration(b"a=x-nv-video[0].packetSize:1392"),
            None
        );
    }

    #[test]
    fn feature_flags_are_read_from_the_announce() {
        assert_eq!(
            parse_feature_flags(b"a=x-nv-general.featureFlags:162\r\n"),
            Some(162)
        );
        assert_eq!(
            parse_feature_flags(b"x-nv-general.featureFlags:32"),
            Some(32)
        );
        assert_eq!(
            parse_feature_flags(b"a=x-nv-vqos[0].bitStreamFormat:1"),
            None
        );
        assert_eq!(
            parse_feature_flags(b"a=x-nv-general.featureFlags:nope"),
            None
        );
    }

    #[test]
    fn audio_encryption_matches_moonlights_aes_cbc_iv() {
        let key = [0x11u8; 16];
        let encryption = AudioEncryption::new(&key, 7);
        let opus = b"an Opus frame";
        let ciphertext = encryption.encrypt(opus, 5).expect("encrypt");
        // Moonlight builds the IV from big_endian(rikeyid + sequence).
        let mut iv = [0u8; 16];
        iv[..4].copy_from_slice(&12u32.to_be_bytes());
        let plaintext = openssl::symm::decrypt(
            openssl::symm::Cipher::aes_128_cbc(),
            &key,
            Some(&iv),
            &ciphertext,
        )
        .expect("decrypt");
        assert_eq!(plaintext, opus);
        // PKCS#7 always pads, and every packet has its own IV.
        assert_eq!(ciphertext.len() % 16, 0);
        assert!(ciphertext.len() > opus.len());
        assert_ne!(ciphertext, encryption.encrypt(opus, 6).unwrap());
    }

    #[test]
    fn bit_stream_format_selects_the_codec() {
        assert_eq!(
            parse_bit_stream_format(b"a=x-nv-vqos[0].bitStreamFormat:0"),
            Some(0)
        );
        assert_eq!(
            parse_bit_stream_format(b"x-nv-vqos[0].bitStreamFormat:1\r\n"),
            Some(1)
        );
        assert_eq!(
            parse_bit_stream_format(b"a=x-nv-video[0].packetSize:1392"),
            None
        );
        assert_eq!(
            gs_encode::Codec::from_bit_stream_format(1),
            gs_encode::Codec::Hevc
        );
        // AV1 (2) was never advertised; H.264 is the fallback.
        assert_eq!(
            gs_encode::Codec::from_bit_stream_format(2),
            gs_encode::Codec::H264
        );
    }

    #[test]
    fn packet_size_is_read_from_the_setup_body() {
        assert_eq!(
            parse_packet_size(b"a=x-nv-video[0].packetSize:1024\r\n"),
            Some(1024)
        );
        assert_eq!(
            parse_packet_size(b"x-nv-video[0].packetSize:500"),
            Some(500)
        );
        assert_eq!(
            parse_packet_size(b"a=x-nv-audio.surround.numChannels:2"),
            None
        );
        assert_eq!(parse_packet_size(b"a=x-nv-video[0].packetSize:nope"), None);
    }

    #[test]
    fn ping_reader_learns_the_client_address() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        socket
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let client: ClientAddr = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let reader = spawn_ping_reader(
            Arc::clone(&socket),
            Arc::clone(&client),
            Arc::clone(&stop),
            None,
        )
        .unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender
            .send_to(b"PING", socket.local_addr().unwrap())
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while client_addr(&client).is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, Ordering::SeqCst);
        reader.join().unwrap();
        assert_eq!(client_addr(&client), Some(sender.local_addr().unwrap()));
    }

    #[test]
    fn a_ping_from_another_host_does_not_move_the_client_address() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        socket
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let client: ClientAddr = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        // The session's client is pinned somewhere else entirely.
        let reader = spawn_ping_reader(
            Arc::clone(&socket),
            Arc::clone(&client),
            Arc::clone(&stop),
            Some(Ipv4Addr::new(192, 168, 1, 40)),
        )
        .unwrap();
        let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
        stranger
            .send_to(b"PING", socket.local_addr().unwrap())
            .unwrap();
        thread::sleep(Duration::from_millis(200));
        stop.store(true, Ordering::SeqCst);
        reader.join().unwrap();
        assert_eq!(
            client_addr(&client),
            None,
            "a spoofed ping must not redirect the stream"
        );
    }

    #[test]
    fn the_media_address_must_come_from_the_pinned_peer() {
        let client = SocketAddr::from((Ipv4Addr::new(192, 168, 1, 40), 5000));
        assert!(media_address_allowed(
            Some(Ipv4Addr::new(192, 168, 1, 40)),
            client
        ));
        // A reconnect from the same host with any source port is allowed.
        assert!(media_address_allowed(
            Some(Ipv4Addr::new(192, 168, 1, 40)),
            SocketAddr::from((Ipv4Addr::new(192, 168, 1, 40), 5001))
        ));
        // Without a pinned peer the first source is adopted.
        assert!(media_address_allowed(
            None,
            SocketAddr::from((Ipv4Addr::new(10, 0, 0, 9), 5000))
        ));
        // A different host must never be adopted once a peer is pinned.
        assert!(!media_address_allowed(
            Some(Ipv4Addr::new(192, 168, 1, 40)),
            SocketAddr::from((Ipv4Addr::new(10, 0, 0, 9), 5000))
        ));
    }

    #[test]
    fn a_cancelled_session_signals_the_run_and_the_next_play_starts_fresh() {
        let (sessions, mut connection) = connection();
        // Wire the hook exactly as RtspServer::bind does: it signals the
        // run's stop flag through the shared cell and takes no locks the
        // TEARDOWN path holds.
        let stop_signal = Arc::clone(&connection.stop_signal);
        sessions.set_cancel_hook(Box::new(move || {
            if let Some(stop) = stop_signal
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
            {
                stop.store(true, Ordering::SeqCst);
            }
        }));
        sessions.launch(&params(), None).unwrap();
        let mut setup = gs_rtsp::Request::new(Method::Setup, "rtsp://host/streamid=0");
        setup
            .headers
            .insert("Transport", "RTP/AVP/UDP;unicast;client_port=5000-5001");
        assert_eq!(handle_request(&mut connection, &setup).status, 200);
        assert_eq!(
            play_with(&mut connection, |response| response, spawn_parked_run).status,
            200
        );
        let run_stop = Arc::clone(&connection.stop_capture);

        // Cancel through the session manager, as /cancel, IPC and the
        // reaper do: the run is told to stop but is not joined here, so a
        // slow unwind cannot stall the canceller.
        sessions.cancel().unwrap();
        assert!(
            run_stop.load(Ordering::SeqCst),
            "a cancelled session must signal its capture run"
        );
        assert!(
            connection.capture_thread.is_some(),
            "the canceller must not join the capture thread"
        );

        // The run unwinds on its own once the flag is set; the next PLAY
        // reaps it and starts a fresh pipeline instead of answering `200
        // OK` behind the dying run.
        let deadline = Instant::now() + Duration::from_secs(5);
        while connection
            .capture_thread
            .as_ref()
            .is_some_and(|run| !run.is_finished())
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        sessions.launch(&params(), None).unwrap();
        let second = play_with(&mut connection, |response| response, spawn_parked_run);
        assert_eq!(second.status, 200);
        // The fresh run must not have inherited the signalled flag: a
        // stale `true` here would kill the new pipeline at once.
        assert!(
            !Arc::ptr_eq(&connection.stop_capture, &run_stop),
            "a PLAY after cancel must get a fresh stop flag"
        );
        assert!(!connection.stop_capture.load(Ordering::SeqCst));
        assert!(
            !connection.capture_thread.as_ref().unwrap().is_finished(),
            "a PLAY after cancel must start a fresh pipeline"
        );
        // Join the fresh run so the test leaves no thread behind.
        connection.reset();
    }

    #[test]
    fn a_play_behind_a_signalled_run_joins_it_and_starts_a_fresh_pipeline() {
        // The residual race from the cancellation hook: a PLAY arriving
        // while a cancelled run is still unwinding must not reuse that
        // dying run — `reap_finished_capture` only reaps runs that already
        // finished — or the client gets a `200 OK` behind a run about to
        // stop and a black stream only its `RequestIdr` recovers from.
        let (sessions, mut connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let mut setup = gs_rtsp::Request::new(Method::Setup, "rtsp://host/streamid=0");
        setup
            .headers
            .insert("Transport", "RTP/AVP/UDP;unicast;client_port=5000-5001");
        assert_eq!(handle_request(&mut connection, &setup).status, 200);
        assert_eq!(
            play_with(&mut connection, |response| response, spawn_slow_unwind_run).status,
            200
        );
        let run_stop = Arc::clone(&connection.stop_capture);

        // The cancellation hook fires: the run is told to stop but not
        // joined, exactly what `sessions.cancel()` does through the hook.
        run_stop.store(true, Ordering::SeqCst);
        // The run is still unwinding: it has not exited yet, and the slot
        // is still filled.
        assert_eq!(UNWOUND_RUNS.load(Ordering::SeqCst), 0);
        assert!(connection.capture_thread.is_some());

        // The PLAY behind the dying run must join it and start a fresh
        // pipeline instead of reusing the signalled one.
        assert_eq!(
            play_with(&mut connection, |response| response, spawn_slow_unwind_run).status,
            200
        );
        // The signalled run was joined: its unwind completed, which only
        // `stop_capture`'s join could have waited for.
        assert_eq!(
            UNWOUND_RUNS.load(Ordering::SeqCst),
            1,
            "the signalled run must be joined, not abandoned"
        );
        // The fresh run carries a fresh, unsignalled flag: inheriting the
        // signalled flag would kill the new pipeline at once.
        assert!(!Arc::ptr_eq(&connection.stop_capture, &run_stop));
        assert!(!connection.stop_capture.load(Ordering::SeqCst));
        assert!(!connection.capture_thread.as_ref().unwrap().is_finished());
        // Join the fresh run so the test leaves no thread behind.
        connection.reset();
    }

    #[test]
    fn a_reaped_session_signals_the_run_through_the_identity_check() {
        // The reaper's cancellation path (cancel_matching) must reach the
        // hook too: the expired session's run has to stop even though its
        // teardown is not the public cancel.
        let (sessions, mut connection) = connection();
        let stop_signal = Arc::clone(&connection.stop_signal);
        sessions.set_cancel_hook(Box::new(move || {
            if let Some(stop) = stop_signal
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
            {
                stop.store(true, Ordering::SeqCst);
            }
        }));
        sessions.launch(&params(), None).unwrap();
        let mut setup = gs_rtsp::Request::new(Method::Setup, "rtsp://host/streamid=0");
        setup
            .headers
            .insert("Transport", "RTP/AVP/UDP;unicast;client_port=5000-5001");
        assert_eq!(handle_request(&mut connection, &setup).status, 200);
        assert_eq!(
            play_with(&mut connection, |response| response, spawn_parked_run).status,
            200
        );
        let run_stop = Arc::clone(&connection.stop_capture);
        // The reaper's path: past the played-without-control window the
        // session is first marked for the reconnect window...
        assert!(!sessions.reap(
            Instant::now() + Duration::from_secs(40),
            Duration::from_secs(30)
        ));
        // ...and a later reap tick inside that window expires it, whose
        // identity-checked teardown must reach the hook too.
        assert!(sessions.reap(
            Instant::now() + Duration::from_secs(71),
            Duration::from_secs(30)
        ));
        assert!(
            run_stop.load(Ordering::SeqCst),
            "a reaped session must signal its capture run"
        );
        // Join the parked run so the test leaves no thread behind.
        connection.reset();
    }

    #[test]
    fn a_second_client_cannot_hijack_the_media_address() {
        let (sessions, connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let shared = Arc::new(Mutex::new(connection));
        let request =
            b"SETUP rtsp://host/streamid=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP/UDP;unicast;client_port=5000-5001\r\n\r\n";

        serve_stream(
            &mut MemoryStream::new(request),
            &shared,
            Arc::new(AtomicBool::new(false)),
            Some(SocketAddr::from((Ipv4Addr::new(192, 168, 1, 40), 40000))),
            Ipv4Addr::new(127, 0, 0, 2),
            RTSP_IDLE_TIMEOUT,
            RTSP_TOTAL_TIMEOUT,
        );
        let state = shared.lock().unwrap();
        assert_eq!(state.client_ip, Some(Ipv4Addr::new(192, 168, 1, 40)));
        assert_eq!(
            state.client_video_addr,
            Some(SocketAddr::from((Ipv4Addr::new(192, 168, 1, 40), 5000)))
        );
        drop(state);

        // Another host sends the same SETUP while the session is live: the
        // address must stay on the pinned peer.
        serve_stream(
            &mut MemoryStream::new(request),
            &shared,
            Arc::new(AtomicBool::new(false)),
            Some(SocketAddr::from((Ipv4Addr::new(10, 9, 9, 9), 40001))),
            Ipv4Addr::new(127, 0, 0, 2),
            RTSP_IDLE_TIMEOUT,
            RTSP_TOTAL_TIMEOUT,
        );
        let state = shared.lock().unwrap();
        assert_eq!(
            state.client_video_addr,
            Some(SocketAddr::from((Ipv4Addr::new(192, 168, 1, 40), 5000))),
            "a foreign SETUP must not hijack the media address"
        );
    }

    #[test]
    fn a_new_session_from_another_host_repins_the_media_peer() {
        let (sessions, connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let shared = Arc::new(Mutex::new(connection));
        let request =
            b"SETUP rtsp://host/streamid=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP/UDP;unicast;client_port=5000-5001\r\n\r\n";
        serve_stream(
            &mut MemoryStream::new(request),
            &shared,
            Arc::new(AtomicBool::new(false)),
            Some(SocketAddr::from((Ipv4Addr::new(192, 168, 1, 40), 40000))),
            Ipv4Addr::new(127, 0, 0, 2),
            RTSP_IDLE_TIMEOUT,
            RTSP_TOTAL_TIMEOUT,
        );
        assert_eq!(
            shared.lock().unwrap().client_ip,
            Some(Ipv4Addr::new(192, 168, 1, 40))
        );

        // The first session ends and a new one is launched from a different
        // host: the fresh session's SETUP must be honoured.
        sessions.cancel().unwrap();
        sessions.launch(&params(), None).unwrap();
        serve_stream(
            &mut MemoryStream::new(request),
            &shared,
            Arc::new(AtomicBool::new(false)),
            Some(SocketAddr::from((Ipv4Addr::new(10, 9, 9, 9), 40001))),
            Ipv4Addr::new(127, 0, 0, 2),
            RTSP_IDLE_TIMEOUT,
            RTSP_TOTAL_TIMEOUT,
        );
        let state = shared.lock().unwrap();
        assert_eq!(state.client_ip, Some(Ipv4Addr::new(10, 9, 9, 9)));
        assert_eq!(
            state.client_video_addr,
            Some(SocketAddr::from((Ipv4Addr::new(10, 9, 9, 9), 5000)))
        );
    }

    #[test]
    fn the_encode_watchdog_fires_only_for_a_producing_capture_and_a_silent_encoder() {
        let now = Instant::now();
        // Capture still producing, encoder silent for longer than the stall
        // timeout: a wedged encoder the watchdog must kill.
        assert!(encoder_stalled(
            now - Duration::from_secs(30),
            Some(now - Duration::from_millis(100)),
            Some(now - Duration::from_secs(20)),
            now,
            false,
        ));
        // An encoder that never emitted its first access unit is stalled too,
        // counted from the run start.
        assert!(encoder_stalled(
            now - Duration::from_secs(30),
            Some(now - Duration::from_millis(100)),
            None,
            now,
            false,
        ));
        // A healthy encoder emits constantly; capture is fresh.
        assert!(!encoder_stalled(
            now - Duration::from_secs(30),
            Some(now - Duration::from_millis(100)),
            Some(now - Duration::from_millis(200)),
            now,
            false,
        ));
        // Capture stopped producing (a static screen): no verdict, the
        // watchdog must not kill an idle run.
        assert!(!encoder_stalled(
            now - Duration::from_secs(30),
            Some(now - Duration::from_secs(15)),
            Some(now - Duration::from_secs(20)),
            now,
            false,
        ));
        // Nothing captured at all: the encoder never received input.
        assert!(!encoder_stalled(
            now - Duration::from_secs(30),
            None,
            None,
            now,
            false
        ));
        // The end-of-input drain has its own receive timeout, so the
        // watchdog stands down for it.
        assert!(!encoder_stalled(
            now - Duration::from_secs(30),
            Some(now - Duration::from_millis(100)),
            Some(now - Duration::from_secs(20)),
            now,
            true,
        ));
    }

    #[test]
    fn a_slow_encoder_start_keeps_the_watchdog_waiting_and_then_watching() {
        let watchdog = EncodeWatchdog::shared();
        let stop = Arc::new(AtomicBool::new(false));
        let watching = Arc::new(AtomicBool::new(false));
        let waiter = {
            let watchdog = Arc::clone(&watchdog);
            let stop = Arc::clone(&stop);
            let watching = Arc::clone(&watching);
            thread::spawn(move || {
                if wait_for_encoder_start(&watchdog, &stop, Instant::now()) {
                    watching.store(true, Ordering::SeqCst);
                }
            })
        };
        // The start deadline is already in the past and the child has not
        // appeared: polls later the wait must still be running. Standing
        // down here once left a slow-starting run unwatched for its whole
        // life.
        thread::sleep(2 * WATCHDOG_POLL + Duration::from_millis(100));
        assert!(
            !waiter.is_finished(),
            "a start that misses its deadline must not stand the watchdog down"
        );
        // The slow spawn finally produces its child: the wait ends by
        // handing the run over to the watch phase.
        watchdog.note_child(4242);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !waiter.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(waiter.is_finished(), "a noted child must end the wait");
        assert!(
            watching.load(Ordering::SeqCst),
            "a child that appears late must still be watched"
        );
    }

    #[test]
    fn a_failed_encoder_start_ends_the_watchdogs_wait_without_a_child() {
        let watchdog = EncodeWatchdog::shared();
        let stop = Arc::new(AtomicBool::new(false));
        let watcher = {
            let watchdog = Arc::clone(&watchdog);
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                wait_for_encoder_start(&watchdog, &stop, Instant::now());
            })
        };
        // The start attempt fails before any child exists: a wait that
        // never ended would park the capture thread's join and wedge the
        // session slot, so the failed start must end it.
        watchdog.note_start_failed();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !watcher.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            watcher.is_finished(),
            "a failed start must end the wait instead of waiting forever"
        );
    }

    #[test]
    fn an_idr_restart_respawns_a_live_capture_run_without_touching_the_session() {
        let (sessions, mut connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let mut setup = gs_rtsp::Request::new(Method::Setup, "rtsp://host/streamid=0");
        setup
            .headers
            .insert("Transport", "RTP/AVP/UDP;unicast;client_port=5000-5001");
        assert_eq!(handle_request(&mut connection, &setup).status, 200);
        assert_eq!(
            play_with(&mut connection, |response| response, spawn_parked_run).status,
            200
        );
        let run_before_restart = Arc::clone(&connection.stop_capture);
        // The client asks for an IDR: the run is replaced, the session is
        // untouched.
        connection.restart_capture();
        assert!(
            !connection.capture_thread.as_ref().unwrap().is_finished(),
            "a fresh run must be streaming the new IDR"
        );
        assert!(
            !Arc::ptr_eq(&connection.stop_capture, &run_before_restart),
            "the old run must have been stopped, not left sharing the flag"
        );
        assert!(sessions.is_streaming());
        assert!(sessions.has_played());
        // Join the fresh run so the test leaves no thread behind.
        connection.reset();
    }

    #[test]
    fn an_idr_restart_is_rate_limited() {
        let (sessions, mut connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let mut setup = gs_rtsp::Request::new(Method::Setup, "rtsp://host/streamid=0");
        setup
            .headers
            .insert("Transport", "RTP/AVP/UDP;unicast;client_port=5000-5001");
        assert_eq!(handle_request(&mut connection, &setup).status, 200);
        assert_eq!(
            play_with(&mut connection, |response| response, spawn_parked_run).status,
            200
        );
        connection.restart_capture();
        let run_after_first_restart = Arc::clone(&connection.stop_capture);
        // A second request inside the window must not churn the pipeline.
        connection.restart_capture();
        assert!(Arc::ptr_eq(
            &connection.stop_capture,
            &run_after_first_restart
        ));
        // Join the run so the test leaves no thread behind.
        connection.reset();
    }

    #[test]
    fn an_idr_restart_without_a_capture_run_is_a_no_op() {
        let (sessions, mut connection) = connection();
        sessions.launch(&params(), None).unwrap();
        connection.restart_capture();
        assert!(connection.capture_thread.is_none());
        assert!(sessions.is_streaming());
    }

    #[test]
    fn a_disconnect_releases_the_pin_so_a_new_ip_can_reattach() {
        let (sessions, connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let shared = Arc::new(Mutex::new(connection));
        let request =
            b"SETUP rtsp://host/streamid=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP/UDP;unicast;client_port=5000-5001\r\n\r\n";
        serve_stream(
            &mut MemoryStream::new(request),
            &shared,
            Arc::new(AtomicBool::new(false)),
            Some(SocketAddr::from((Ipv4Addr::new(192, 168, 1, 40), 40000))),
            Ipv4Addr::new(127, 0, 0, 2),
            RTSP_IDLE_TIMEOUT,
            RTSP_TOTAL_TIMEOUT,
        );
        assert_eq!(
            shared.lock().unwrap().client_ip,
            Some(Ipv4Addr::new(192, 168, 1, 40))
        );

        // The ENet disconnect path marks the session for the reconnect
        // window and releases the pin.
        handle_control_disconnect(&sessions, &shared);
        assert!(sessions.is_disconnected());
        assert_eq!(
            shared.lock().unwrap().client_ip,
            None,
            "a dropped session must not keep the dropped client's pin"
        );

        // The client reconnects from a changed IP (DHCP, Wi-Fi to
        // Ethernet): its SETUP must be adopted, not rejected against the
        // stale pin.
        serve_stream(
            &mut MemoryStream::new(request),
            &shared,
            Arc::new(AtomicBool::new(false)),
            Some(SocketAddr::from((Ipv4Addr::new(10, 9, 9, 9), 40001))),
            Ipv4Addr::new(127, 0, 0, 2),
            RTSP_IDLE_TIMEOUT,
            RTSP_TOTAL_TIMEOUT,
        );
        let state = shared.lock().unwrap();
        assert_eq!(state.client_ip, Some(Ipv4Addr::new(10, 9, 9, 9)));
        assert_eq!(
            state.client_video_addr,
            Some(SocketAddr::from((Ipv4Addr::new(10, 9, 9, 9), 5000)))
        );
    }

    #[test]
    fn only_the_pinned_client_may_end_the_stream_by_disconnecting() {
        // ENet `Event` and `Peer` cannot be constructed outside the C
        // library's event loop, so the ownership decision is the pure
        // `disconnect_owner` helper the `Event::Disconnect` arm calls; the
        // torn-down state after a matching disconnect is covered by
        // `a_disconnect_releases_the_pin_so_a_new_ip_can_reattach`.
        let pinned = Some(Ipv4Addr::new(192, 168, 1, 40));
        // The pinned client disconnects (any source port): the stream ends.
        assert!(disconnect_owner(
            pinned,
            Some(Ipv4Addr::new(192, 168, 1, 40))
        ));
        // A foreign host disconnects: the stream stays up.
        assert!(!disconnect_owner(pinned, Some(Ipv4Addr::new(10, 9, 9, 9))));
        // A non-IPv4 peer address cannot match a pinned IPv4 client.
        assert!(!disconnect_owner(pinned, None));
        // Before any `SETUP` pinned a client there is nothing to tear down,
        // so no peer qualifies.
        assert!(!disconnect_owner(None, pinned));
        assert!(!disconnect_owner(None, None));
    }

    #[test]
    fn a_foreign_disconnect_leaves_the_session_and_the_pin_alone() {
        // Handler-level simulation of the two-peer case: with the pinned
        // client's IP in the connection state, a disconnect reported for a
        // foreign peer must not run the teardown, while the same decision
        // path honours the pinned client.
        let (sessions, connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let shared = Arc::new(Mutex::new(connection));
        let request =
            b"SETUP rtsp://host/streamid=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP/UDP;unicast;client_port=5000-5001\r\n\r\n";
        serve_stream(
            &mut MemoryStream::new(request),
            &shared,
            Arc::new(AtomicBool::new(false)),
            Some(SocketAddr::from((Ipv4Addr::new(192, 168, 1, 40), 40000))),
            Ipv4Addr::new(127, 0, 0, 2),
            RTSP_IDLE_TIMEOUT,
            RTSP_TOTAL_TIMEOUT,
        );

        let pinned = shared.lock().unwrap().client_ip;
        let foreign = Some(Ipv4Addr::new(10, 9, 9, 9));
        if disconnect_owner(pinned, foreign) {
            handle_control_disconnect(&sessions, &shared);
        }
        assert!(
            !sessions.is_disconnected(),
            "a foreign disconnect must not start the reconnect countdown"
        );
        assert!(
            sessions.is_streaming(),
            "a foreign disconnect must not free the session slot"
        );
        assert_eq!(
            shared.lock().unwrap().client_ip,
            pinned,
            "a foreign disconnect must not release the media pin"
        );

        // The pinned peer's disconnect still marks the reconnect window and
        // releases the pin; the session itself survives for the grace window
        // exactly as the real handler intends.
        if disconnect_owner(pinned, pinned) {
            handle_control_disconnect(&sessions, &shared);
        }
        assert!(sessions.is_disconnected());
        let state = shared.lock().unwrap();
        assert_eq!(
            state.client_ip, None,
            "the pinned client's disconnect must release the media pin"
        );
        assert_eq!(
            state.pinned_session, None,
            "the pinned client's disconnect must drop the session pin"
        );
    }

    #[test]
    fn a_disconnect_before_any_pin_exists_is_harmless() {
        // No session, no pin: a disconnect from anywhere must be ignored.
        let (sessions, connection) = connection();
        let shared = Arc::new(Mutex::new(connection));
        assert!(!disconnect_owner(None, Some(Ipv4Addr::LOCALHOST)));
        handle_control_disconnect(&sessions, &shared);
        assert!(!sessions.is_streaming());
        assert!(!sessions.is_disconnected());
    }

    #[test]
    fn an_undecryptable_datagram_cannot_mark_liveness() {
        // `Event`/`Peer` cannot be constructed outside the C event loop, so
        // the Receive arm's inputs are asserted at their source: the mark
        // happens only in the `Ok(Some)` arm (a successful decrypt) *and*
        // only when `disconnect_owner` passes, so a datagram that fails the
        // tag check — or one whose source is not the pinned client — can
        // never reach `mark_control_activity`.
        let decoder_key = ControlKey::from_hex(&"11".repeat(16)).unwrap();
        let mut decoder = ControlDecoder::new(decoder_key);
        // Encrypted-envelope-shaped garbage from a host without the launch
        // key fails authentication.
        let mut garbage = vec![0u8; 40];
        garbage[0..2].copy_from_slice(&1u16.to_le_bytes());
        assert!(decoder.decrypt(&garbage).is_err());
        // An envelope this build does not speak returns `Ok(None)` before
        // any tag check, which is exactly why the Receive arm must not
        // count it as authenticated either.
        let mut unknown_envelope = vec![0u8; 40];
        unknown_envelope[0..2].copy_from_slice(&2u16.to_le_bytes());
        assert_eq!(decoder.decrypt(&unknown_envelope), Ok(None));
    }

    #[test]
    fn decryptable_traffic_from_the_pinned_client_marks_liveness() {
        // The both-conditions gate the Receive arm applies before marking:
        // a decrypt success from the pinned client's IP is the one shape of
        // traffic that counts, and the same shape from another IP does not.
        let pinned = Some(Ipv4Addr::new(192, 168, 1, 40));
        assert!(disconnect_owner(
            pinned,
            Some(Ipv4Addr::new(192, 168, 1, 40))
        ));
        assert!(!disconnect_owner(pinned, Some(Ipv4Addr::new(10, 9, 9, 9))));
        assert!(!disconnect_owner(pinned, None));
        // The client keeps its pinned IP across a reconnect (any source
        // port), so the reconnect path still marks.
        assert!(disconnect_owner(
            pinned,
            Some(Ipv4Addr::new(192, 168, 1, 40))
        ));
    }

    #[test]
    fn a_foreign_connect_does_not_mark_liveness() {
        // The Connect arm uses the same gate: without a match against the
        // pinned client IP a connect is noise, and with no pin yet there is
        // nothing it could prove.
        let pinned = Some(Ipv4Addr::new(192, 168, 1, 40));
        assert!(!disconnect_owner(pinned, Some(Ipv4Addr::new(10, 9, 9, 9))));
        assert!(!disconnect_owner(None, pinned));
        assert!(disconnect_owner(pinned, pinned));
    }

    #[test]
    fn only_pinned_ip_traffic_keeps_a_rikeyless_session_alive() {
        // The Receive arm's gate for a datagram the session cannot
        // authenticate: a rikey-less session counts pinned-IP traffic (the
        // IP-bound authenticity the Connect rule applies); with a rikey
        // present the gate never fires and the decrypt-success requirement
        // stands.
        let pinned = Some(Ipv4Addr::new(192, 168, 1, 40));
        assert!(unauthenticated_liveness_counts(
            true,
            pinned,
            Some(Ipv4Addr::new(192, 168, 1, 40))
        ));
        // Any source port of the pinned host qualifies.
        assert!(unauthenticated_liveness_counts(
            true,
            pinned,
            Some(Ipv4Addr::new(192, 168, 1, 40))
        ));
        // A foreign host's datagram proves nothing.
        assert!(!unauthenticated_liveness_counts(
            true,
            pinned,
            Some(Ipv4Addr::new(10, 9, 9, 9))
        ));
        // With no pin yet nothing is owned and no peer qualifies.
        assert!(!unauthenticated_liveness_counts(true, None, pinned));
        // A session that has a rikey never enters this gate at all: the
        // decrypt-success requirement below it is the only liveness mark.
        assert!(!unauthenticated_liveness_counts(
            false,
            pinned,
            Some(Ipv4Addr::new(192, 168, 1, 40))
        ));
    }

    #[test]
    fn a_rikeyless_session_stays_alive_on_pinned_ip_control_traffic() {
        // `Event`/`Peer` cannot be constructed outside the C event loop, so
        // the Receive arm is exercised at its decision: a datagram from the
        // pinned client of a session launched without `rikey` (the shape
        // `params()` launches) passes the gate and marks liveness.
        let (sessions, connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let shared = Arc::new(Mutex::new(connection));
        let setup = b"SETUP rtsp://host/streamid=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP/UDP;unicast;client_port=5000-5001\r\n\r\n";
        serve_stream(
            &mut MemoryStream::new(setup),
            &shared,
            Arc::new(AtomicBool::new(false)),
            Some(SocketAddr::from((Ipv4Addr::new(192, 168, 1, 40), 40000))),
            Ipv4Addr::new(127, 0, 0, 2),
            RTSP_IDLE_TIMEOUT,
            RTSP_TOTAL_TIMEOUT,
        );
        sessions.mark_played();
        let pinned = shared.lock().unwrap().client_ip;
        let rikeyless = sessions.active().unwrap().rikey.is_none();
        assert!(rikeyless, "params() launches without a rikey");

        if unauthenticated_liveness_counts(rikeyless, pinned, pinned) {
            sessions.mark_control_activity(Instant::now() + Duration::from_secs(10));
        }

        // Thirty seconds past the play, the datagram that arrived at +10 s
        // keeps the media-streaming session alive.
        assert!(
            !sessions.reap(Instant::now() + Duration::from_secs(40), RECONNECT_GRACE)
                && !sessions.is_disconnected(),
            "a rikey-less session with pinned-IP control traffic must not be reaped"
        );
        assert!(sessions.is_streaming());
    }

    #[test]
    fn a_rikeyless_session_expires_when_only_a_foreign_ip_sends() {
        // The same datagram from any other host passes nothing: without a
        // post-play mark the session expires exactly as before the fix.
        let (sessions, connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let shared = Arc::new(Mutex::new(connection));
        let setup = b"SETUP rtsp://host/streamid=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP/UDP;unicast;client_port=5000-5001\r\n\r\n";
        serve_stream(
            &mut MemoryStream::new(setup),
            &shared,
            Arc::new(AtomicBool::new(false)),
            Some(SocketAddr::from((Ipv4Addr::new(192, 168, 1, 40), 40000))),
            Ipv4Addr::new(127, 0, 0, 2),
            RTSP_IDLE_TIMEOUT,
            RTSP_TOTAL_TIMEOUT,
        );
        sessions.mark_played();
        let pinned = shared.lock().unwrap().client_ip;
        assert!(!unauthenticated_liveness_counts(
            true,
            pinned,
            Some(Ipv4Addr::new(10, 9, 9, 9))
        ));

        // No mark happened, so the play-without-control clock stands: the
        // reap tick treats the client as gone.
        sessions.reap(Instant::now() + Duration::from_secs(40), RECONNECT_GRACE);
        assert!(sessions.is_disconnected());
    }

    #[test]
    fn an_escape_hatch_duplicate_does_not_rewind_the_stamp() {
        let interval = Duration::from_millis(33);
        // A fresh present is sent with its own capture time...
        assert_eq!(
            present_stamp(
                Duration::from_millis(100),
                Duration::from_millis(50),
                interval
            ),
            Duration::from_millis(100)
        );
        // ...and a duplicate the escape hatch sends is stamped one interval
        // after the last present, so the next 90k timestamp never regresses.
        assert_eq!(
            present_stamp(
                Duration::from_millis(50),
                Duration::from_millis(100),
                interval
            ),
            Duration::from_millis(133)
        );
        assert_eq!(
            present_stamp(Duration::ZERO, Duration::ZERO, interval),
            interval
        );
    }

    #[test]
    fn an_audio_start_failure_is_reported_to_the_panel() {
        let hub = IpcHub::new();
        let events = hub.subscribe();
        let pipeline = AudioPipeline {
            hub: Arc::new(hub),
            output: String::from("HEADLESS-1"),
            socket: Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
            client: Arc::new(Mutex::new(None)),
            stop: Arc::new(AtomicBool::new(false)),
            session_start: Duration::ZERO,
            packet_ms: 5,
            encryption: None,
        };
        emit_audio_failure(
            &pipeline,
            String::from("audio capture failed to start: no such file"),
        );
        match events.try_recv().unwrap() {
            IpcEvent::Phase {
                phase: event_phase,
                detail,
                ..
            } => {
                assert_eq!(event_phase, phase::ERROR);
                assert!(
                    detail.unwrap().contains("audio capture failed to start"),
                    "the panel must see why the audio path is silent"
                );
            }
            other => panic!("unexpected IPC event: {other:?}"),
        }
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn audio_child_uses_constant_size_frames_and_flushes_each_page() {
        let args = audio_child_args("omascreencast_sink.monitor", 5);
        let joined = args.join(" ");
        for expected in [
            "-vbr off",
            "-application lowdelay",
            "-flush_packets 1",
            "-fragment_size 1024",
            "-use_wallclock_as_timestamps 1",
            "-af aresample=async=1:first_pts=0",
            "-frame_duration 5",
            "-page_duration 5000",
            "-c:a libopus",
        ] {
            assert!(
                joined.contains(expected),
                "missing {expected:?} in {joined}"
            );
        }
        // The monitor name must be the input argument, not a stray positional.
        let input = args.iter().position(|arg| arg == "-i").unwrap();
        assert_eq!(args[input + 1], "omascreencast_sink.monitor");
    }

    #[test]
    fn audio_setup_binds_a_second_socket() {
        let (sessions, mut connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let mut video = gs_rtsp::Request::new(Method::Setup, "rtsp://host/streamid=0");
        video
            .headers
            .insert("Transport", "RTP/AVP/UDP;unicast;client_port=5000-5001");
        assert_eq!(handle_request(&mut connection, &video).status, 200);
        let mut audio = gs_rtsp::Request::new(Method::Setup, "rtsp://host/streamid=1");
        audio
            .headers
            .insert("Transport", "RTP/AVP/UDP;unicast;client_port=5010-5011");
        assert_eq!(handle_request(&mut connection, &audio).status, 200);
        assert!(connection.audio_socket.is_some());
        assert_ne!(
            connection
                .video_socket
                .as_ref()
                .unwrap()
                .local_addr()
                .unwrap()
                .port(),
            connection
                .audio_socket
                .as_ref()
                .unwrap()
                .local_addr()
                .unwrap()
                .port()
        );
    }

    #[test]
    fn client_port_is_parsed_from_the_transport_header() {
        assert_eq!(
            parse_client_port(Some("RTP/AVP/UDP;unicast;client_port=47998-47999")),
            Some(String::from("47998-47999"))
        );
        assert_eq!(parse_client_port(Some("RTP/AVP")), None);
        assert_eq!(parse_client_port(None), None);
    }

    #[test]
    fn a_connection_is_idle_only_past_the_deadline_since_its_last_bytes() {
        let now = Instant::now();
        // Fresh connection: not idle.
        assert!(!connection_idle(now, now, RTSP_IDLE_TIMEOUT));
        // Bytes arrived inside the deadline: not idle.
        assert!(!connection_idle(
            now - Duration::from_secs(1),
            now,
            RTSP_IDLE_TIMEOUT
        ));
        // Silent longer than the deadline: idle, and the connection must go.
        assert!(connection_idle(
            now - RTSP_IDLE_TIMEOUT - Duration::from_millis(1),
            now,
            RTSP_IDLE_TIMEOUT
        ));
    }

    #[test]
    fn the_connection_guard_releases_its_slot_on_every_drop() {
        let live = Arc::new(AtomicUsize::new(0));
        assert_eq!(live.load(Ordering::SeqCst), 0);
        {
            let _guard = ConnectionGuard {
                live: Arc::clone(&live),
            };
            assert_eq!(live.fetch_add(1, Ordering::SeqCst), 0);
            assert_eq!(live.load(Ordering::SeqCst), 1);
        }
        // Dropping the guard releases the slot: no exit path may leak one.
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }

    /// A stream that never delivers anything: the idle dribbler the deadline
    /// exists to evict.
    struct NeverReady;

    impl Read for NeverReady {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::WouldBlock, "idle"))
        }
    }

    impl Write for NeverReady {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn an_idle_connection_is_closed_after_the_deadline() {
        let (sessions, connection) = connection();
        sessions.launch(&params(), None).unwrap();
        let shared = Arc::new(Mutex::new(connection));
        // A short deadline so the test does not wait half a minute; the
        // predicate itself is tested separately above.
        let started = Instant::now();
        serve_stream(
            &mut NeverReady,
            &shared,
            Arc::new(AtomicBool::new(false)),
            Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 12345))),
            Ipv4Addr::LOCALHOST,
            Duration::from_millis(50),
            RTSP_TOTAL_TIMEOUT,
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "an idle connection must be closed, not spun on forever"
        );
    }

    #[test]
    fn a_connection_expires_only_past_its_total_deadline() {
        let accepted = Instant::now();
        // Fresh connection: not expired, whatever its bytes are doing.
        assert!(!connection_expired(accepted, accepted, RTSP_TOTAL_TIMEOUT));
        // Alive within the deadline: not expired, even though the idle
        // clock may have been reset many times by trickling bytes.
        assert!(!connection_expired(
            accepted - Duration::from_secs(1),
            accepted,
            RTSP_TOTAL_TIMEOUT
        ));
        // Past the deadline since accept: expired, whatever the last byte
        // reset.
        assert!(connection_expired(
            accepted - RTSP_TOTAL_TIMEOUT - Duration::from_millis(1),
            accepted,
            RTSP_TOTAL_TIMEOUT
        ));
    }

    /// A stream that delivers one byte per read, slowly: the byte-by-byte
    /// trickler the idle timeout cannot catch, because every byte resets
    /// the idle clock.
    struct Trickle {
        input: std::collections::VecDeque<u8>,
        output: Vec<u8>,
        pause: Duration,
    }

    impl Trickle {
        fn new(request: &[u8], pause: Duration) -> Self {
            Self {
                input: request.iter().copied().collect(),
                output: Vec::new(),
                pause,
            }
        }
    }

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            if self.input.is_empty() {
                return Ok(0);
            }
            thread::sleep(self.pause);
            buf[0] = self.input.pop_front().unwrap();
            Ok(1)
        }
    }

    impl Write for Trickle {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_connection_that_trickles_past_the_total_deadline_is_closed() {
        // Every byte resets the idle clock, so only the total deadline
        // bounds this connection: it must be closed mid-request, with no
        // answer written, instead of holding the slot forever.
        let (_sessions, connection) = connection();
        let shared = Arc::new(Mutex::new(connection));
        let mut stream = Trickle::new(
            b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n",
            Duration::from_millis(30),
        );
        let started = Instant::now();
        serve_stream(
            &mut stream,
            &shared,
            Arc::new(AtomicBool::new(false)),
            Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 12345))),
            Ipv4Addr::LOCALHOST,
            RTSP_IDLE_TIMEOUT,
            Duration::from_millis(100),
        );
        assert!(
            stream.output.is_empty(),
            "a request that never completed must not be answered"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "a trickling connection must be closed at its total deadline"
        );
    }

    #[test]
    fn a_normal_request_completes_within_the_total_deadline() {
        // A legitimate one-request connection — what Moonlight always
        // sends — is answered well inside the total deadline.
        let (_sessions, connection) = connection();
        let shared = Arc::new(Mutex::new(connection));
        let mut stream = MemoryStream::new(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n");
        serve_stream(
            &mut stream,
            &shared,
            Arc::new(AtomicBool::new(false)),
            Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 12345))),
            Ipv4Addr::LOCALHOST,
            RTSP_IDLE_TIMEOUT,
            RTSP_TOTAL_TIMEOUT,
        );
        let response = String::from_utf8(stream.output).unwrap();
        assert!(response.starts_with("RTSP/1.0 200 OK"), "{response}");
    }
}
