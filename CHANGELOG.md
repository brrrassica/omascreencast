# Changelog

All notable changes to omascreencast are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.5] - 2026-12-30

Hardening release from the third self-audit pass: DBus/system integration,
cross-system trust boundaries, and the authorization matrix. Fifteen fixes,
each with regression tests (378 Python, 11 Node, 489 Rust). Two operator
surfaces change deliberately (see **Breaking changes**).

### GameStream daemon

- **A session belongs to the client that launched it.** `/launch` over the
  paired HTTPS API records the launcher's address, and while the session
  lives every RTSP method from another address (`OPTIONS`, `DESCRIBE`,
  `SETUP`, `PLAY`, `ANNOUNCE`, `TEARDOWN`) gets the same `404` an idle host
  answers with; control-channel pings and the media peer are only adopted
  from the owner's address. An unpaired host can no longer win the first-
  request pin and `PLAY` into the live screen.
- **Control commands are owner-gated.** Drop policy, reconnect and shutdown
  requests over the control channel are refused for anything but the
  session's owner.
- **Revocation is immediate.** `omascreencastd unpair` now reaches the
  running daemon over its IPC socket (falling back to the trust store when
  it is down), and removing a client cancels its live session.
- **The pairing PIN is not an online oracle.** The final pairing proof is
  capped at 5 wrong attempts before that pairing is rejected (8 pairings
  can be pending at once, each with a TTL).
- The daemon's state record is written `0600` and preserves unknown fields
  (`pid`, `updatedAt`) across daemon rewrites, so the panel no longer reads
  a record the daemon stripped.
- The control socket now uses the same stale-probe rule as the event
  socket, so a daemon restart cannot strand the panel on a dead socket.
- `omascreencastd doctor` reports *why* `hyprctl` failed instead of calling
  it missing.
- SIGTERM and SIGINT run the normal teardown (unmounting the output,
  clearing the session record) instead of dying mid-write. New dependency:
  `signal-hook`.

### Legacy Chromecast engine

- **The stream is served under a per-session token.** The HLS server keeps
  its wildcard CORS header (the receiver requires it), but every request
  must now carry a fresh unguessable 192-bit token in the path
  (`/<token>/stream.m3u8`); any other path is a bare `404`. A web page the
  user visits can no longer pull the live screen through CORS.
- **Private state.** `~/.local/state/omascreencast/` is created `0700` and
  the files in it (session records, stream/engine logs, debug dumps, lock
  file) `0600`; they carry receiver addresses and device names.

### CLI and IPC

- **Pairing secrets never appear in argv.** `omascreencastd pair --pin` is
  now a flag that reads the four-digit PIN from stdin (prompting on a TTY);
  `tv_remote.py pair` reads the code from stdin and its `--code` option is
  gone. argv is world-readable through `/proc`.
- **The Quickshell IPC target is namespaced.** `IpcHandler` moves from
  `omascreencast` to `tech.alatcerdas.omascreencast`, so it cannot collide
  with another plugin's target in the same shell.

### Panel

- The daemon transport now notifies on cast start, failure, and TV drop,
  matching what the legacy engine always did; the host daemon's stderr is
  surfaced as the failure notice instead of a bare exit code.
- **Casting inhibits idle and sleep.** While either transport reports a
  live cast, a `systemd-inhibit --what=idle:sleep` process holds the
  desktop's idle timer; hypridle no longer locks or suspends mid-cast.

### Breaking changes

- Keybinds and scripts must call the IPC target
  `tech.alatcerdas.omascreencast` (was `omascreencast`).
- `omascreencastd pair --pin` takes no value; the PIN is read from stdin.
  `tv_remote.py pair --code` is removed for the same reason.

## [0.2.4] - 2026-12-29

Hardening release from three complete self-audit passes: 44 fixes across
the plugin UI, the legacy Chromecast engine, and the GameStream daemon,
each with regression tests (341 Python, 9 Node, 444 Rust). No new
features; a healthy stream behaves as before.

### GameStream daemon

- **A wedged or dead encoder no longer freezes a session forever.** The
  capture thread now drains the encoder with a bounded teardown, a stall
  watchdog kills and restarts an encoder that stops producing frames
  (staying armed through slow starts), and a finished pipeline is treated
  as absent instead of blocking reconnects.

