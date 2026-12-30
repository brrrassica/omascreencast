# GameStream / Sunshine protocol

Omascreencast is a GameStream **host**. The protocol is the one NVIDIA's
GameStream used and that [Sunshine](https://github.com/LizardByte/Sunshine)
implements on the host side and [Moonlight](https://moonlight-stream.org/)
implements on the client side. `omascreencastd` speaks the subset a Moonlight
client needs to discover a host, pair, launch a session, negotiate RTSP, and
receive H.264 or HEVC video and Opus audio.

This document describes that subset, the ports it uses, and what is
**verified** versus **provisional**. The daemon is a clean-room implementation:
see [`THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md).

> **Interop status.** The HTTP and discovery behaviour was captured from a real
> Sunshine host and is replayed in the golden-trace tests. Pairing
> cryptography, the GameStream video payload header, control-channel opcodes,
> and encrypted RTSP are provisional until a real-client capture pins them, so
> a stock Moonlight client is not yet expected to complete every leg. The
> table at the end of this document is the honest summary.

## Roles and ports

| Plane | Transport | Port | Who binds | Purpose |
|---|---|---|---|---|
| mDNS | UDP | 5353 | host | Advertises `_nvstream._tcp` with the HTTPS port. |
| Discovery HTTP | TCP | 47989 | host | Plaintext `/serverinfo` and the routes that do not need trust. |
| Control HTTPS | TCP | 47984 | host | TLS control API: pairing, launch, resume, cancel, unpair. |
| RTSP | TCP | 48010 | host | `DESCRIBE`/`SETUP`/`PLAY`/`ANNOUNCE`/`TEARDOWN` for the session. |
| Control channel | UDP | 47999 | host | Opcode channel for liveness, loss stats, keyframe requests, termination. |
| Video RTP | UDP | client-chosen (Moonlight typically 47998) | client asks, host sends | H.264 or HEVC access units. |
| Audio RTP | UDP | client-chosen (Moonlight typically 48000) | client asks, host sends | Opus frames. |

The video and audio ports are the **client's**: Moonlight sends
`Transport: RTP/AVP/UDP;unicast;client_port=...` in `SETUP`, and the host replies
with its own ephemeral `server_port`. `47998` and `48000` are the conventional
client values, not ports the host reserves. The control channel is host-bound
UDP `47999`.

## End-to-end flow

```text
Moonlight                                   omascreencastd
   | mDNS browse _nvstream._tcp ----------------> | advertise (5353/udp)
   | GET /serverinfo ---------------------------> | plaintext 47989 and HTTPS 47984
   | GET /pair, /clientchallenge,                 |
   |     /serverchallengeresp,                    | pairing state machine
   |     /clientpairingsecret ------------------> | PIN approved in the panel
   | GET /launch -------------------------------> | create HEADLESS-*, clamp mode
   | <---------------- Gamesession, SessionUrl0 | rtsp://<host>:48010
   | RTSP DESCRIBE -----------------------------> | SDP (video + Opus, HEVC marker)
   | RTSP SETUP streamid=0 / streamid=1 --------> | bind UDP media sockets
   | RTSP PLAY ---------------------------------> | capture + encode + RTP
   | <----------------------- RTP video/audio --- |
   | <-------------- UDP control (47999) ------> | ping, loss, IDR, terminate
   | RTSP TEARDOWN or /cancel ------------------> | remove output, stop stream
```

## Discovery

The host publishes `_nvstream._tcp.local.` over mDNS. The service instance name
is the hostname, the A record is `<hostname>.local.`, and the advertised port is
the HTTPS control port (`47984`). Moonlight filters hosts on the TXT records, so
they are built from the same inputs as `/serverinfo`:

| TXT key | Value |
|---|---|
| `txtvers` | `1` |
| `version` | Server feature version (`GfeVersion`). |
| `hostname` | Host name shown in the client list. |
| `uuid` | Stable host id, equal to `/serverinfo`'s `uniqueid`. |
| `appversion` | Protocol version, equal to `/serverinfo`'s `appversion`. |
| `GfeVersion` | Server feature version. |
| `ht` | `1` |
| `IsPrerelease` | `0` |

The daemon advertises; it does not browse. The TV is the client, so there is no
receiver-discovery path in the GameStream transport.

### Plaintext discovery listener (47989)

A captured Sunshine host answers `GET /serverinfo` on `47989` over plaintext
HTTP with **no client certificate**, and returns a bare
`<root status_code="404"/>` for paths it does not serve. Moonlight reads
discovery from here and then switches to `47984` for pairing and sessions.

`omascreencastd` follows that split. The plaintext listener serves
`/serverinfo` plus the routes that are open to an unpaired client
(`/applist`, `/getservercert`, and the pairing phases). Session routes
(`/launch`, `/resume`, `/cancel`, `/unpair`) are not reachable there. Pairing is
unauthenticated by construction on both planes: the PIN is its authentication,
and a client certificate is only trusted after the proof exchange succeeds.

## Control API (HTTPS 47984)

### Transport and trust

The TLS identity is a self-signed RSA-2048 certificate and key generated on
first run under
`$XDG_DATA_HOME/omascreencast/gamestream/` (`~/.local/share/...` by default).
The client presents its own certificate; the server records its SHA-256
fingerprint and authorizes each route against the trust store in
`clients.json` (mode `0600`). Routes that an unpaired client needs are open;
everything that touches a session or the paired-client list requires a trusted
fingerprint.

### XML envelope

Control endpoints answer XML, wrapped in a `<root>` element with an in-body
status code:

```xml
<?xml version="1.0" encoding="utf-8"?>
<root status_code="200">...</root>
```

The HTTP status stays `200` even for a protocol-level failure; the client reads
`status_code` from the body. An unknown path is a bare
`<root status_code="404"/>`.

### Routes

| Method | Path | Needs a paired client | Purpose |
|---|---|---|---|
| GET | `/serverinfo` | no | Host capabilities and pairing state. |
| GET | `/applist` | no | Advertised apps. |
| GET | `/getservercert` | no | Host certificate, hex-encoded PEM in `<plaincert>`. |
| GET | `/pair` | no | Start pairing (also serves the first phase when `phrase=getservercert`). |
| POST | `/clientchallenge` | no | Pairing phase 1: client challenge. |
| POST | `/serverchallengeresp` | no | Pairing phase 2: client fetches the server challenge response. |
| POST | `/clientpairingsecret` | no | Pairing phase 3: client proof and certificate. |
| GET | `/unpair` | yes | Remove one paired client by id. |
| GET | `/launch` | yes | Create the virtual output and return the RTSP URL. |
| GET | `/resume` | yes | Resume the paused session. |
| GET | `/cancel` | yes | Tear the session down. |

### `/serverinfo`

The response carries the fields Moonlight uses before it shows a host or a
launch button:

| Element | Meaning | Current value |
|---|---|---|
| `hostname` | Name in the client list. | Machine hostname. |
| `appversion` | Protocol version. | `7.1.431.-1` |
| `GfeVersion` | Server feature version. | `7.1.431.0` |
| `uniqueid` | Stable host id derived from the certificate. | Per identity. |
| `HttpsPort` | Control port. | `47984` |
| `ExternalPort` | Plaintext HTTP port for a remote client (Sunshine extension). It is the HTTP discovery port, **not** `HttpsPort`. | `47989` |
| `mac` | Host MAC address. | Machine MAC. |
| `LocalIP` | LAN address the client should use. | Default-route address. |
| `ServerCodecModeSupport` | Codec capability bitmask. | `257` (H.264 + HEVC Main 8-bit). |
| `PairStatus` | `0` with no paired clients, `1` once at least one is paired. | Live trust-store state. |
| `currentgame` | Running app id, `0` when idle. | `0` (not yet updated during a stream). |
| `state` | Host state string. | `SUNSHINE_SERVER_FREE`. |
| `SessionUrl0` | RTSP endpoint. | `rtsp://<ip>:48010` |

### `/applist`

The host advertises one synthetic app: **Desktop**, id `1`, HDR not supported.
The element names are provisional because no trusted-client capture of this
endpoint exists yet.

### `/launch`, `/resume`, `/cancel`

`/launch` reads `appid`, `mode=WIDTHxHEIGHTxFPS`, `hdr`, `rikey`, `rikeyid`,
`localAudio`, and `surroundAudioInfo` from the query string. Unknown parameters
are preserved for trace replay. The requested mode is **clamped**, not rejected:
the host caps at 3840x2160, with 60 fps up to 1080p and 30 fps above it (D14).
The output (`HEADLESS-*`) is created before
the response is sent, and a second concurrent launch is refused with `409`.

The response is:

```xml
<root status_code="200">
  <Gamesession>1</Gamesession>
  <SessionUrl0>rtsp://192.168.1.10:48010</SessionUrl0>
</root>
```

`/resume` returns the same shape for the existing session. `/cancel` tears the
session and its output down. `rikey`/`rikeyid` are parsed but encrypted RTSP is
not honoured yet (see below).

## Pairing

Pairing moves through four phases:

1. **Awaiting client challenge** — the client calls `/pair` and
   `/clientchallenge`.
2. **Awaiting approval** — the host has a challenge and waits for the operator
   to enter the 4-digit PIN the TV displays. The PIN is supplied in the panel,
   not generated by the host, because Android TV Moonlight displays a PIN and
   has no field to type one into.
3. **Awaiting client secret** — the server challenge response has been issued;
   the client returns its proof and certificate via `/clientpairingsecret`.
4. **Complete** — the proof matched and the client certificate fingerprint is
   written to the trust store.

Pending sessions expire after 5 minutes and the pending store is bounded, so an
abandoned pairing cannot accumulate. The `pairing_pending` and
`pairing_result` events reach the panel over the daemon's JSONL event socket.

The byte-level cryptography is deliberately behind a `PairingCrypto` trait.
`ReferenceCrypto` (PBKDF2-HMAC-SHA256, SHA-256 challenge hashes, constant-time
comparison) is self-consistent and testable but **is not claimed to
interoperate with Moonlight**. The real salt length, iteration count, IV
derivation, and challenge construction are capture facts that have not been
pinned yet. The state machine, ordering rules, TTL, bounded store, trust store,
and IPC events are already the shape the real handshake needs.

## RTSP (48010)

RTSP is HTTP/1.1-shaped: a start line, headers terminated by a blank line, and
an optional body whose length is `Content-Length`. `CSeq` is echoed on every
response. The listener speaks plaintext RTSP/1.0.

| Method | Host behaviour |
|---|---|
| `OPTIONS` | `200 OK` with `Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN`; `404` for a peer that is not the session owner (see below). |
| `DESCRIBE` | `200 OK` with the SDP for the committed mode; `404` with no active session or for a non-owner. |
| `SETUP` | Binds a UDP media socket (`streamid=0` video, `streamid=1` audio), returns `Transport` and `Session: 1`. |
| `PLAY` | Starts capture, encode, and RTP; also starts the audio thread when the client set up `streamid=1`. |
| `ANNOUNCE` | `200 OK` from the owning client; input handling is out of scope. |
| `TEARDOWN` | Stops the capture and cancels the session; owner only. |

While a session launched over the paired HTTPS API is live, every RTSP method
is served only to the address that launched it. The session records its
launcher's address at `/launch`; every other peer gets the same `404` an idle
host answers with, `OPTIONS` included, and the UDP control channel adopts
pings and the media peer only from that address. With no recorded owner the
first parsed request pins the session, as before. Two clients behind the same
NAT address are indistinguishable to the host; one client per address is the
operating assumption.

A `SETUP` response looks like:

```text
Transport: RTP/AVP/UDP;unicast;server_port=51234;client_port=50000-50001
Session: 1
```

### SDP

`DESCRIBE` advertises video as `streamid=0` (Moonlight picks H.264 or HEVC from
the `sprop-parameter-sets=AAAAAU` marker and its own decoder support) and Opus audio as
`streamid=1`:

```text
v=0
o=- 0 0 IN IP4 omascreencast
s=omascreencast
i=GameStream 1920x1080x60
t=0 0
a=control:*
m=video 0 RTP/AVP 96
a=rtpmap:96 H264/90000
a=fmtp:96 packetization-mode=1;profile-level-id=42e02a
a=framerate:60
a=x-omascreencast-mode:1920x1080x60
a=control:streamid=0
m=audio 0 RTP/AVP 97
a=rtpmap:97 OPUS/48000/2
a=fmtp:97 stereo=1;sprop-stereo=1
a=control:streamid=1
```

`profile-level-id=42e02a` is constrained-baseline level 4.2, a hint only: the
encoder's SPS is authoritative. The `a=x-omascreencast-mode` attribute is ours;
clients ignore unknown attributes.

### Encrypted RTSP (`rtspenc`)

GameStream can wrap RTSP messages in AES-GCM using `rikey`/`rikeyid` from
`/launch`. The framing exists in `gs-rtsp`, but the byte-exact key and IV
derivation are provisional, so the listener stays plaintext and logs an
encrypted offer instead of pretending to honour it. A real client that insists
on `rtspenc` will not complete a session yet (M6-T10).

## Media streams

### Capture and encode

- Capture is `wlr-screencopy` on the virtual `HEADLESS-*` output. The shared
  memory backend is what the current pipeline feeds to the encoder. A
  DMA-BUF/GBM backend exists behind the same trait, but the ffmpeg child
  encoder consumes shared memory; zero-copy needs the in-process encoder.
- Video is H.264 High or HEVC Main 4:2:0 8-bit SDR through VAAPI
  (the machine's VAAPI render node, discovered from `/dev/dri/renderD*`), CBR low-latency at
  25 Mbps with a one-second GOP. The client picks the codec; H.264 is the
  fallback. AV1, HDR, and 10-bit are not advertised in 0.2.0.
- Audio is captured from the stream's own PipeWire null sink,
  *Omascreencast Audio Sink*, which becomes the session default while
  streaming: existing playback is moved onto it and its monitor is encoded to
  Opus. The previous default sink is restored when the stream ends, so the
  host's speakers stay quiet without being muted. The Opus frame duration is
  the one the client announces in ANNOUNCE (`x-nv-aqos.packetDuration`, 5 ms
  by default in Moonlight), because its decoder buffer is sized from it.
  When the client sets `NVFF_AUDIO_ENCRYPTION` in
  `x-nv-general.featureFlags`, each Opus frame is AES-128-CBC encrypted with
  the `rikey` from `/launch`, PKCS#7-padded, and given the Sunshine IV
  `big_endian(rikeyid + RTP sequence number)` in its first four bytes.
  Opus runs in **constant-bitrate** mode (`-vbr off`), so every frame in a
  five-millisecond stream is the same size after encryption. Moonlight
  reassembles audio into four-packet FEC shards and drops any shard whose
  packets differ in length (`Audio block size mismatch`), which is an audible
  click; CBR also keeps the AES padding constant. The encoder runs with
  `-application lowdelay`, a 1 KiB PulseAudio fragment, and
  `-flush_packets 1` so each Ogg page leaves the pipe as soon as it is
  produced instead of waiting in libavformat's 32 KiB buffer. The capture is
  stamped with the wall clock (`-use_wallclock_as_timestamps 1`) and
  `aresample=async=1` keeps the encoded sample rate equal to real time: a
  null sink's graph clock lags a loaded machine by a percent or two, and
  without resampling the host delivers slightly less than 48 kHz while the RTP
  timestamps still advance at 48 kHz, so the client's 30 ms audio queue drains
  and underruns. Async resampling corrects the rate with inaudible stretch
  instead of dropped frames. A loopback capture of a 1080p60 stream delivered
  every 5 ms frame continuously (one 6 ms gap at session start only), with the
  source and client tone both measuring 440.0 Hz.

  A/V sync has not been verified with a client.

### RTP packetisation

Every media packet has a standard RFC 3550 RTP header (version 2, payload type
96 for video (H.264 or HEVC), 97 for Opus, negotiated SSRC, sequence number,
 timestamp).

Video packets add an **8-byte GameStream payload header** between the RTP
header and the access-unit bytes:

```text
0                   1                   2                   3
+-------------------------------+-------------------------------+
|                     stream packet index (u32)                |
+-------------------------------+-------------------------------+
|  S | E |                 frame index (30 bits)                |
+-------------------------------+-------------------------------+
```

Both words are big-endian. `S` (start of frame) is `1 << 30`, `E` (end of
frame) is `1 << 31`, and the frame index mask is `0x3FFF_FFFF`. This layout is **provisional**: it follows
the documented protocol shape, not a pinned capture. An access unit is split
across packets at the path MTU, the RTP marker bit is set on the last packet,
and an empty frame still emits one header-only packet.

Audio packets are plain RTP carrying one Opus frame. The marker bit is
**clear**: Moonlight compares the whole second header byte against the payload
type `97`, so a set marker (`0xE1`) makes it discard the packet. The first
packet's RTP timestamp is anchored to capture time, then each subsequent
packet advances by exactly the announced frame duration rather than by
read-time jitter.

Timestamps are stamped at capture from `CLOCK_MONOTONIC`, converted to the
90 kHz video clock or 48 kHz audio clock, and tracked for monotonicity with
32-bit wrap tolerance. A regression is counted as a pipeline bug, not silently
rewritten. A token bucket paces output at the encoder bitrate with a small
burst allowance; the video bucket is 300 ms and a new keyframe may leave at
link rate rather than trickling out and starving the decoder.

To keep audio ahead of video under CPU or network contention, the daemon
**demotes** the capture and encode threads and the video `ffmpeg` child to
nice 10 and asks for nice −5 on the audio thread (usually refused for an
unprivileged user, which is harmless because the video side is already
lowered). The audio UDP socket is marked DSCP EF (`IP_TOS 0xB8`,
`SO_PRIORITY 6`) with a 64 KiB send buffer; video is marked AF41
(`IP_TOS 0x88`, `SO_PRIORITY 0`) with 256 KiB. On Wi-Fi these bits select the
voice and video WMM access categories; on a wired link they are ignored.

There is **no FEC, no retransmission, and no SRTP** in this build.

## Control channel (UDP 47999)

Framing is a 4-byte big-endian header followed by the payload:

```text
+----------------+----------------+---------------------------+
| opcode (u16)   | length (u16)   | payload (length bytes)    |
+----------------+----------------+---------------------------+
```

Payloads are capped at 16 KiB. The opcode values are **provisional**:

| Opcode | Meaning | Host action |
|---|---|---|
| `0x0200` | Ping | Echo the payload back. |
| `0x0201` | Loss statistics | Ignored; no action yet. |
| `0x0302` | Request IDR | Recognized; forcing a keyframe is not wired to the encoder yet. |
| `0x0100` | Termination | Cancel the session. |
| `0x0007` | Input (keyboard, mouse, gamepad, touch) | Discarded without parsing (D8). |
| other | Unknown | Treated like input and discarded. |

While a session is live, the host pings every 5 seconds and cancels the
session after 15 seconds of silence. An idle daemon keeps the listener open.
Input is never parsed, so the TV cannot move the cursor or type in 0.2.0.

## Session lifecycle

1. `/launch` creates `HEADLESS-*` at the clamped mode and records it in
   `~/.local/state/omascreencast/session.json`.
2. RTSP `SETUP` binds media sockets; `PLAY` starts capture and encoding.
3. A client drop starts a bounded reconnect window (30 seconds by default).
   The panel's drop policy can instead remove the output immediately
   (`keep`/`remove`, set over the control socket).
4. `TEARDOWN`, `/cancel`, a control-channel termination, or the reconnect
   timeout removes the output the session created and clears the slot.
5. On shell start the daemon reconciles the recorded session against
   `hyprctl monitors`, so a crash cannot leave an orphaned output.

The daemon may legitimately outlive a shell restart. The panel therefore
stops whichever instance owns the control socket with `{"command":"shutdown"}`
instead of relying on its child handle, and keeps starting the daemon while
GameStream is selected and no socket answers.

Only one client streams at a time.

## Security model

- LAN-only by design; no telemetry and no internet connections, only local
  network traffic to the client and mDNS on the LAN.
- TLS with a self-signed host certificate plus a client certificate. A client
  becomes trusted only after the PIN-authorized pairing proof.
- Discovery on `47989` is plaintext and unauthenticated, matching the reference
  host. It cannot start a session.
- While a session is live, RTSP and the UDP control channel only accept
  traffic from the address that launched it; other peers see the same `404`
  as an idle host.
- Input from the client is discarded.
- Runtime sockets live under `${XDG_RUNTIME_DIR}/omascreencast/` with mode
  `0600`; the identity key and trust store are `0600` under the data directory.
- The plugin never runs `sudo`, installs a systemd unit, or changes the
  firewall. The inbound port set is the operator's to allow.

## Interop status

| Area | Implemented | Verified with a real Moonlight client? | Notes |
|---|---|---|---|
| mDNS advertisement | yes | no (verified with `avahi-browse`) | TXT set matches `/serverinfo`. |
| HTTP discovery and `/serverinfo` | yes | Sunshine oracle trace | Golden-trace replay. |
| HTTPS control routes | yes | no | `/applist`, `/launch` shapes provisional. |
| Pairing state machine | yes | no | Byte-level crypto provisional. |
| RTSP negotiation | yes | no | Exercised by unit and live tests. |
| H.264/HEVC RTP video | yes | no | GameStream header layout provisional. |
| Opus RTP audio | yes | yes | Continuous 1080p60 playback verified; A/V sync unverified. |
| Control channel | yes | no | Opcode values provisional. |
| Encrypted RTSP | framing only | no | Not honoured by the listener. |
| FEC / retransmission | no | — | Not part of 0.2.0. |
| Client input | no | — | Discarded by design (D8). |
| HDR / AV1 / 10-bit | no | — | H.264 High and HEVC Main, 4:2:0 8-bit SDR (D14). |

Progress against these items is tracked in
[`plans/towards-0.2.0.md`](../plans/towards-0.2.0.md), and user-visible changes
are in [`CHANGELOG.md`](../CHANGELOG.md).

## References

- NVIDIA GameStream (legacy host protocol), as implemented by
  [Sunshine](https://github.com/LizardByte/Sunshine) and consumed by
  [Moonlight](https://moonlight-stream.org/).
- RFC 3550 (RTP), RFC 6184 (RTP payload for H.264), RFC 7587 (RTP payload for
  Opus), RFC 4566 (SDP).
- Clean-room provenance: [`THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md)
  and [`CONTRIBUTING.md`](../CONTRIBUTING.md).
