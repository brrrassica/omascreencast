# Security policy

## Reporting a vulnerability

Please report security issues **privately** rather than opening a public issue:
use GitHub's *Report a vulnerability* (Security → Advisories) on the repository.
Include the version, your distribution, and a minimal reproduction. You should
receive an acknowledgement within a few days.

## Privilege model

Omascreencast is designed to run **entirely in userspace**:

- No `sudo`, no `pkexec`, no setuid helpers, no systemd units.
- No `pacman` calls from the plugin; dependencies are either already installed
  or provisioned into a private venv under `~/.local/share/omascreencast/venv`.
- No automatic firewall changes. `doctor` prints the exact optional `ufw` rule;
  applying it is your decision.
- `omarchy plugin add` only clones and enables the plugin; there are no install
  hooks.

## GameStream transport (`omascreencastd`)

The 0.2.0 transport makes this host a Moonlight-compatible GameStream server.
Its security properties are deliberately narrow:

- **Pairing is mandatory.** The trusted HTTPS port (TCP **47984**) authorises
  every session route against a client certificate whose SHA-256 fingerprint is
  in the trust store. The plaintext discovery port (TCP **47989**) serves only
  the unauthenticated read and pairing routes (`/serverinfo`, `/applist`,
  `/getservercert`, and the pairing phases); it can never launch or cancel a
  session.
- **Pairing is a four-digit PIN with attempt caps.** The final pairing proof
  may be wrong at most 5 times before that pairing is rejected, at most 8
  pairings can be pending at once, and every pending pairing expires. The PIN
  is short: the caps turn the plaintext pairing port from a guessing oracle
  into a slow, bounded, logged grind, and pairing should still only happen on
  a network you trust.
- **Inbound port set.** The host binds TCP 47984 (HTTPS control), TCP 47989
  (plaintext discovery), TCP 48010 (RTSP), and UDP 47999 (control channel).
  Video and audio RTP go to the client's ports negotiated in `SETUP`
  (conventionally UDP 47998 and 48000), so those are outbound, not host
  listeners. Only the interface carrying the default route is bound unless the
  operator explicitly passes `--bind 0.0.0.0`.
- **RTSP is plaintext in 0.2.0.** The client may offer `rtspenc` on `/launch`,
  but the byte-exact key derivation is still provisional, so the listener logs
  the offer and does not use it (M6-T10). The control API is TLS-protected;
  RTSP and RTP on the LAN are not encrypted yet.
- **RTSP belongs to the launcher.** A session launched over the paired HTTPS
  API records the launcher's address, and while that session lives every RTSP
  method — `OPTIONS`, `DESCRIBE`, `SETUP`, `PLAY`, `ANNOUNCE`, `TEARDOWN` —
  from a different address gets the same `404` an idle host answers with.
  Control-channel pings and the media peer are only adopted from that address
  too, and unpairing a client from the local socket or CLI cancels its live
  session immediately. The binding is by address only: two clients behind the
  same NAT gateway share one source address and are indistinguishable to the
  host, so one client per address is the operating assumption.
- **Input is not accepted.** The control channel answers pings, loss stats,
  and termination, and discards input packets. This host cannot inject
  keystrokes or mouse events into your desktop.
- **No UPnP and no IP allow-listing.** The host is not exposed beyond the LAN,
  and session authorisation is by pairing. The address-based RTSP ownership
  above only narrows who may drive an already-launched session; it never
  replaces pairing.
- **Local operator socket.** Pairing approval, unpairing, session cancel, and
  doctor requests travel over a `0600` Unix socket in `$XDG_RUNTIME_DIR`; a
  remote client can never approve itself. Unpairing also cancels the unpaired
  client's live session, so trust revoked is access revoked.
- **Desktop IPC is same-user.** The panel's Quickshell `IpcHandler` (target
  `tech.alatcerdas.omascreencast`) serves keybinds and scripts of the same
  user's shell session only; there is no network listener behind it.
- **Credentials on disk.** The server key (`~/.local/share/omascreencast/gamestream/key.pem`)
  is owner-only, and paired client fingerprints live in `clients.json` beside
  it.

## Data handling and attack surface

- **Local stream server.** The HLS server listens on the LAN IPv4 address on
  TCP **7236** (configurable) and serves only the init segment, playlist, and
  in-memory media segments. It sends `Access-Control-Allow-Origin: *` because
  Chromecast receivers require it, so every request must carry a fresh,
  unguessable 192-bit per-session token in the path (`/<token>/stream.m3u8`);
  any other path is a bare `404`. That keeps the live screen from other LAN
  hosts and from web pages the user visits. The token reaches the receiver
  over the Cast protocol, which is unauthenticated, so this defends against
  casual scanning and drive-by web pages, not an active LAN sniffer during
  session setup. The server is stopped when the session ends.
- **In-memory buffering.** Media segments are never written to disk. Only logs
  and opt-in debug dumps go to `~/.local/state/omascreencast/`, which is
  created `0700` with the files in it `0600`: they carry receiver addresses
  and device names, so they stay private to the owning user.
- **No user-code evaluation.** `monitors.lua` is parsed with a literal-only
  scanner. It is never executed or `eval`'d, so a hostile or malformed config
  cannot run code through the arranger. Every write is backed up first and
  validated before an atomic replace.
- **No secrets beyond the pairing identity.** Chromecast discovery and playback
  use the normal unauthenticated Cast protocol on the LAN. The GameStream
  identity is a locally generated certificate/key pair plus the paired-client
  fingerprints described above; nothing is sent anywhere else.

## Supported versions

Security fixes target the latest release (`v0.2.x`). Pre-release builds from
`main` are supported on a best-effort basis.

## Scope

Reports about the underlying projects (Hyprland, Quickshell, FFmpeg,
`wf-recorder`, `pychromecast`, `zeroconf`, Qt) should go to those projects.
Issues in how omascreencast invokes or exposes them are in scope.