- **Stuck and hostile clients recover.** A client that accepts RTSP but
  never connects is detected and its session freed; idle control
  connections are capped; lost frames are recovered with a bounded
  IDR-restart and media re-pinning after a disconnect; RTP timestamps stay
  monotonic across reconnects.

- **Pairing and crypto tightened.** The client certificate is anchored
  only after the proof verifies, salts are capped, a client may only
  unpair itself, control-channel replays are rejected, and a failed
  pairing proof now tells the panel instead of failing silently.

- **Housekeeping.** mDNS registration is observed and re-announced with
  backoff on failure, FEC counters and control payload lengths are
  clamped, the IPC layer no longer steals a live socket and bounds
  subscriber writes, HTTP requests are method-validated, and the
  stale-probe window arithmetic is documented correctly.

### Plugin UI (Service/Panel/Model)

- **Operations can no longer latch forever.** Watchdogs bound session,
  display and pairing operations (90 s ops, 380 s pairing, 30 s remote
  keys) and kill wedged helper processes; silent process deaths recover;
  stdout/exit result races are ordered explicitly.

- **The bar and panel tell the truth.** An active Moonlight session now
  drives the bar state and elapsed timer instead of rendering as idle;
  remote key sends that cannot complete surface a notice instead of
  dropping presses; discovery failures retry with a bounded series that
  manual restarts cannot accidentally lift.

- **Pairing requests are honest.** The pending list refreshes on a 30 s
  cadence against the 300 s TTL, approved-but-uncompleted requests show
  "Waiting for TV…", a rejected PIN clears the field with an error, and
  list refreshes no longer steal focus or typed PINs.

- **Settings and first-run are protected.** A popup's first save can no
  longer write a partial entry over the user's tuned settings, a crashed
  dependency check no longer blocks the panel forever, setup failures are
  surfaced explicitly, the daemon respawn loop is bounded, and switching
  away from the legacy transport stops a live cast instead of orphaning
  it.

- **The TV remote is resilient.** The remote is transport-gated, an
  in-flight pairing is cancelled before switching targets, pairing and
  key sends are cancellable, and typed fields no longer double-handle
  keys.

### Legacy Chromecast engine

- **Pipeline failures are terminal and diagnosable.** A corrupt or
  truncated fMP4 box now raises a terminal error (error phase + encoder
  terminate) instead of silently stopping the drain and wedging the
  capture; capture stderr is kept in `capture.log` and surfaced in the
  error detail; a missing Wayland environment fails fast with a clear
  message.

- **Resource bounds.** HLS keep-alive connections time out and error
  responses (including 404s) carry CORS headers; a stop during the ~50 s
  startup is honoured instead of leaking the pipeline; a receiver whose
  Cast channel dies is noticed via connection status instead of encoding
  into the void.

- **Corrections.** `wl-screenrec --bitrate` is now converted to the
  bytes/s unit it expects (it was passing bits/s values, capping at an
  eighth of the intent); the blocked-reload wait path is covered by
  tests; the stream log is bounded and truncation-safe; session identity
  and ownership checks run ahead of destructive steps; failures report
  honestly as `stopped` or `error`.

### Packaging and docs

- Manifest, README and packaging aligned with shipped behavior; the
  smoke harness and test suites no longer touch real user state or the
  network.

## [0.2.3] - 2026-12-17

TV capability release: 1440p60 and 4K30 ceilings with per-mode bitrate
tiers, single-reference HEVC with GPU colour conversion above 1080p, and
a fix for the black screen the first TV-caps build showed on 1080p60.

### Fixed

- **Black screen on 1080p60 with the TV-caps build.** The HEVC tuning
  commit added `-slices 4` to spread a frame across the TV's decoder
  cores, but the access-unit assembler groups NALs by assuming every VCL
  NAL starts a new picture, so each frame hit the wire as four access
  units sharing one RTP timestamp. Moonlight reads the repeats as
  retransmissions and drops them, leaving the client waiting forever for
  a frame it can decode. The flag is removed and a regression test keeps
  the encoder output single-slice.

