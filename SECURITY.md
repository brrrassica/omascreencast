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
- **Input is not accepted.** The control channel answers pings, loss stats,
  and termination, and discards input packets. This host cannot inject
  keystrokes or mouse events into your desktop.
- **No UPnP and no IP allow-listing.** The host is not exposed beyond the LAN,
  and authorisation is by pairing, never by source address.
- **Local operator socket.** Pairing approval, unpairing, session cancel, and
  doctor requests travel over a `0600` Unix socket in `$XDG_RUNTIME_DIR`; a
  remote client can never approve itself.
- **Credentials on disk.** The server key (`~/.local/share/omascreencast/gamestream/key.pem`)
  is owner-only, and paired client fingerprints live in `clients.json` beside
  it.

## Data handling and attack surface

- **Local stream server.** The HLS server listens on the LAN IPv4 address on
  TCP **7236** (configurable) and serves only the init segment, playlist, and
  in-memory media segments. It sends `Access-Control-Allow-Origin: *` because
  Chromecast receivers require it. The stream is **not authenticated** — anyone
  who can reach the port on your LAN can view the cast. Use it only on trusted
  networks; the server is stopped when the session ends.
- **In-memory buffering.** Media segments are never written to disk. Only logs
  and opt-in debug dumps go to `~/.local/state/omascreencast/`.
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
