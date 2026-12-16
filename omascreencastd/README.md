# omascreencastd

The 0.2.0 GameStream host: a Moonlight-compatible replacement for the Chromecast
transport. This crate tree is the Rust engine described in
[`../plans/towards-0.2.0.md`](../plans/towards-0.2.0.md) §2.

**This is a clean-room implementation.** Do not copy, transcribe, or paraphrase
Sunshine or any other GPL GameStream implementation. See
[`../THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md) and
[`../CONTRIBUTING.md`](../CONTRIBUTING.md) before touching this tree.

## Status

| Crate | Purpose | Landed in |
|---|---|---|
| `gs-proto` | Wire constants, endian helpers, packed structs, XML/JSON DTOs, IPC events | M1-T2, M1-T10 |
| `gs-crypto` | Certificate identity, pairing state machine, trust store | M1-T3, M1-T4/T8 (partial) |
| `gs-http` | GameStream HTTPS server, routing, discovery, pairing endpoints | M1, M2 |
| `gs-rtsp` | RTSP parser/serialiser, SDP, provisional `rtspenc` framing | M2 |
| `gs-stream` | Control channel, RTP video/audio packetisation, pacer | M3, M5 |
| `gs-mdns` | `_nvstream._tcp` advertisement | M1-T9 |
| `gs-capture` | `wlr-screencopy` shared-memory and DMA-BUF/GBM backends | M3 |
| `gs-encode` | ffmpeg VAAPI H.264/HEVC, Annex-B splitter, Opus demux | M3, M5 |
| `osc-daemon` | Session manager, state, IPC, control socket, RTSP pipeline, CLI | M1-M6 |
| `xtask` | Release and fixture helpers | scaffold |

The protocol subset this workspace implements is documented in
[`../docs/protocol.md`](../docs/protocol.md), including which parts are verified
and which are still provisional.

## Toolchain

- Pinned in [`rust-toolchain.toml`](rust-toolchain.toml): `1.99.1`.
- MSRV floor declared in [`Cargo.toml`](Cargo.toml): Rust `1.85` (edition 2024).
- Workspace lints forbid `unsafe_code` and warn on missing docs and `Debug`
  impls; CI turns warnings into errors.

## Commands

Run from this directory (the workspace root):

```sh
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
cargo build --all-features
cargo run -p osc-daemon -- identity   # create/load the server identity, print fingerprint
```

`cargo xtask` is wired up for release and fixture helpers; it currently prints
its own roadmap.

## Identity storage (D9)

The server certificate and key live outside the plugin folder, under
`$XDG_DATA_HOME/omascreencast/gamestream/` (`~/.local/share/...` when
`XDG_DATA_HOME` is unset):

| File | Mode | Contents |
|---|---|---|
| `cert.pem` | `0644` | Self-signed RSA-2048 server certificate |
| `key.pem` | `0600` | Matching private key |

The identity is generated once on first run and never silently regenerated: an
incomplete pair (one file present) is an error, because replacing half of it
would invalidate every paired client.

`clients.json` (M1-T8) sits beside them, mode `0600`, holding one record per
paired client keyed by the SHA-256 fingerprint of its certificate. Every read
fails closed: a corrupt file is an error rather than an empty store (an empty
store would silently un-pair everyone), and an individual malformed record is
quarantined and skipped rather than trusted. Inspect and remove entries with:

```sh
omascreencastd clients          # id, name, address, fingerprint
omascreencastd unpair <id>      # idempotent
```

## IPC socket (M1-T10)

The daemon publishes newline-delimited JSON events on
`${XDG_RUNTIME_DIR}/omascreencast/daemon.sock`, mode `0600`, as described in
plan §5.1. It is a **one-way notification stream**.

Operator commands from the panel (pair approval, daemon start/stop, drop
policy, doctor, clients/unpair, session cancel) use a second local socket,
`${XDG_RUNTIME_DIR}/omascreencast/control.sock`, also mode `0600`. Remote
Moonlight clients still use HTTPS, where the same pairing checks apply.

A stale socket from a crashed daemon is detected by attempting a connection and
replaced; a socket that is actually being served is refused rather than stolen.
Each subscriber gets a bounded queue, so a panel that stops reading is
disconnected instead of growing daemon memory.

## Pairing (M1-T4, partial)

[`crates/gs-crypto/src/pairing/`](crates/gs-crypto/src/pairing/) implements the
protocol shell: the four phases, explicit out-of-order rejection, a five-minute
TTL with a bounded pending store, PIN validation, and the `pairing_pending` /
`pairing_result` IPC events from plan §5.1.

The **byte-level** KDF and challenge construction are deliberately behind the
`PairingCrypto` trait. `ReferenceCrypto` is a provisional, self-consistent
implementation used to exercise the state machine in tests; it is **not**
expected to interoperate with Moonlight. The M0 trace corpus (M0-T5) pins the
real bytes, at which point a production implementation replaces it without
touching the state machine.