- **Duplicate RTP timestamps when the encoder outruns the compositor.** A
  compositor copy that finishes between presents returns the frame that
  was already sent, stamped with the same present time; encoding it again
  put two frames on the wire under one timestamp and Moonlight dropped
  the repeat. Once the capture pipeline got fast enough this happened on
  most frames. The capture loop now recycles the buffer and waits for the
  next present instead, sending anyway only after two seconds of
  unchanged stamps so a quiescent compositor cannot freeze the stream.

- **`/serverinfo` reports `MaxLumaPixelsHEVC`.** Moonlight decides whether the
  host can encode HEVC from this field and drops HEVC from the codecs it offers
  when it is missing or zero, however the SDP and `ServerCodecModeSupport`
  describe the host. It now carries `1869449984`, the same sentinel Sunshine
  sends while HEVC is enabled, so a client with a working HEVC decoder
  negotiates HEVC instead of silently falling back to H.264.

### Changed

- **Capture buffers are recycled instead of reallocated every frame.** The
  shared-memory backend used to fill a fresh 8 MiB `Vec` for every frame and
  the pipeline immediately copied it again for the encode thread. The capture
  now hands its read buffer to the encoder and takes it back once the pixels
  are in the encoder pipe, so a steady stream reads into the same one or two
  allocations and skips the extra full-frame copy. On a 1080p run this cut the
  capture-and-convert cost from 9.0 ms to 6.8 ms of CPU per frame.

- **Colour conversion uses at most four workers.** `bgra_to_nv12` spawned one
  scoped thread per core per frame, so on a 16-thread laptop the spawn and join
  overhead cost more CPU than the conversion itself (7.6 ms versus 3.9 ms of
  CPU per 1080p frame) for no wall-clock gain. Four workers keep the ~1.1 ms
  wall time and leave the rest of the machine to the encoder and audio.

- **The encoder pipe is grown to 1 MiB** where the kernel allows it. A 1080p
  NV12 frame is 3.1 MiB, so the default 64 KiB pipe turned one frame into
  dozens of `write` syscalls and reader wakeups; the larger pipe needs three
  writes and keeps the encode thread from blocking on a nearly empty pipe.

## [0.2.2] - 2026-12-17

Audio reliability release: stutter-free Opus on long 1080p60 streams, a
daemon that the panel can always stop and restart, and lower audio/video
latency.

### Fixed

- **Start/stop survives a shell restart.** A daemon that outlived Quickshell is
  reparented and invisible to the panel's child handle, so toggling GameStream
  off left it running and toggling back on could not take it over. The control
  socket now exposes `shutdown`, the panel asks whoever owns the socket to
  exit, and a supervisor timer starts the daemon whenever GameStream is
  selected and no socket answers.

- **No audio on Moonlight.** Three host-side bugs silenced the audio stream.
  Audio RTP packets set the marker bit, and Moonlight reads the second header
  byte as a whole payload type, so `0xE1` did not match `97` and every packet
  was discarded; the marker is now clear. The host also encoded 20 ms Opus
  frames while Moonlight sizes its decoder from `x-nv-aqos.packetDuration`
  (5 ms by default) and libopus rejects a longer packet with
  `OPUS_BUFFER_TOO_SMALL`; the encoder now follows the announced duration.
  Finally, Moonlight sets `NVFF_AUDIO_ENCRYPTION` in its ANNOUNCE and drops
  every packet it cannot decrypt. The host now AES-128-CBC encrypts each Opus
  frame with the `rikey`/`rikeyid` from `/launch`, padding per packet and using
  the same per-sequence IV as Sunshine.

- **New stream displays land on the right.** The `HEADLESS-*` output is placed
  immediately right of the internal panel with its bottom edge aligned to the
  panel's, instead of at Hyprland's diagonal `auto` position. Scale and
  rotation of the panel are respected, and headless outputs are never used as
  the anchor.

- **Legacy session records are cleaned up.** A `session.json` written by an
  older install used `output` and omitted `mode`; the daemon treated it as
  corrupt and skipped startup reconciliation, leaving disconnected
  `HEADLESS-*` displays behind. The record is now read in both shapes so the
  stale output is removed on the next start.

