# Omascreencast

An [Omarchy](https://omarchy.org) Quattro plugin that turns your TV into an **arrangeable virtual
second monitor** — and arranges every other display while it's at it. The 0.2.0 transport serves the
monitor to a **Moonlight/GameStream** client through the `omascreencastd` daemon; the legacy
**Chromecast** transport remains selectable until 0.3.0.

Unlike screen *mirroring*, omascreencast creates a Hyprland **headless virtual output**, extends your
desktop onto it, and streams *that output* to the TV. The TV becomes a real second display you can place,
resize, scale, rotate, mirror, or disable — alongside your physical monitors.

![Omascreencast panel: eDP-1 and a virtual HEADLESS-1 output arranged side by side, with one TV casting and another TV available](preview.png)

> **Status:** v0.2.5. GameStream (discovery, pairing, 4K/1080p streaming with HEVC or H.264, Opus
> audio), the legacy Chromecast pipeline, the virtual-monitor session and the monitor arranger are
> implemented. Audio was verified continuous on a 1080p60 stream in 0.2.2. Interop is verified against real Moonlight clients only where
> [`docs/protocol.md`](docs/protocol.md) says so; see [CHANGELOG.md](CHANGELOG.md) for the release
> history and [`plans/towards-0.2.0.md`](plans/towards-0.2.0.md) for the remaining gaps.

## What it does

- **Virtual network monitor** — a `HEADLESS-*` output enumerated by Hyprland and streamed to your TV.
- **GameStream host** — Moonlight on the TV discovers this machine over mDNS, pairs with a PIN you
  approve in the panel, and launches a stream. The client picks the mode; the host clamps it to
  1080p60 or 4K30 at 25 Mbps, and sends HEVC when the client can decode it, H.264 otherwise.
- **Monitor arranger** — position, resolution, scale, orientation, enable/disable, and mirror for all
  displays, virtual ones included. Live changes are **trials**: press **Keep** before the timeout or
  they revert automatically, and a layout that would hide every display is refused.
- **Rootless** — everything runs as your user. No `sudo`, no systemd unit. Casting needs one inbound
  firewall rule for the local stream port (or an already-open port); see Honest limitations.
- **Recoverable** — state is reconciled against Hyprland on every shell start; a crash or a bad layout
  cannot lock you out, and uninstall never leaves an orphaned headless output.
- **Standard install** — a plain Omarchy plugin: clone, validate, enable.

## Requirements

- Omarchy Quattro (Hyprland + Quickshell) on Arch. Verified on Omarchy 4.0.6 / Hyprland 0.56.2 /
  Quickshell 0.3.2.
- `hyprctl`, `ffmpeg`, and a VAAPI driver (all in the official Arch repos) for the GameStream path.
- For the legacy Chromecast path: `wf-recorder` (or `wl-screenrec`) and Python 3 with
  `pychromecast` and `zeroconf`.

Dependencies are resolved **without root**: the plugin prefers system-installed
`python-pychromecast` / `python-zeroconf`, and otherwise provisions a private venv under
`~/.local/share/omascreencast/venv` on first use (the panel's Doctor section exposes a
**Set up** action for this).

**Privilege statement:** omascreencast never runs `sudo`, `pkexec`, or `pacman`, never installs
a systemd unit, and never changes your firewall. The one optional `ufw` rule below is yours to
apply (or skip, if the port is already reachable). Full details, exact package names, and the
runtime state paths are in [`docs/dependencies.md`](docs/dependencies.md).

Optional, faster path (one-time, requires root):

```sh
sudo pacman -S python-pychromecast python-zeroconf wf-recorder ffmpeg
# optional zero-copy capture backend (preferred when installed):
# sudo pacman -S wl-screenrec
```

## Install

One copy-pastable script installs (or updates) the plugin, reloads the shell,
and sets up the GameStream host daemon. It is safe to re-run and needs no root.

```sh
PLUGIN_ID=tech.alatcerdas.omascreencast
PLUGIN="$HOME/.config/omarchy/plugins/$PLUGIN_ID"

# 1. Install from git, or update an existing copy (this keeps your settings).
if omarchy plugin list --json | grep -q "\"$PLUGIN_ID\""; then
  omarchy plugin update "$PLUGIN_ID" --yes
else
  omarchy plugin add https://github.com/brrrassica/omascreencast --enable --yes
fi

# 2. Reload the shell so the plugin loads and starts the daemon.
omarchy restart shell

# 3. Create the host identity (idempotent) and check the environment.
"$PLUGIN/bin/omascreencastd" identity
"$PLUGIN/bin/omascreencastd" doctor
```

`doctor` should report every check as `ok`. A port reported as in use just
means the daemon is already running. If a tool is missing, install the Arch
packages listed under Requirements (or the optional one-time `pacman` line
there), then re-run the script.

The two doctors cover different transports: `python3 scripts/bootstrap.py
doctor` checks the legacy Chromecast path and only its stream port (TCP 7236),
while the GameStream ports (TCP 47984, 47989, 48010 and UDP 47999, 47998,
48000) are reported by the Rust `omascreencastd doctor` alone.

For local development against this checkout:

```sh
omarchy plugin add file://$HOME/projects/omascreencast --enable --yes
```

## Quick start

1. **Install and enable** the plugin (above).
2. **Run the host daemon.** `omascreencastd serve` starts discovery, the HTTPS control server,
   RTSP, mDNS, and the panel sockets. From a checkout:
   `cd omascreencastd && cargo run -p osc-daemon -- serve`.
3. Open the panel from the bar's **Omascreencast** widget. The **GAMESTREAM** section shows the
   daemon state, pending pairing requests, the active stream, paired clients, and the host checks.
4. **Allow the GameStream ports once** if your firewall is enabled: TCP 47984, 47989, 48010 and
   UDP 47999, 47998, 48000. `omascreencastd doctor` reports exact conflicts; the daemon never
   changes it.
5. In Moonlight on the TV, discover this host, pair, and approve the PIN in the panel. Launching
   creates the `HEADLESS-*` output at the requested mode and streams it.
6. In **Displays & devices**, drag the virtual output next to a physical one so the cursor can
   reach it, then press **Keep** before the trial timeout. **Disconnect** removes the output
   and stops the stream cleanly.

The legacy Chromecast flow is unchanged: switch the transport to **Chromecast**, press
**Set up** if Python packages are missing, allow TCP 7236, then pick a device and press
**Use TV as monitor**.

## Troubleshooting

- **No Chromecast listed.** mDNS may be blocked or the TV may be on another VLAN/guest network.
  Use the panel's **Add by IP** manual entry, confirm both devices are on the same subnet, and
  check that `avahi`/mDNS is not filtered. `python3 scripts/cast_engine.py discovery` prints
  what discovery actually sees.
- **TV shows a black screen or keeps loading.** The receiver must be able to fetch the stream:
  verify the firewall rule for port 7236 (`sudo ufw status`), that the TV can reach your LAN IP,
  and that the stream server bound to that interface. Try `codec = h264` if the TV rejects HEVC.
  Details are in `~/.local/state/omascreencast/cast_engine.log`.
- **Moonlight connects, then drops after a few seconds.** Check `doctor` first, then the daemon
  log. A client that keeps asking for a new IDR is rejecting the video it receives; the log line
  `client requested an IDR` repeating every few seconds is the tell.
- **The cursor cannot enter the TV.** Hyprland clamps the pointer at the edge of the outermost
  output. Place the virtual output **adjacent** to a physical one (the arranger snaps it there),
  not in a detached position.
- **Latency is higher than expected.** On the Chromecast path ~2 s is the measured floor; the
  receiver's buffer dominates. Prefer `wf-recorder` (pinned short GOP), keep the bitrate moderate,
  and avoid software VP9. Sub-second latency is not a goal of the Chromecast path.
- **A layout change reverted itself.** Arrangement changes are trials. Press **Keep** before the
  countdown ends, or reapply the change.
- **"Set up" failed.** The private venv needs network access to install packages. Either retry
  when online or install the optional Arch packages (they take precedence).
- **Something feels stuck.** Run `python3 scripts/session.py status`, then
  `python3 scripts/session.py reconcile`. Both are safe and idempotent. A hung helper or a
  daemon reply that never arrives also recovers on its own now: the panel gives each session
  operation and in-flight daemon command 90 seconds, then kills/requeues it and reports the
  timeout instead of latching busy forever.

### TV disappears

The `dropPolicy` setting chooses what happens when the receiver drops off the network while
casting: **keep** the virtual monitor (default; the panel shows a Reconnect action) or
**remove** it. With auto-reconnect enabled, the old output is torn down and a new session is
retried automatically. A **keep** drop defers the removal by about 30 seconds (the reconnect
window) so a returning TV can pick the output back up; a **remove** drop tears it down right
away.

### Recovery

- **Bad layout / monitors.lua edit.** Every save backs up `~/.config/hypr/monitors.lua`
  (`*.omascreencast-<timestamp>.bak`) and writes atomically. If a generated file fails to
  re-parse it is never written. Restore the newest backup with:

  ```sh
  python3 scripts/display_config.py restore
  ```

- **Orphaned output or recorder after a crash.** Reconcile (also run automatically on shell start):

  ```sh
  python3 scripts/session.py reconcile
  ```

- **Full teardown** (idempotent; stops every owned stream and removes every owned output):

  ```sh
  python3 scripts/session.py teardown
  # or through the IPC surface:
  # omarchy-shell ipc call tech.alatcerdas.omascreencast teardown
  ```

  A `HEADLESS-*` output the plugin did not create is never touched; remove it manually
  with `hyprctl output remove HEADLESS-N` if you no longer need it.

## Honest limitations

- **No input from the TV in 0.2.0.** The GameStream control channel is answered, but input packets
  are discarded (D8), so the TV cannot move your cursor or type.
- **GameStream interop is still being verified.** HTTP discovery and `/serverinfo` match a captured
  Sunshine host, but pairing cryptography, the video payload header, and control opcodes are
  provisional until a real-client capture pins them; encrypted RTSP is offered but not honoured
  yet. [`docs/protocol.md`](docs/protocol.md) records exactly what is proven and what is not.
- **Latency depends on the transport.** GameStream targets sub-frame transport latency (the
  encoder dominates the budget) with a documented **≤ 100 ms** glass-to-glass goal on a wired LAN.
  Chromecast is a sink with a measured **~2 s** glass-to-glass delay on a 1080p-class TV receiver
  (plain HLS was ~4 s; the receiver's buffer dominates). See
  [`docs/performance.md`](docs/performance.md).
- **No EDID / hotplug.** The TV cannot report modes or wake the compositor; you pick mode and scale.
- **4K is a 30 fps ceiling here.** 60 fps is clamped to 1080p and below; above it the host caps at
  30 fps, because a 4K60 encode does not fit this class of hardware.
- **Cursor appears on the TV** when the virtual output is placed adjacent to a physical one
  (measured); otherwise the pointer is clamped at the edge and cannot reach it.
- **One inbound firewall rule is required** for the local stream port (or reuse an already-open
  port), so the receiver can fetch the stream from your machine.
- **Audio uses a dedicated sink.** GameStream creates a virtual sink named *Omascreencast Audio
  Sink*, makes it the session default and captures its monitor, so everything the desktop plays
  reaches the TV while your speakers stay quiet. The previous default sink is restored when the
  stream ends. A/V sync still needs a client to verify; the Chromecast path is video-only.
- **Two transports, one release.** Chromecast remains selectable in 0.2.0 and is removed in 0.3.0.
  Miracast/WFD and DLNA are out of scope.

## GameStream protocol

Omascreencast is the **host** side of the GameStream protocol that Moonlight clients speak
(Sunshine is another host implementation). The full exchange, port map, XML payloads, SDP,
RTP layout, control channel, and the honest interop status are in
[`docs/protocol.md`](docs/protocol.md).

```text
Moonlight                                    omascreencastd
   | mDNS browse _nvstream._tcp ----------------> | advertise (5353/udp)
   | GET /serverinfo ---------------------------> | plaintext 47989 / HTTPS 47984
   | pairing phases ---------------------------> | PIN approved in the panel
   | GET /launch -------------------------------> | create HEADLESS-*, clamp mode
   | <---------------- Gamesession, SessionUrl0 | rtsp://<host>:48010
   | RTSP DESCRIBE / SETUP / PLAY --------------> | capture -> VAAPI -> RTP
   | <----------------------- RTP video/audio --- |
   | <-------------- UDP control (47999) ------> | ping, loss stats, IDR, terminate
   | RTSP TEARDOWN or /cancel ------------------> | remove output, stop stream
```

The host advertises itself over mDNS, answers the control API over HTTPS, negotiates a
single video + Opus session over RTSP (HEVC preferred, H.264 fallback), and sends RTP paced to
the encoder bitrate. The TV's input is discarded in 0.2.0. Ports to allow inbound: TCP 47984,
47989, 48010 and UDP 47999 (plus the client-chosen RTP ports Moonlight uses, typically UDP 47998
and 48000).

## Develop

```sh
# validate the plugin folder + QML
omarchy plugin validate .
./scripts/lint.sh   # qmllint with the Quickshell `qs.*` module resolvable

# hot-reload after edits
omarchy-shell shell rescanPlugins

# python unit tests
python3 -m unittest discover -s tests -v

# everything CI runs: manifest, unit tests, headless pipeline smoke, validate, qmllint
./scripts/smoke.sh
```

### GameStream host

Work on the GameStream/Moonlight transport lives under [`omascreencastd/`](omascreencastd/) and
follows [`plans/towards-0.2.0.md`](plans/towards-0.2.0.md). That code is a **clean-room**
implementation; see [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) and
[`CONTRIBUTING.md`](CONTRIBUTING.md) before touching it.

Build and test the daemon with:

```sh
cd omascreencastd
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
cargo run -p osc-daemon -- identity   # create/load the server identity
cargo run -p osc-daemon -- doctor     # check ports, VAAPI, Wayland, Hyprland
cargo run -p osc-daemon -- serve      # advertise, pair, and stream
```

See [`omascreencastd/README.md`](omascreencastd/README.md) for the crate map and
the identity storage layout.

### M0 spike tooling

Throwaway tooling, not product code:

```sh
# HTTPS GameStream responder that advertises _nvstream._tcp and logs every request
python3 tools/m0-gamestream/fake_server.py \
  --log omascreencastd/tests/fixtures/m0/spike-capture.jsonl

# no TLS / no mDNS, ephemeral port (what the unit tests do)
python3 tools/m0-gamestream/fake_server.py --no-tls --no-advertise --port 0
```

The manual spikes (the real Sunshine oracle, FEC, video-only, wire capture) are
documented step by step in [`docs/m0-runbook.md`](docs/m0-runbook.md).
Captured protocol traces land in
[`omascreencastd/tests/fixtures/`](omascreencastd/tests/fixtures/README.md).

### Runtime state

Logs and opt-in debug dumps are written to `~/.local/state/omascreencast/`
(`cast_engine.log`, plus `debug/` when `stream --debug` is used). The HLS
segments themselves are buffered **in RAM** and never written to disk. For
LL-HLS the capture backend prefers `wf-recorder` because it can pin a short GOP
(one keyframe-aligned part per fragment); `wl-screenrec` remains the fallback
and can be selected explicitly. The VAAPI node is discovered from
`/dev/dri/renderD*`.

The active virtual-monitor session is tracked in the single source of truth
`~/.local/state/omascreencast/session.json` (atomic writes). The service
reconciles it against `hyprctl monitors` on startup: stale sessions, outputs we
recorded as ours, and outputs still targeted by one of our own `cast_engine.py`
processes are cleaned automatically. A genuinely foreign `HEADLESS-*` output is
only reported in the panel, so a display you created by hand is never removed
behind your back.

## Repository layout

```
manifest.json          # Omarchy plugin manifest (id: tech.alatcerdas.omascreencast)
Panel.qml              # bar-widget entry point + popup host (arranger + cast UI)
Service.qml            # headless service singleton: session state, discovery, recovery
Model.js               # pure JSON -> view-model helpers
preview.png / .svg     # marketplace/website screenshot (illustrative mockup)
scripts/
  bootstrap.py         # rootless dependency resolution (system pkgs -> private venv)
  cast_engine.py       # discovery + capture -> encode -> serve -> Chromecast (in-memory LL-HLS)
  display_config.py    # literal-only reader/writer for ~/.config/hypr/monitors.lua (arranger)
  session.py           # session-state tracking + orphan reconciliation
  lint.sh              # qmllint against the Quickshell `qs.*` modules
  smoke.sh             # release smoke: manifest, tests, headless pipeline, validate, lint
tests/                 # unittest suite, headless smoke, captured fixtures
docs/dependencies.md   # exact packages, provisioning, firewall, runtime state
docs/marketplace.md    # listing copy, tags/aliases, security baseline checklist
docs/performance.md    # measured latency/performance, wired vs Wi-Fi, subjective tests
docs/protocol.md       # GameStream/Sunshine protocol, ports, payloads, interop status
omascreencastd/        # Rust GameStream host daemon + crates
website/               # static content for omascreencast.alatcerdas.tech
.github/workflows/     # CI: Python tests + headless pipeline smoke
CHANGELOG.md           # release notes (v0.2.0)
SECURITY.md            # privilege model, stream exposure, private reporting
THIRD_PARTY_NOTICES.md # licenses of runtime dependencies
plans/                 # local-only roadmap (gitignored)
```

## Uninstall

Omarchy has no plugin-disable hook, so tear down any live session **before** removing the plugin:

```sh
python3 ~/.config/omarchy/plugins/tech.alatcerdas.omascreencast/scripts/session.py teardown
omarchy plugin remove tech.alatcerdas.omascreencast
```

`teardown` is idempotent and safe to run with no active session. If the plugin folder is already
gone, clean up manually:

```sh
pkill -f 'cast_engine.py stream' || true
hyprctl monitors all -j | jq -r '.[].name' | grep '^HEADLESS-' | xargs -r -n1 hyprctl output remove
```

Python packages and the private venv (if created) are left in place; remove `~/.local/share/omascreencast`
manually if desired.

## License

MIT — see [LICENSE](LICENSE). Runtime dependencies keep their own licenses; see
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). Security model and reporting:
[SECURITY.md](SECURITY.md).
