# Marketplace listing metadata

Copy for the Omarchy plugin marketplace and the project website. Keep the
manifest and this file in sync when the listing changes.

| Field | Value |
|---|---|
| **Name** | Omascreencast |
| **Plugin id** | `tech.alatcerdas.omascreencast` |
| **Version** | 0.2.0 |
| **Tagline** | Use your TV as an arrangeable virtual second monitor over GameStream/Moonlight or Chromecast. |
| **Category** | System |
| **Aliases** | `omascreencast`, `cast-monitor`, `virtual-monitor`, `network-monitor`, `display-arranger`, `moonlight`, `gamestream`, `sunshine` |
| **Tags** | `gamestream`, `moonlight`, `sunshine`, `chromecast`, `cast`, `monitor`, `display`, `hyprland`, `headless`, `virtual-output`, `screen-casting`, `arranger`, `rtp`, `wayland` |
| **Author** | Sam Ralial |
| **License** | MIT |
| **Kinds** | `bar-widget`, `service` |
| **Default bar section** | right |
| **Permissions** | `system.display` |
| **Requirements** | Omarchy Quattro (Hyprland + Quickshell), `ffmpeg` + VAAPI for GameStream; `wf-recorder`/`wl-screenrec` and Python 3 with `pychromecast` + `zeroconf` for the legacy Chromecast transport |
| **Screenshot** | [`preview.png`](../preview.png) (1200×675) |
| **Homepage** | <https://omascreencast.alatcerdas.tech> |
| **Mirror** | <https://brrrassica.github.io/omascreencast/> |
| **Source** | <https://github.com/brrrassica/omascreencast> |
| **Issues** | <https://github.com/brrrassica/omascreencast/issues> |
| **Install** | `omarchy plugin add https://github.com/brrrassica/omascreencast --enable` |

## Short description (≤ 160 chars)

> Serve a Hyprland headless output to Moonlight/GameStream (or a Chromecast) as a real second monitor — plus an arranger for every display. Userspace only.

## Long description

Omascreencast extends your desktop onto a **real Hyprland headless output** and
serves that output to your TV over the LAN. The 0.2.0 transport is
**GameStream/Moonlight**, hosted by the `omascreencastd` Rust daemon: the TV
discovers the host over mDNS, pairs with a PIN approved in the panel, and
launches a stream the host clamps to 1080p60 or 4K30 · 25 Mbps · H.264/HEVC 4:2:0 SDR. The
legacy **Chromecast** transport remains selectable until 0.3.0. The TV becomes a
second display you can position, resize, scale, rotate, mirror, or disable
alongside your physical monitors.

It includes a monitor arranger for all displays, a bar widget with clear
session state, trial/keep/revert layout changes, crash reconciliation, and a
fully rootless runtime. Input from the TV is discarded in 0.2.0.

## Security baseline checklist

- [x] No `sudo`, setuid helpers, or systemd units at runtime.
- [x] No install hooks (works with a clone-only `omarchy plugin add`).
- [x] No automatic firewall changes; the optional rule is documented.
- [x] No secrets, telemetry, or outbound connections beyond the local LAN.
- [x] User configuration is parsed literally and never evaluated.
- [x] Manifest validates and all entry points exist.
- [x] Symlink-free plugin folder.
- [x] MIT license + third-party notices.
- [x] Security policy with a private reporting path.

## Suggested marketplace copy

**What it does**
- Serves a genuine second display to a Moonlight/GameStream client (or a Chromecast) via a `HEADLESS-*` output.
- Arranges every display: drag, snap, mode, scale, rotation, disable, mirror.
- Keeps state honest: trials with auto-revert, crash reconciliation, idempotent teardown.

**Honest limitations**
- No input from the TV in 0.2.0 (the control channel is answered, input is discarded).
- GameStream targets sub-frame transport latency; the legacy Chromecast path is ~2 s glass-to-glass.
- The client chooses the mode; the host clamps it to 1080p60 or 4K30 · 25 Mbps.
- The GameStream inbound port set (TCP 47984/47989/48010, UDP 47999/47998/48000) must be reachable from the TV.