- **Audio no longer stutters on long streams.** The sink monitor follows the
  PipeWire graph clock, which runs a percent or two slower than the wall clock
  on a busy machine. Opus therefore produced slightly fewer than 200 frames a
  second while the RTP timestamps still advanced at 48 kHz, so the client's
  small queue drained and underran every few hundred milliseconds. The capture
  now uses wall-clock timestamps plus `aresample=async=1`, which keeps the
  delivered sample rate equal to real time and removes the drift.

- **Audio no longer crackles.** Opus was encoding variable-bitrate frames, but
  Moonlight reassembles audio into fixed-size FEC shards and discards a packet
  whose length differs from its block, logging `Audio block size mismatch`
  and `Audio FEC has been disabled` — an audible click per block. libavformat
  also buffered 32 KiB of Ogg (seconds of audio) before writing to the pipe,
  so the client received audio in bursts that overflowed its queue. Encoding
  is now CBR (`-vbr off`) and each page is flushed as it is produced, with a
  1 KiB capture fragment; the client receives one constant-size frame every
  5 ms with no FEC errors or dropped packets.

### Changed

- **Audio is prioritised over video.** To keep audio out of the way of the
  video pipeline under load, the capture/encode threads and video `ffmpeg`
  child are lowered to nice 10, and the audio thread asks for nice −5
  (best-effort). The audio socket is marked DSCP EF with a small send buffer;
  video is marked AF41 with a larger one.

- **Lower end-to-end latency.** VAAPI now runs with `-async_depth 1` instead
  of queuing two frames, and the video pacer's keyframe bucket dropped from
  one second to 300 ms so a large IDR cannot hold up audio or starve the
  decoder for a full second.

## [0.2.1] - 2026-12-16

Patch release on top of 0.2.0: higher modes, HEVC, stream-scoped audio, and
the fixes gathered since.

### Added

- **4K streaming.** The GameStream host accepts modes up to 3840x2160 and
  clamps them to 1080p60 or 4K30 at 25 Mbps (60 fps is only sustained up to
  1080p). Colour conversion runs on the GPU video processor and BGRA is
  converted to NV12 in-process before the encoder pipe.

### Changed

- **HEVC by default, H.264 as fallback.** The host advertises HEVC Main
  alongside H.264; the client picks what it can decode and announces its
  choice, and keyframe detection understands both codecs.
- **Audio routing.** A stream now creates its own PipeWire sink,
  *Omascreencast Audio Sink*, makes it the session default and captures its
  monitor, instead of muting the host's sink. The previous default is
  restored when the stream ends.

### Fixed

- **HEVC streams were rejected by the client.** Access units were grouped with
  H.264 NAL rules, so the picture after an HEVC keyframe was glued to it and
  HEVC SEI NALs were mistaken for filler. Moonlight discards such a keyframe
  and keeps requesting a new IDR until the session drops; the codec's own
  6-bit NAL type is now used for grouping and filler detection.
- **First-time Google TV pairing.** `tv_remote.py pair` now generates the
  client certificate via `async_generate_cert_if_missing()` before connecting
  and reports unreachable TVs / cert errors as JSONL `error` events instead of
  crashing with a raw traceback on a fresh install.
- **Pairing-code stdin timeout.** The documented 120 s deadline
  (`PAIRING_CODE_TIMEOUT_SECONDS`) is now enforced with `asyncio.wait_for`, so
  `pair` emits its `timeout` error event instead of blocking forever when no
  code is entered.

## [0.2.0] — 2026-12-07

### Added

- **GameStream host for Moonlight clients (`omascreencastd`).** A clean-room
  Rust daemon that advertises `_nvstream._tcp`, serves the GameStream HTTPS
  control endpoints, pairs clients with a PIN, creates the `HEADLESS-*` output
  at the client-requested (clamped) mode, and streams the output back over
  RTSP/RTP: `wlr-screencopy` shared-memory capture, an `ffmpeg` VAAPI H.264
  child, RTP packetisation, and a token-bucket pacer. The panel gains a
  GAMESTREAM section (transport switch, pairing approval, session card,
  paired-client unpair, host checks).
- **Crash-safe session reconciliation.** `session.json` is written atomically
  and reconciled at startup, so an output left by a crash is removed while a
  foreign `HEADLESS-*` output is only reported.
- **`omascreencastd doctor`.** Checks identity, the GameStream port set,
  VAAPI, FFmpeg, Wayland, Hyprland, and the data directory; the panel shows the
  same report over IPC.
- **Google TV remote in the panel.** Each discovered device row gains a remote
  button that opens a REMOTE section: a D-pad plus Back/Home/Power over the
  Android TV Remote protocol v2 (`scripts/tv_remote.py`, the protocol the
  Google TV app speaks, with the on-TV code pairing flow driven from the
  panel), and volume/media keys over the Cast receiver (`cast_engine.py
  remote`) so they also work for plain Chromecasts. The optional
  `androidtvremote2` module is installed by `bootstrap.py provision` and
  reported as `remoteOk` by `doctor` without gating discovery. Per-device
  client identities persist under `~/.local/state/omascreencast/remote/`.

### Changed

- The plugin reports **0.2.0**, aligning with the GameStream daemon version.
- **GameStream is the default transport.** The Chromecast transport remains
  selectable and is scheduled for removal in 0.3.0.
- `serve` binds the address on the interface carrying the default route and
  preflights the whole GameStream port set before starting.

### Fixed

- **Monitor edits rewrote expression-valued fields.** `_rewrite_call()` replaced
  every requested field whether or not its current value was a literal, so
  editing any property of a rule containing `scale = omarchy_monitor_scale`
  silently flattened the expression to a number. Non-literal fields are now
  skipped and reported as `preserved` by `save`, and the panel notifies which
  fields were left untouched. A rewrite that only targets expression fields is
  a no-op instead of an unnecessary write.

## [0.1.2] — 2026-11-03

Version-consistency release: everything that landed after 0.1.1, and the version
bump that release commit left behind. `manifest.json`, `Service.qml` and the
documentation now report 0.1.2 consistently.

### Fixed

- **HLS ring buffer leaked memory.** `add_segment()` pruned `seg_order` once it
  exceeded `keep_segments` but left the evicted segment's payload in
  `self.segments`, so full segment bytes accumulated for the life of the
  process. Evicted payloads are now dropped, keeping retained memory bounded.
- **Invalid Lua when appending to `monitors.lua`.** `_rewrite_call()` inspected
  raw text before the closing brace, so a trailing comment after a comma hid
  the existing separator and produced an extra comma. Fields are now inserted
  at the end of the last parsed entry with comment-aware separator detection.
- **Dropped fields on commented rules.** `_split_top_level()` skipped comments
  while `_find_assignment()` searched raw text, so a field following a comment
  was lost and re-appended as a duplicate. Parsing now works on
  length-preserving comment-masked text, keeping offsets valid.
- **Saving through a symlinked config replaced the symlink.** `_atomic_write()`
  created its temp file beside the link and `os.replace()` swapped the link
  itself. Writes, `chmod`, `fsync` and backups now resolve and act on the real
  target, so the symlink survives.
- **“Set up” looked like it had failed.** The rootless bootstrap's `provision()`
  returned its pre-install check snapshot; it now returns the post-install
  `doctor()` report plus `provisioned`/`reason`.

### Added

- **Reworked display arranger.** The plugin panel now shows every physical and
  virtual output as numbered, draggable cards on one shared-scale canvas, with
  edge snapping and an **Identify** flash. Selecting a display opens a detail
  card with resolution and refresh rate, scale, orientation, extend/mirror
  mode, and a **Turn off/Turn on** action, plus Apply (trial) and Save
  (`monitors.lua`). No separate application is required.
- **Tracked virtual-output modes.** A bare headless output defaults to scale 2,
  and `availableModes` lists only 1920x1080@60 even though 1600x900, 1280x720
  and 1024x768 are accepted. `monitorModes()` now offers the known-good modes
  for virtual outputs, while physical displays keep only their reported modes.

## [0.1.1] — 2026-10-30

Latency and performance release.

### Added

- **Tracked performance report.** [`docs/performance.md`](docs/performance.md) records the
  wired-Ethernet re-measurement (0.37 ms RTT, TTFF, fetch cadence), the LL-HLS-vs-plain-fMP4
  comparison, and the subjective glass-to-glass observations and method.

### Fixed

- **Cast takeover.** A native receiver app (e.g. Spotify) could own the cast
 session and silently swallow the media `LOAD`. The engine now launches the
 Chromecast Default Media Receiver (`CC1AD845`) before casting.
- **Startup aborted during `LOAD`.** `block_until_active()` only waits for the
 receiver app, not the media; the engine treated the initial `IDLE` as a
 failure. It now waits for `PLAYING`/`BUFFERING`.
- **10 s mDNS penalty with a manual IP.** `--host` connects directly first;
 discovery is only a fallback.

## [0.1.0] — 2026-10-30

First public release. A Chromecast-capable TV becomes an arrangeable Hyprland
virtual output, streamed over the LAN, plus a monitor arranger for every
connected display. Userspace only.

### Added

- **Virtual network monitor.** `session.py create` asks Hyprland for a
  `HEADLESS-*` output, places it to the right of the primary display, and casts
  it. `remove` is idempotent; reconciliation on shell start cleans stale
  sessions without ever deleting a `HEADLESS-*` output the plugin did not
  create.
- **Capture → encode → serve → cast pipeline.** `wf-recorder`/`wl-screenrec`
  capture, VAAPI H.264/HEVC encoding (H.264 when the receiver is unknown, VP9
  software fallback, AV1 experimental/off), an **in-memory** LL-HLS fMP4
  packager with a bounded ring buffer, and a LAN-bound HTTP server with the
  CORS headers receivers require.
- **Low-latency tuning.** Disabled B-frames, a short keyframe-aligned GOP,
  0.5 s parts, LL-HLS tags, blocking playlist reload, and fast first-frame
  startup. Measured floor: roughly **2 s** glass-to-glass.
- **Monitor arranger for all displays.** Drag-to-position with edge snapping,
  mode/scale/orientation/disable/mirror controls, live `hyprctl eval` apply,
  and safe persistence with a backup + literal-only parser + atomic write.
- **Trial / Keep / Revert.** Arrangement changes auto-revert on timeout; a
  layout that would leave no visible output is refused.
- **Usability.** Bar widget states (idle / discovering / connecting / casting /
  error), panel with displays and devices, manual IP entry, desktop
  notifications, an IPC surface (`start`, `stop`, `status`, `refresh`,
  `teardown`), settings, and hotplug handling while casting.
- **Rootless dependency bootstrap.** System packages first; otherwise a private
  venv under `~/.local/share/omascreencast/venv`, with a Doctor UI and a
  one-click **Set up** action. No `sudo`, no install hooks, no automated
  firewall changes.
- **Release engineering.** `scripts/smoke.sh` (manifest + unit tests + headless
  pipeline smoke + `omarchy plugin validate` + `qmllint`), a headless
  synthetic-source pipeline test, GitHub Actions CI, marketplace listing copy,
  a static website, and third-party notices.

### Security

- Literal-only parsing of `~/.config/hypr/monitors.lua`; user Lua is never
  evaluated. Every write is backed up and validated before an atomic replace.
- The stream server serves only in-memory segments and is stopped with the
  session. It is unauthenticated by design (Chromecast requires no auth); see
  [SECURITY.md](SECURITY.md).
- No telemetry, credentials, or non-LAN connections.

### Known gaps

Tracked openly for v0.1.x and later:

- **Hardware verification on real receivers** is still being completed for
  codec negotiation (HEVC vs H.264) and end-to-end playback. The safe H.264
  default covers unknown receivers.
- **Capture-backend benchmark** (`wf-recorder` vs zero-copy `wl-screenrec`) is
  not finalised; `wf-recorder` is the default because it pins the GOP the
  packager assumes, and `wl-screenrec` remains the fallback.
- **Second-GPU render-node validation** is untested; the engine discovers
  `/dev/dri/renderD*` rather than hardcoding a node.
- **Audio is not included.** It is the first item of v0.1.x (M8).
- **Chromecast only.** Miracast/WFD and DLNA are out of scope for v0.1.0.

### Install

```sh
omarchy plugin add https://github.com/brrrassica/omascreencast --enable
```

See the [README](README.md) for prerequisites, the quick start, and
troubleshooting.
