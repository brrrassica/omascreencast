#!/usr/bin/env python3
"""omascreencast cast engine.

Discovery, capture -> encode -> serve, and Chromecast playback. Emits one JSON
object per line (JSONL) so the QML side can stream structured phase updates.

M3 pipeline (this file):

    wf-recorder -o HEADLESS-N  ->  ffmpeg (fragmented MP4 to stdout)
      -> in-memory LL-HLS packager (bounded ring buffer, no disk)
      -> local HTTP server (CORS)  ->  pychromecast play_media

The HLS segments are held **in RAM** in a bounded ring buffer and served
directly from memory; nothing is written to disk for buffering. The only
filesystem objects are a short-lived FIFO (a pipe, not a buffer) between the
capture tool and ffmpeg, and the logs/debug dumps under
``~/.local/state/omascreencast`` (XDG state).

The receiver only accepts HLS (raw MPEG-TS and DASH are rejected) and requires
CORS headers; see ``plans/m0-spikes.md`` (Spikes H/J) and ``plans/milestones.md``
(M3, R2a-R2f).

Phases: discovering -> starting -> casting -> idle/error, plus ``disconnected``
when the receiver disappears (M6) so the service can keep or remove the output.
"""

from __future__ import annotations

import argparse
import http.server
import ipaddress
import json
import logging
import math
import os
import re
import secrets
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import urllib.request
from contextlib import contextmanager
from dataclasses import dataclass, field
from datetime import datetime, timezone
from logging.handlers import RotatingFileHandler
from pathlib import Path

_SCRIPT_DIR = Path(__file__).resolve().parent
if str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

# The session-state module is the single source of truth shared with
# `session.py` and the QML service (M2 split-brain fix). It never imports this
# module, so there is no cycle.
import session as session_state  # noqa: E402
import _atomic  # noqa: E402

# ---------------------------------------------------------------------------
# Paths. Logs and opt-in debug dumps live in the XDG state directory (M3
# [ux]); runtime session state is the single `session.json` owned by
# `session.py` in the same directory.
# ---------------------------------------------------------------------------
STATE_DIR = Path(os.environ.get("XDG_STATE_HOME", Path.home() / ".local" / "state")) / "omascreencast"
LOG_DIR = STATE_DIR
LOG_FILE = LOG_DIR / "cast_engine.log"
DEBUG_DIR = LOG_DIR / "debug"

DEFAULT_PORT = 7236
# `auto` enumerates /dev/dri/renderD* at runtime (Spike L) instead of assuming
# the first GPU is renderD128.
DEFAULT_RENDER_NODE = "auto"

# LL-HLS tuning (mirrors the validated Spike J parameters).
PART_DUR = 0.5          # seconds per partial segment
SEG_PARTS = 4           # parts per full segment (2 s at 0.5 s parts)
LIST_PARTS = 6          # parts kept in the ring buffer
KEEP_SEGMENTS = 4       # full segments kept in the ring buffer
READY_PARTS = 2         # init + 2 parts (~1 s) is enough to start casting
BLOCKING_RELOAD_TIMEOUT = 2.0

# wf-recorder codec names (ffmpeg encoders). `auto` resolves at runtime.
CODEC_MAP = {
    "hevc": "hevc_vaapi",
    "h264": "h264_vaapi",
    "vp9": "libvpx-vp9",
    "av1": "av1_vaapi",
}

HLS_MIME = "application/vnd.apple.mpegurl"
MP4_MIME = "video/mp4"
# Chromecast Default Media Receiver. Some TVs expose native apps (Spotify) as
# the active cast input; while one owns the session a LOAD is swallowed. We
# launch the DMR explicitly to force the takeover before casting.
MEDIA_RECEIVER_APP = "CC1AD845"
RECEIVER_TAKEOVER_TIMEOUT = 5.0
PLAYBACK_START_TIMEOUT = 20.0


# ---------------------------------------------------------------------------
# Output + logging
# ---------------------------------------------------------------------------
def emit(payload: dict) -> None:
    """Emit one JSON object per line on stdout (the QML-facing contract).

    The payload and the newline are written in a single ``write()``: this is
    also called from the segmenter thread for its terminal error phase, and
    ``print()``'s two writes could interleave mid-line with a main-thread emit
    and corrupt the JSONL the panel parses.
    """
    sys.stdout.write(json.dumps(payload, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def setup_logging(debug: bool = False) -> logging.Logger:
    """Configure file logging under ~/.local/state/omascreencast and return it."""
    _atomic.secure_dir(LOG_DIR)
    logger = logging.getLogger("omascreencast.cast_engine")
    logger.setLevel(logging.DEBUG if debug else logging.INFO)
    if not logger.handlers:
        # Keep the log bounded: a long-running cast would otherwise grow it
        # without limit (M3 [ux]).
        handler = RotatingFileHandler(
            LOG_FILE, maxBytes=5 * 1024 * 1024, backupCount=2, encoding="utf-8"
        )
        handler.setFormatter(logging.Formatter("%(asctime)s %(levelname)s %(message)s"))
        logger.addHandler(handler)
        # RotatingFileHandler creates the file with the process umask (0644 on
        # a default install); the log carries receiver IPs and device names.
        _atomic.secure_file(LOG_FILE)
    return logger


def _utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


# ---------------------------------------------------------------------------
# In-memory LL-HLS ring buffer
# ---------------------------------------------------------------------------
class HlsBuffer:
    """Bounded, thread-safe, in-memory LL-HLS packager.

    Holds the fMP4 init segment, the most recent partial segments (parts), the
    most recent full segments, and the rendered playlist. Nothing touches disk.
    The segmenter thread writes; HTTP request threads read, and may block on a
    condition until the next part/segment is available (LL-HLS blocking reload).
    """

    def __init__(
        self,
        part_dur: float = PART_DUR,
        seg_parts: int = SEG_PARTS,
        list_parts: int = LIST_PARTS,
        keep_segments: int = KEEP_SEGMENTS,
        ll_parts: bool = True,
        ready_parts: int = READY_PARTS,
    ) -> None:
        self._cond = threading.Condition()
        self.part_dur = part_dur
        self.seg_parts = seg_parts
        self.keep_segments = max(1, keep_segments)
        self.ready_parts = max(1, ready_parts)
        # Keep the live edge large enough to hold a full segment and reach the
        # ready threshold; otherwise eviction truncates the segment under
        # assembly (and its advertised parts 404).
        self.list_parts = max(list_parts, seg_parts, self.ready_parts)
        self.ll_parts = ll_parts

        self.init = b""
        self.parts: dict[int, bytes] = {}
        self.segments: dict[int, bytes] = {}
        self.current_parts: list[int] = []          # parts not yet in a segment
        self.seg_order: list[tuple[int, list[int]]] = []
        self.playlist = ""

        self._part_seq = 0
        self._seg_seq = 0

    # -- writers (segmenter thread) ----------------------------------------
    def set_init(self, data: bytes) -> None:
        with self._cond:
            self.init = data
            self._cond.notify_all()

    def add_part(self, data: bytes) -> int:
        with self._cond:
            idx = self._part_seq
            self._part_seq += 1
            self.parts[idx] = data
            self.current_parts.append(idx)
            self._evict_locked()
            self._render_locked()
            self._cond.notify_all()
            return idx

    def add_segment(self, data: bytes, part_idxs: list[int]) -> int:
        with self._cond:
            idx = self._seg_seq
            self._seg_seq += 1
            self.segments[idx] = data
            self.seg_order.append((idx, list(part_idxs)))
            self.current_parts = [p for p in self.current_parts if p not in part_idxs]
            while len(self.seg_order) > self.keep_segments:
                old_idx, _ = self.seg_order.pop(0)
                self.segments.pop(old_idx, None)
            self._evict_locked()
            self._render_locked()
            self._cond.notify_all()
            return idx

    def _evict_locked(self) -> None:
        """Drop parts no longer referenced by a kept segment or the live edge.

        The live edge (``current_parts``) is itself bounded to ``list_parts`` so
        the buffer stays bounded even if the encoder stalls before a segment
        completes.
        """
        if len(self.current_parts) > self.list_parts:
            self.current_parts = self.current_parts[-self.list_parts:]
        keep = set(self.current_parts)
        for _, part_idxs in self.seg_order:
            keep.update(part_idxs)
        for idx in list(self.parts):
            if idx not in keep:
                del self.parts[idx]

    def _render_locked(self) -> None:
        # Reconcile the advertised window with the retained window: every
        # segment we keep is also listed, so `keep_segments` alone bounds both
        # playlist length and retained memory.
        keep_segs = self.seg_order[-self.keep_segments:]
        seg_duration = round(self.seg_parts * self.part_dur, 3)
        target_duration = max(1, int(math.ceil(seg_duration)))
        lines = [
            "#EXTM3U",
            "#EXT-X-VERSION:9",
            f"#EXT-X-TARGETDURATION:{target_duration}",
        ]
        if self.ll_parts:
            # Spike J validated PART-HOLD-BACK=1.5 for 0.5 s parts (3x
            # PART-TARGET); the spec minimum is 2x, so keep the measured value.
            lines += [
                f"#EXT-X-PART-INF:PART-TARGET={self.part_dur}",
                "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,"
                f"PART-HOLD-BACK={round(self.part_dur * 3, 3)}",
            ]
        lines += [
            "#EXT-X-INDEPENDENT-SEGMENTS",
            '#EXT-X-MAP:URI="init.mp4"',
            f"#EXT-X-MEDIA-SEQUENCE:{keep_segs[0][0] if keep_segs else self._seg_seq}",
        ]
        for seg_idx, seg_parts in keep_segs:
            lines.append(f"#EXTINF:{round(len(seg_parts) * self.part_dur, 3)},")
            if self.ll_parts:
                for p in seg_parts:
                    lines.append(
                        f'#EXT-X-PART:DURATION={self.part_dur},URI="part{p}.m4s",INDEPENDENT=YES'
                    )
            lines.append(f"seg{seg_idx}.m4s")
        if self.ll_parts:
            for p in self.current_parts:
                lines.append(
                    f'#EXT-X-PART:DURATION={self.part_dur},URI="part{p}.m4s",INDEPENDENT=YES'
                )
            if self._part_seq:
                lines.append(
                    f'#EXT-X-PRELOAD-HINT:TYPE=PART,URI="part{self._part_seq}.m4s"'
                )
        self.playlist = "\n".join(lines) + "\n"

    # -- readers (HTTP threads) --------------------------------------------
    def get(self, name: str) -> tuple[bytes, str] | None:
        """Return (body, content_type) for a request path, or None for 404."""
        with self._cond:
            if name == "stream.m3u8":
                if not self.playlist:
                    return None
                return self.playlist.encode("utf-8"), HLS_MIME
            if name == "init.mp4":
                return (self.init, MP4_MIME) if self.init else None
            if name.startswith("part") and name.endswith(".m4s"):
                idx = _int_between(name, "part", ".m4s")
                if idx is not None and idx in self.parts:
                    return self.parts[idx], MP4_MIME
            if name.startswith("seg") and name.endswith(".m4s"):
                idx = _int_between(name, "seg", ".m4s")
                if idx is not None and idx in self.segments:
                    return self.segments[idx], MP4_MIME
            return None

    def get_parts(self, idxs: list[int]) -> bytes:
        """Snapshot the given parts under the lock (segment assembly)."""
        with self._cond:
            return b"".join(self.parts[i] for i in idxs if i in self.parts)

    def ready(self) -> bool:
        with self._cond:
            return bool(self.init) and len(self.parts) >= self.ready_parts

    def wait_ready(self, timeout: float,
                   stop: threading.Event | None = None) -> bool:
        """Block until init plus ``ready_parts`` parts exist (fast start).

        ``stop`` aborts early with False when the engine is shutting down, so
        a stop arriving during the startup wait is noticed within the poll
        quantum instead of after the whole timeout.
        """
        deadline = time.monotonic() + timeout
        with self._cond:
            while not (self.init and len(self.parts) >= self.ready_parts):
                if stop is not None and stop.is_set():
                    return False
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return False
                self._cond.wait(min(remaining, 0.25))
            return True

    def _msn_available_locked(self, msn: int, part: int) -> bool:
        # `_seg_seq` is the index of the segment currently being assembled.
        if msn < self._seg_seq:
            return True
        if msn == self._seg_seq:
            return part < len(self.current_parts)
        return False

    def wait_playlist(self, msn: int, part: int = 0,
                      timeout: float = BLOCKING_RELOAD_TIMEOUT) -> bytes:
        """LL-HLS blocking reload: wait for the requested msn/part, then reply.

        A timeout returns the current playlist so a client is never held past
        the advertised hold-back; it simply retries.
        """
        deadline = time.monotonic() + timeout
        with self._cond:
            while self.playlist:
                if self._msn_available_locked(msn, part):
                    break
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                self._cond.wait(min(remaining, 0.25))
            return self.playlist.encode("utf-8")

    def stats(self) -> dict:
        with self._cond:
            return {
                "initBytes": len(self.init),
                "parts": len(self.parts),
                "segments": len(self.segments),
                "playlistBytes": len(self.playlist),
                "currentParts": len(self.current_parts),
            }


def _int_between(name: str, prefix: str, suffix: str) -> int | None:
    core = name[len(prefix):-len(suffix)]
    # Reject names int() cannot handle: non-ASCII "digits" (e.g. superscripts)
    # and cores past Python's integer-conversion limit. Both are untrusted
    # request paths, so fall through to the normal 404 path instead.
    if not core.isascii() or not core.isdigit() or len(core) > 18:
        return None
    return int(core)


# ---------------------------------------------------------------------------
# HTTP server (serves the in-memory buffer; CORS required by the receiver)
# ---------------------------------------------------------------------------
class _HlsServer(http.server.ThreadingHTTPServer):
    """ThreadingHTTPServer tuned for the LL-HLS receiver.

    ``daemon_threads`` (already the ThreadingHTTPServer default, kept explicit)
    means wedged handler threads cannot block shutdown, and ``handle_error``
    keeps routine socket errors out of the log: session.py merges stderr into
    stream.log, and a traceback per dropped receiver would bury the real
    signal.
    """

    daemon_threads = True

    def handle_error(self, request, client_address) -> None:
        exc = sys.exc_info()[1]
        if isinstance(exc, OSError):
            # A dropped or stalled receiver connection is routine, not a
            # fault: reply quietly instead of dumping a traceback into the
            # merged log. Anything else is a genuine bug and stays visible.
            logging.getLogger("omascreencast.cast_engine").debug(
                "connection error from %s: %s", client_address, exc)
            return
        super().handle_error(request, client_address)


def make_handler(buf: HlsBuffer, log: logging.Logger, token: str = ""):
    # A per-session path token is the access control for the stream. The
    # receiver follows relative URIs, so every request carries the prefix.
    # An empty token keeps the old open behaviour for unit tests only;
    # cmd_stream always passes one.
    prefix = f"/{token}/" if token else ""
    class _Handler(http.server.BaseHTTPRequestHandler):
        # HTTP/1.1 keep-alive: the receiver fetches a playlist and a new part
        # every few hundred ms; a fresh TCP connection per request adds latency
        # and TIME_WAIT churn (M3 [perf]).
        protocol_version = "HTTP/1.1"
        # Idle keep-alive connections must not park handler threads forever in
        # readline: enough stalled receivers exhaust FDs, accept() starts
        # failing with EMFILE (which socketserver swallows) and the server
        # silently refuses every future connection while the phase stays
        # "casting". StreamRequestHandler honours this timeout on the socket.
        timeout = 30

        def _cors(self) -> None:
            self.send_header("Access-Control-Allow-Origin", "*")
            self.send_header("Access-Control-Allow-Methods", "GET, HEAD, OPTIONS")
            self.send_header("Access-Control-Allow-Headers", "*")

        def _error(self, code: int) -> None:
            """A bare status response that still carries the CORS headers.

            send_error emits none, so an evicted-segment 404 would surface at
            the receiver as an opaque CORS failure instead of a plain miss.
            """
            self.send_response(code)
            self._cors()
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", "0")
            self.end_headers()

        def _write_body(self, body: bytes) -> None:
            try:
                self.wfile.write(body)
            except ConnectionError:
                # The receiver hung up mid-response (dropped connection,
                # network flap). Routine: close quietly instead of letting a
                # traceback escape into stream.log.
                log.debug("receiver %s hung up mid-response",
                          self.client_address[0])
                self.close_connection = True

        def _serve(self, body: bytes, ctype: str, name: str) -> None:
            log.debug("http 200 %s (%dB) from %s", name, len(body), self.client_address[0])
            self.send_response(200)
            self.send_header("Content-Type", ctype)
            self.send_header("Cache-Control", "no-cache")
            self._cors()
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()

        def _query(self) -> dict:
            parsed = urllib.parse.urlparse(self.path)
            return urllib.parse.parse_qs(parsed.query)

        def _authorized(self) -> bool:
            return not prefix or self.path.startswith(prefix)

        def do_GET(self) -> None:  # noqa: N802
            if not self._authorized():
                # Do not disclose the playlist or even that a cast is live:
                # an unguessable token is the only credential this server has.
                self._error(404)
                return
            name = os.path.basename(self.path.split("?")[0])
            if name == "stream.m3u8":
                query = self._query()
                if "_HLS_msn" in query:
                    # LL-HLS blocking reload (`_HLS_msn`/`_HLS_part`).
                    try:
                        msn = int(query["_HLS_msn"][0])
                        part = int(query.get("_HLS_part", ["0"])[0])
                    except (ValueError, IndexError):
                        msn = part = 0
                    body = buf.wait_playlist(msn, part)
                    if body:
                        self._serve(body, HLS_MIME, name)
                        self._write_body(body)
                    else:
                        self._error(404)
                    return
            result = buf.get(name)
            if result is None:
                log.debug("http 404 %s from %s", name, self.client_address[0])
                self._error(404)
                return
            body, ctype = result
            self._serve(body, ctype, name)
            self._write_body(body)

        def do_HEAD(self) -> None:  # noqa: N802
            if not self._authorized():
                self._error(404)
                return
            name = os.path.basename(self.path.split("?")[0])
            result = buf.get(name)
            if result is None:
                self._error(404)
                return
            body, ctype = result
            self._serve(body, ctype, name)

        def do_OPTIONS(self) -> None:  # noqa: N802
            if not self._authorized():
                self._error(404)
                return
            self.send_response(204)
            self._cors()
            self.end_headers()

        def log_message(self, *args) -> None:
            pass

    return _Handler


# ---------------------------------------------------------------------------
# fMP4 box parsing + segmenter (ffmpeg stdout -> in-memory ring buffer)
# ---------------------------------------------------------------------------
# A corrupt size field (e.g. 0x40000000) would otherwise make read_box buffer
# up to 1 GiB of the live pipe before failing, stalling ffmpeg's stdout and
# deadlocking the capture with the phase stuck on "casting". No legitimate
# moov or moof+mdat chunk this pipeline produces comes near 64 MiB, so anything
# larger is garbage and parsing stops instead of buffering it.
MAX_BOX_SIZE = 64 * 1024 * 1024


class MalformedStream(Exception):
    """The fMP4 stream is malformed or truncated and parsing cannot continue.

    ``read_box`` raises this for every rejected box (bad size field, truncated
    header or body, oversized size). Such a box must never be published as a
    segment, and the segmenter must stop through the *error* path instead of
    the clean-EOF return: a rejected box is not a finished stream, and a silent
    stop leaves ffmpeg writing into a full pipe, wedges the capture behind it,
    and freezes the phase on "casting" forever.
    """


def read_box(stream) -> tuple[bytes | None, bytes | None]:
    """Read one ISO-BMFF box from a binary stream; return (type, bytes).

    A clean EOF (nothing left on the size-field read) returns ``(None, None)``;
    every malformed or truncated box raises :class:`MalformedStream` so the
    caller can distinguish a finished stream from a broken one.
    """
    hdr = stream.read(8)
    if not hdr:
        return None, None
    if len(hdr) < 8:
        raise MalformedStream("stream ended inside a box header")
    size = int.from_bytes(hdr[:4], "big")
    typ = hdr[4:8]
    if size == 1:
        ext = stream.read(8)
        if len(ext) < 8:
            raise MalformedStream("stream ended inside an extended box header")
        size = int.from_bytes(ext, "big")
        if size < 16 or size > MAX_BOX_SIZE:
            raise MalformedStream(f"invalid extended box size {size}")
        body = stream.read(size - 16)
        if len(body) < size - 16:
            # ffmpeg killed mid-write: a partial box is unparsable by the
            # receiver, so it must never be published as a segment.
            raise MalformedStream("stream ended inside a box body")
        return typ, hdr + ext + body
    if size == 0:
        # A box-to-EOF sentinel has no bounded length. On the live ffmpeg
        # stdout pipe stream.read() would block until EOF and buffer the whole
        # remaining stream, so treat it as unsupported and stop parsing.
        raise MalformedStream("unbounded box-to-EOF size is not supported")
    if size < 8 or size > MAX_BOX_SIZE:
        raise MalformedStream(f"invalid box size {size}")
    body = stream.read(size - 8)
    if len(body) < size - 8:
        # Truncated payload: publishing the partial box as an init/moof
        # segment would leave the receiver with data it can never parse.
        raise MalformedStream("stream ended inside a box body")
    return typ, hdr + body


def _debug_dump(path: Path, data: bytes, log: logging.Logger,
                state: dict[str, bool]) -> None:
    """Write a debug dump, disabling further dumps on the first OSError.

    A failed dump must never take down the segmenter thread: ffmpeg would
    block on its unread stdout pipe and the cast would freeze while still
    reporting "casting" (M3 [#87]).
    """
    if not state.get("ok", True):
        return
    try:
        path.write_bytes(data)
        _atomic.secure_file(path)
    except OSError as exc:
        state["ok"] = False
        log.warning("debug dump disabled (%s): %s", path.name, exc)


def segmenter(proc: subprocess.Popen, buf: HlsBuffer, log: logging.Logger,
              debug_dir: Path | None = None) -> None:
    """Parse fragmented MP4 from ffmpeg's stdout into the in-memory buffer."""
    debug_state = {"ok": True}
    init = b""
    while True:
        typ, box = read_box(proc.stdout)
        if box is None:
            return
        if typ in (b"ftyp", b"moov"):
            init += box
            if typ == b"moov":
                break
        else:
            break
    buf.set_init(init)
    if debug_dir is not None:
        _debug_dump(debug_dir / "init.mp4", init, log, debug_state)
    log.info("init segment ready (%dB)", len(init))

    cur: list[int] = []
    while True:
        typ, box = read_box(proc.stdout)
        if box is None:
            return
        if typ != b"moof":
            continue
        # The media does not have to follow the moof immediately: an
        # interleaved prft/sidx must be skipped, not published as a part with
        # the real mdat dropped. The search is bounded so a corrupt stream
        # cannot spin here forever.
        for _ in range(8):
            mtyp, mdat = read_box(proc.stdout)
            if mdat is None:
                # EOF in the middle of the search is a truncated stream, not a
                # clean stop: ffmpeg has not finished writing, so a silent
                # return would leave the pipe undrained and the phase stuck
                # on "casting" (M3 [#87] pattern). Route through the terminal
                # error path like every other malformed stream.
                raise MalformedStream("EOF before the mdat following moof")
            if mtyp == b"mdat":
                break
            if mtyp == b"moof":
                # A second moof before this one's mdat means the stream is
                # desynchronised: publishing the later moof's media under the
                # earlier moof's header would hand the receiver a part it can
                # never parse, so stop through the malformed-stream path.
                raise MalformedStream("moof followed by moof with no mdat")
        else:
            # The bounded search is exhausted without an mdat: the stream is
            # malformed. Returning cleanly would stop draining ffmpeg's
            # stdout, wedge the capture behind the full pipe and freeze the
            # phase on "casting"; guarded_segmenter reports the raised error,
            # marks the session stopped and terminates ffmpeg.
            raise MalformedStream("no mdat following moof")
        data = box + mdat
        idx = buf.add_part(data)
        if debug_dir is not None:
            _debug_dump(debug_dir / f"part{idx}.m4s", data, log, debug_state)
        cur.append(idx)
        if len(cur) == buf.seg_parts:
            # Snapshot under the buffer lock: the HTTP threads must never see a
            # half-updated `parts` dict (M3 [perf] ring-buffer correctness).
            seg_data = buf.get_parts(cur)
            seg_idx = buf.add_segment(seg_data, cur)
            if debug_dir is not None:
                _debug_dump(debug_dir / f"seg{seg_idx}.m4s", seg_data, log,
                            debug_state)
            log.debug("segment %d ready (%dB)", seg_idx, len(seg_data))
            cur = []


def guarded_segmenter(proc, buf, log: logging.Logger,
                      debug_dir: Path | None = None,
                      stream_record: dict | None = None) -> None:
    """Run segmenter(), but never let a crash kill the reader thread silently.

    A dead segmenter stops draining proc.stdout: the pipe fills, the capture
    blocks on its FIFO, and the phase stays "casting" forever (M3 [#87]
    pattern). A crash is therefore reported through the same terminal error
    phase every other engine failure uses, the session record is marked
    errored (#94 agreement), and ffmpeg is terminated so the monitor loop
    wakes up and unwinds through its normal teardown.
    """
    try:
        segmenter(proc, buf, log, debug_dir)
    except Exception:  # noqa: BLE001 - the reader thread must never die silently
        log.exception("segmenter crashed")
        try:
            emit({"type": "phase", "phase": "error",
                  "detail": "segmenter failed"})
            if stream_record is not None:
                # Identity-guarded: a crash late in the run must not stamp a
                # concurrent create's fresh record pid-less "error".
                session_state.mark_stopped_if(stream_record, "error")
            else:
                # No startup snapshot is available yet (the guard is only
                # exercised outside cmd_stream), so the unguarded write is
                # the only option here.
                session_state.mark_stopped("error")
        except Exception:  # noqa: BLE001 - reporting is best-effort
            log.exception("could not report the segmenter failure")
        finally:
            try:
                proc.terminate()
            except Exception:  # noqa: BLE001 - teardown still handles it
                log.debug("terminating a dead pipeline failed", exc_info=True)


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------
_SIOCGIFADDR = 0x8915


def _iface_ipv4(name: str) -> str:
    """Return the IPv4 address of a network interface (Linux ioctl)."""
    try:
        import fcntl
    except ImportError:  # pragma: no cover - Linux-only project
        return ""
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        packed = fcntl.ioctl(
            sock.fileno(), _SIOCGIFADDR, struct.pack("256s", name[:15].encode())
        )
        return socket.inet_ntoa(packed[20:24])
    except OSError:
        return ""
    finally:
        sock.close()


def _default_route_iface() -> str:
    """Parse /proc/net/route for the interface of the default route."""
    try:
        lines = Path("/proc/net/route").read_text(encoding="utf-8").splitlines()[1:]
    except OSError:
        return ""
    for line in lines:
        fields = line.split()
        if len(fields) < 4:
            continue
        if fields[1] == "00000000" and int(fields[3], 16) & 0x1:
            return fields[0]
    return ""


def _usable_ipv4(value: str) -> bool:
    try:
        addr = ipaddress.ip_address(value)
    except ValueError:
        return False
    return (
        addr.version == 4
        and not addr.is_loopback
        and not addr.is_link_local
        and not addr.is_unspecified
    )


def lan_ip() -> str:
    """Resolve a LAN-reachable IPv4 address without an external route probe.

    Collect candidates from the default-route interface and every other
    interface, then prefer a private (LAN) address. This avoids advertising a
    VPN/tunnel address when a real LAN interface exists. The old
    ``connect(("8.8.8.8", 80))`` probe remains only as a last resort (M3 [perf]).
    """
    candidates: list[str] = []

    def add(value: str) -> None:
        if _usable_ipv4(value) and value not in candidates:
            candidates.append(value)

    iface = _default_route_iface()
    if iface:
        add(_iface_ipv4(iface))

    try:
        for _index, name in socket.if_nameindex():
            if name == "lo":
                continue
            add(_iface_ipv4(name))
    except OSError:
        pass

    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        sock.connect(("8.8.8.8", 80))
        add(sock.getsockname()[0])
    except OSError:
        pass
    finally:
        sock.close()

    for addr in candidates:
        try:
            if ipaddress.ip_address(addr).is_private:
                return addr
        except ValueError:
            continue
    return candidates[0] if candidates else "127.0.0.1"


_ENCODER_CACHE: set[str] | None = None


def available_encoders() -> set[str]:
    """Cached set of ffmpeg encoder names (never fatal if ffmpeg is absent)."""
    global _ENCODER_CACHE
    if _ENCODER_CACHE is None:
        found: set[str] = set()
        try:
            result = subprocess.run(
                ["ffmpeg", "-hide_banner", "-encoders"],
                capture_output=True, text=True, timeout=10,
            )
            for line in (result.stdout or "").splitlines():
                parts = line.split()
                if len(parts) >= 2 and parts[0].startswith(("V", "A", "S")):
                    found.add(parts[1])
        except (OSError, subprocess.SubprocessError):
            found = set(CODEC_MAP.values())
        _ENCODER_CACHE = found
    return _ENCODER_CACHE


def _available_encoder(encoders: set[str], allow_experimental_av1: bool = False) -> str:
    """Pick a usable encoder, preferring the historical H.264 safe default."""
    order = ["h264", "vp9", "hevc"]
    if allow_experimental_av1:
        order.append("av1")
    for codec in order:
        encoder = CODEC_MAP[codec]
        if encoder in encoders:
            return encoder
    return ""


def resolve_codec(
    requested: str,
    log: logging.Logger,
    codecs: list[str] | None = None,
    host: str = "",
    device_uuid: str = "",
    allow_experimental_av1: bool = False,
) -> str:
    """Negotiate a per-device encoder (R3).

    ``auto`` prefers HEVC when the receiver advertises it, then H.264, then
    VP9; AV1 stays behind an explicit experimental flag. Unknown receivers get
    the safe H.264 default. An explicit request is still validated against the
    encoders this ffmpeg actually provides (M0 established that av1_vaapi and
    vp9_vaapi are absent on the reference hardware).
    """
    encoders = available_encoders()

    if requested != "auto":
        if requested == "av1" and not allow_experimental_av1:
            log.warning("AV1 requested without --experimental-av1; falling back")
            requested = "h264"
        encoder = CODEC_MAP.get(requested, "h264_vaapi")
        if encoder not in encoders:
            log.warning(
                "requested codec %s needs unavailable encoder %s; choosing an available encoder",
                requested, encoder,
            )
            fallback = _available_encoder(encoders, allow_experimental_av1)
            if fallback:
                return fallback
            log.error("no video encoders are available from ffmpeg; using %s as a last resort", encoder)
        return encoder

    if codecs is None:
        info = session_state.device_info(device_uuid, host)
        codecs = list(info.get("codecs") or [])
    if not codecs and host:
        codecs = probe_codecs(host)

    for codec in CODEC_ORDER:
        if codec not in codecs:
            continue
        if codec == "av1" and not allow_experimental_av1:
            continue
        encoder = CODEC_MAP[codec]
        if encoder in encoders:
            log.info(
                "codec auto -> %s (receiver codecs: %s)",
                encoder, ",".join(codecs) or "unknown",
            )
            return encoder
        log.warning("receiver advertises %s but encoder %s is unavailable", codec, encoder)

    # #95: never return h264_vaapi without checking that ffmpeg actually
    # provides it. Keep H.264 as the safe default when available, otherwise
    # fall through the remaining usable encoders.
    fallback = _available_encoder(encoders, allow_experimental_av1)
    if fallback:
        log.info(
            "codec auto -> %s (no compatible negotiation; available fallback)",
            fallback,
        )
        return fallback
    log.error("no video encoders are available from ffmpeg; using h264_vaapi as a last resort")
    return "h264_vaapi"


def detect_render_node(requested: str = "") -> str:
    """Pick a VAAPI render node (Spike L); never hardcode renderD128 blindly."""
    requested = str(requested or "").strip()
    if requested and requested != "auto":
        return requested
    env = os.environ.get("OMASCREENCAST_RENDER_NODE", "").strip()
    if env:
        return env
    try:
        nodes = sorted(str(p) for p in Path("/dev/dri").glob("renderD*"))
    except OSError:
        nodes = []
    return nodes[0] if nodes else "/dev/dri/renderD128"


def detect_capture_backend(
    requested: str, log: logging.Logger, ll_hls: bool = True
) -> str:
    """Pick a capture backend.

    LL-HLS needs one keyframe-aligned fragment per advertised part. `wf-recorder`
    lets us pin a short GOP (`-p g=...`); `wl-screenrec` does not expose one, so
    with LL-HLS enabled we prefer `wf-recorder`. `wl-screenrec` remains the
    fallback and is honoured when explicitly requested (or when LL parts are
    disabled). Raises ``RuntimeError`` when no capture tool is installed so
    the caller can fail fast instead of spawning a nonexistent binary (#98).
    """
    requested = str(requested or "auto")
    found = {
        "wf-recorder": shutil.which("wf-recorder"),
        "wl-screenrec": shutil.which("wl-screenrec"),
    }
    if requested in found:
        if found[requested]:
            return requested
        log.warning("capture backend %s not found; using auto", requested)
    if ll_hls and found["wf-recorder"]:
        return "wf-recorder"
    if found["wl-screenrec"]:
        if ll_hls:
            log.warning(
                "wf-recorder not found; wl-screenrec cannot pin a GOP, so "
                "LL-HLS part timing may drift"
            )
        return "wl-screenrec"
    raise RuntimeError(
        "no capture backend available: install wf-recorder or wl-screenrec"
    )


def tool_help(name: str) -> str:
    """Best-effort `--help` text used to probe supported capture flags."""
    try:
        result = subprocess.run(
            [name, "--help"], capture_output=True, text=True, timeout=5
        )
        return (result.stdout or "") + (result.stderr or "")
    except (OSError, subprocess.SubprocessError):
        return ""


_BITRATE_SUFFIXES = {"": 1, "k": 1_000, "K": 1_000, "m": 1_000_000, "M": 1_000_000}


def bitrate_to_bytes(bitrate: str) -> str:
    """Convert an encoder bitrate like ``6M`` into bytes per second.

    wf-recorder's ``-p b=6M`` is ffmpeg's bits-per-second option (6 megabits/s),
    while wl-screenrec's ``--bitrate`` help documents "Unit is bytes per
    second": passing ``6M`` there would encode at 8x the asked rate. The value
    is parsed as ``<number>[K|M]`` bits/s and divided by 8; an unparsable value
    is returned unchanged so the capture tool sees the original argument.
    """
    match = re.fullmatch(r"(\d+(?:\.\d+)?)\s*([KkMm]?)", str(bitrate or "").strip())
    if not match:
        return str(bitrate)
    bits = float(match.group(1)) * _BITRATE_SUFFIXES[match.group(2)]
    return str(int(bits // 8))


def capture_command(
    backend: str,
    output: str,
    fps: int,
    codec: str,
    render_node: str,
    bitrate: str,
    gop: int,
    fifo: Path,
    help_text: str = "",
) -> list[str]:
    """Build the capture argv for the selected backend.

    wf-recorder sets B-frames to 0 and a short GOP for LL-HLS; wl-screenrec gets
    only flags it advertises in `--help` (its CLI differs between releases).
    """
    if backend == "wl-screenrec":
        command = [
            "wl-screenrec", "-o", output, "-f", str(fifo),
            "--max-fps", str(fps), "--ffmpeg-encoder", codec,
        ]
        if "--bitrate" in help_text:
            # wf-recorder's b= is bits/s (an ffmpeg encoder option) while
            # wl-screenrec's --bitrate is bytes/s: convert, or the same "6M"
            # would encode 8x the intended rate on the fallback backend.
            command += ["--bitrate", bitrate_to_bytes(bitrate)]
        return command

    command = [
        "wf-recorder", "-D", "-r", str(fps), "-o", output, "-c", codec,
        "-b", "0",  # no B-frames: lower latency (R5)
    ]
    if codec.endswith("_vaapi"):
        command += ["-d", render_node]
    # MPEG-TS cannot carry VP9/AV1. Use Matroska for those encoders; ffmpeg
    # autodetects the container from the FIFO, so no remux change is needed.
    muxer = "mpegts" if codec in ("hevc_vaapi", "h264_vaapi") else "matroska"
    command += [
        "-p", f"g={gop}", "-p", f"b={bitrate}",
        "-m", muxer, "-f", str(fifo),
    ]
    return command


def _tail_text(path: Path | None, limit: int = 500) -> str:
    """The last ``limit`` characters of a text log; "" when unreadable."""
    if path is None:
        return ""
    try:
        text = path.read_text(encoding="utf-8", errors="replace").strip()
    except OSError:
        return ""
    return text[-limit:]


def _capture_exit_detail(capture_log_path: Path | None) -> str:
    """The early-exit detail plus a short capture stderr tail, if captured.

    The most common capture failures (missing WAYLAND_DISPLAY, VAAPI init,
    unsupported codec) used to surface only as a bare "capture/encode exited"
    because the stderr was discarded; the tail makes them diagnosable.
    """
    detail = "capture/encode exited"
    tail = _tail_text(capture_log_path)
    if tail:
        detail += f"; stderr tail: {tail}"
    return detail


def _wayland_ready(env: dict | None = None) -> str:
    """A human-readable reason when no Wayland display is reachable, else "".

    The capture tools are Wayland clients: without WAYLAND_DISPLAY (and a
    runtime directory to find the compositor socket in) they exit immediately,
    which used to surface only as a bare "capture/encode exited". Checking
    before the spawn turns that into an actionable error instead.
    """
    environ = os.environ if env is None else env
    if not environ.get("WAYLAND_DISPLAY"):
        return "no Wayland display; set WAYLAND_DISPLAY"
    if not environ.get("XDG_RUNTIME_DIR"):
        return "XDG_RUNTIME_DIR is unset; Wayland clients cannot find the compositor"
    return ""


def _select_cast(casts, device_uuid: str, host: str):
    for cast in casts:
        info = cast.cast_info
        if device_uuid and str(getattr(info, "uuid", "") or "") == str(device_uuid):
            return cast
        if host and info.host == host:
            return cast
    return None


def force_takeover(cast, log: logging.Logger,
                   timeout: float = RECEIVER_TAKEOVER_TIMEOUT) -> bool:
    """Launch the Default Media Receiver, replacing any app holding the session.

    A TV can have a native app (e.g. Spotify's ``AndroidNativeApp``) as the
    active cast input. In that state a media LOAD never reaches the receiver,
    so casting silently does nothing. Starting the DMR explicitly forces the
    takeover; if it fails the caller still attempts the LOAD (best effort).
    """
    current = str(getattr(cast, "app_id", "") or "")
    if current == MEDIA_RECEIVER_APP:
        return True
    try:
        cast.start_app(MEDIA_RECEIVER_APP)
    except Exception as exc:  # noqa: BLE001 - best effort, never fatal
        log.warning("could not launch the default media receiver: %s", exc)
        return False
    deadline = time.monotonic() + max(0.0, float(timeout))
    while time.monotonic() < deadline:
        if str(getattr(cast, "app_id", "") or "") == MEDIA_RECEIVER_APP:
            log.info("took over receiver session (was %s)", current or "none")
            return True
        time.sleep(0.1)
    still = str(getattr(cast, "app_id", "") or "")
    log.warning("default media receiver did not become active (app=%s)", still or "none")
    return still == MEDIA_RECEIVER_APP


def wait_for_playback(mc, timeout: float = PLAYBACK_START_TIMEOUT,
                      poll: float = 0.1, stop: threading.Event | None = None) -> str:
    """Wait for the receiver to leave IDLE and actually start the stream.

    ``block_until_active`` only waits for the receiver *app* to load, not for
    the media. On the Panasonic the LOAD is still IDLE at that point, so the
    stream used to abort before the first segment was fetched. Poll the player
    state instead and treat BUFFERING as success (PLAYING follows). ``stop``
    aborts the wait early when the engine is shutting down.
    """
    deadline = time.monotonic() + max(0.0, float(timeout))
    interval = max(0.01, float(poll))
    state = str(getattr(getattr(mc, "status", None), "player_state", "") or "")
    while time.monotonic() < deadline:
        if stop is not None and stop.is_set():
            return state
        status = getattr(mc, "status", None)
        state = str(getattr(status, "player_state", "") or "")
        if state in ("PLAYING", "BUFFERING"):
            return state
        reason = str(getattr(status, "idle_reason", "") or "").upper()
        if state == "IDLE" and reason == "ERROR":
            return state
        time.sleep(interval)
    return state


def _cast_from_host(host: str, log: logging.Logger, uuid: str = "",
                    name: str = "", model: str = "", timeout: float = 10):
    """Connect to a receiver directly by IP, bypassing mDNS (R6).

    pychromecast has changed the ``get_chromecast_from_host`` signature across
    releases, so try the known forms and keep the first that accepts our
    arguments. Only ``TypeError`` (signature mismatch) is swallowed; network
    failures propagate to the caller.
    """
    import pychromecast

    factory = getattr(pychromecast, "get_chromecast_from_host", None)
    if factory is None:
        raise RuntimeError("pychromecast has no get_chromecast_from_host()")
    address = str(host or "").strip()
    if not address:
        raise ValueError("empty receiver host")
    attempts = (
        lambda: factory(
            (address, 8009, uuid or None, model or None, name or None),
            timeout=timeout,
        ),
        lambda: factory(
            address, port=8009, uuid=uuid or None,
            model_name=model or None, friendly_name=name or None, timeout=timeout,
        ),
        lambda: factory(
            address, 8009, uuid or None, model or None, name or None,
        ),
    )
    errors: list[str] = []
    for attempt in attempts:
        try:
            return attempt()
        except TypeError as exc:
            errors.append(str(exc))
    raise RuntimeError(
        "unsupported pychromecast get_chromecast_from_host signature: "
        + "; ".join(errors)
    )


class _ReceiverDropListener:
    """Detect the receiver disappearing after playback started (M6).

    pychromecast delivers media-status callbacks from its own thread. A
    transition to IDLE after we were PLAYING/BUFFERING means the TV or the
    network went away, so the stream loop can stop and let the service keep or
    remove the virtual output according to the user's preference. The same
    listener doubles as a connection-status listener (``new_connection_status``):
    a receiver whose Cast channel dies produces no media-status callback at
    all, so the engine would otherwise keep encoding into the void forever.
    """

    # pychromecast socket_client.CONNECTION_STATUS_* values that mean the
    # channel is no longer usable. Strings keep this import-free; CONNECTING
    # and CONNECTED deliberately do not report a drop.
    _CONNECTION_FAILURES = frozenset({
        "DISCONNECTED", "FAILED", "FAILED_RESOLVE", "LOST",
    })

    def __init__(self, on_drop) -> None:
        self._on_drop = on_drop
        self._playing = False
        self._reported = False

    def _drop(self, reason: str) -> None:
        if not self._reported:
            self._reported = True
            self._on_drop(reason)

    def new_media_status(self, status) -> None:
        state = str(getattr(status, "player_state", "") or "")
        if state in ("PLAYING", "BUFFERING"):
            self._playing = True
            return
        if self._playing and state == "IDLE":
            self._drop("receiver idle")

    def load_media_failed(self, *args) -> None:
        self._drop("receiver load failed")

    def new_connection_status(self, status) -> None:
        # Gated on playback like the media-status path: a transient
        # reconnect during startup must not be mistaken for a drop, and a
        # failure that early surfaces as a playback-start timeout instead.
        state = str(getattr(status, "status", "") or "")
        if self._playing and state in self._CONNECTION_FAILURES:
            self._drop("receiver connection lost")


def _teardown(cap, ff, srv, mc, run_dir: Path | None, log: logging.Logger,
              browser=None) -> None:
    if mc is not None:
        try:
            mc.stop()
        except Exception as exc:  # noqa: BLE001
            log.debug("media_controller.stop: %s", exc)
    if browser is not None:
        try:
            browser.stop()
        except Exception as exc:  # noqa: BLE001
            log.debug("chromecast browser.stop: %s", exc)
    for proc in (ff, cap):
        if proc is None:
            continue
        try:
            proc.send_signal(signal.SIGINT)
            proc.wait(timeout=5)
        except Exception:  # noqa: BLE001
            try:
                proc.kill()
            except Exception:  # noqa: BLE001
                pass
            # kill() alone leaves a zombie: reap it with a short wait. Best
            # effort — after SIGKILL the kernel owns the process anyway.
            try:
                proc.wait(timeout=2)
            except Exception:  # noqa: BLE001
                pass
    if srv is not None:
        try:
            srv.shutdown()
            srv.server_close()
        except Exception:  # noqa: BLE001
            pass
    if run_dir is not None:
        shutil.rmtree(run_dir, ignore_errors=True)


# ---------------------------------------------------------------------------
# Device discovery (mDNS via zeroconf, avahi-browse fallback, manual host)
#
# The receiver is found over mDNS (`_googlecast._tcp`). We deliberately avoid
# pychromecast's blocking `get_chromecasts(timeout=10)` per call: `--watch`
# keeps a single long-lived zeroconf browser alive and streams incremental
# snapshots as JSONL, so the panel updates without a 10 s stall (M1, [perf]).
# `avahi-browse -rtp` is the fallback when zeroconf is unavailable, and a
# manually typed IP is the last resort for mDNS-blocked / cross-VLAN receivers
# (R6). Per-device codec capabilities are probed once and cached so the engine
# can negotiate without re-querying (feeds M3, R3).
# ---------------------------------------------------------------------------
SERVICE_TYPE = "_googlecast._tcp.local."
AVAHI_SERVICE_TYPE = "_googlecast._tcp"  # avahi-browse rejects the ".local." form
DEVICE_CACHE = STATE_DIR / "devices.json"
DEFAULT_DISCOVERY_TIMEOUT = 3.0
DISCOVERY_SETTLE = 5.0
EUREKA_TIMEOUT = 1.5
DEFAULT_CODECS = ["h264"]  # R3: safe default when the receiver is unknown
CODEC_ORDER = ["hevc", "h264", "vp9", "av1"]


@dataclass
class Device:
    """A discovered (or manually entered) Chromecast receiver."""

    uuid: str = ""
    name: str = ""
    # The SRV instance name the device was discovered under. The user-facing
    # `name` comes from the TXT `fn` when present, so only `srv` can be
    # matched against mDNS removal events.
    srv: str = ""
    host: str = ""
    port: int = 8009
    model: str = ""
    online: bool = True
    codecs: list[str] = field(default_factory=list)

    def as_dict(self) -> dict:
        return {
            "uuid": self.uuid,
            "name": self.name,
            "host": self.host,
            "port": self.port,
            "model": self.model,
            "online": self.online,
            "codecs": list(self.codecs),
        }


def _clean_name(name: str, service_type: str = SERVICE_TYPE) -> str:
    """Strip the mDNS service suffix from a discovered instance name."""
    suffix = "." + service_type
    if name.endswith(suffix):
        name = name[: -len(suffix)]
    return name.strip().rstrip(".")


def _mark_devices_offline(found: dict[str, Device], clean: str) -> None:
    """Mark the device behind an mDNS removal event offline.

    Removal events carry the SRV instance name, while a device's `name` is the
    TXT `fn` when one exists: when the two differ, matching on `name` alone
    leaves a dead TV shown as online. Devices store the instance name they
    were discovered under (`srv`); the plain-name match is kept for records
    that predate the field.
    """
    for dev in found.values():
        if dev.srv == clean or dev.name == clean:
            dev.online = False


def _first_ipv4(addresses) -> str:
    """The receiver announces IPv4 and IPv6; the pipeline speaks IPv4."""
    for raw in addresses or []:
        try:
            addr = ipaddress.ip_address(str(raw))
        except ValueError:
            continue
        if addr.version == 4:
            return str(addr)
    return ""


def parse_txt(txt: str) -> dict:
    """Parse a DNS-SD TXT record into a dict.

    Handles both the zeroconf form (NUL-separated ``k=v``) and the avahi ``-p``
    form (each pair wrapped in double quotes).
    """
    props: dict[str, str] = {}
    text = str(txt or "").strip()
    if '"' in text:
        parts = [p for p in text.split('"') if p.strip()]
    else:
        parts = text.split("\x00")
    for chunk in parts:
        chunk = chunk.strip()
        if not chunk or "=" not in chunk:
            continue
        key, _, value = chunk.partition("=")
        props[key.strip()] = value.strip()
    return props


def _decode_props(properties) -> dict:
    """Decode a zeroconf ``ServiceInfo.properties`` mapping to str->str."""
    props: dict[str, str] = {}
    for key, value in (properties or {}).items():
        k = key.decode("utf-8", "replace") if isinstance(key, bytes) else str(key)
        v = value.decode("utf-8", "replace") if isinstance(value, bytes) else str(value)
        props[k] = v
    return props


def codecs_from_eureka(info: dict) -> list[str]:
    """Best-effort codec list from a Cast ``eureka_info`` payload.

    The receiver does not advertise codecs in a stable, documented field, so we
    look at the few places they have been observed and fall back to the safe
    H.264 default (R3) when nothing usable is found.
    """
    if not isinstance(info, dict):
        return list(DEFAULT_CODECS)
    detail = info.get("detail") if isinstance(info.get("detail"), dict) else info
    raw = None
    for key in ("supported_codecs", "codecs", "video_codecs"):
        if isinstance(detail.get(key), list):
            raw = detail[key]
            break
    if raw is None:
        return list(DEFAULT_CODECS)
    found: set[str] = set()
    for item in raw:
        name = str(item).lower()
        if "hevc" in name or "h265" in name or "h.265" in name:
            found.add("hevc")
        elif "h264" in name or "avc" in name or "h.264" in name:
            found.add("h264")
        elif "vp9" in name:
            found.add("vp9")
        elif "av1" in name:
            found.add("av1")
    ordered = [c for c in CODEC_ORDER if c in found]
    return ordered or list(DEFAULT_CODECS)


def parse_avahi(output: str) -> list[Device]:
    """Parse ``avahi-browse -rtp _googlecast._tcp`` output into devices.

    Resolved lines look like::

        =;wlan0;IPv4;Living Room;_googlecast._tcp;local;tv.local;192.168.1.5;8009;"id=...","md=Chromecast","fn=Living Room"
    """
    devices: dict[str, Device] = {}
    for line in str(output or "").splitlines():
        if not line.startswith("="):
            continue
        fields = line.split(";")
        if len(fields) < 10:
            continue
        name = fields[3]
        address = fields[7]
        try:
            port = int(fields[8])
        except ValueError:
            port = 8009
        props = parse_txt(fields[9])
        host = _first_ipv4([address])
        if not host:
            continue
        uuid = props.get("id", "")
        key = uuid or host
        devices[key] = Device(
            uuid=uuid,
            name=props.get("fn") or _clean_name(name),
            host=host,
            port=port,
            model=props.get("md", ""),
            online=True,
            codecs=list(DEFAULT_CODECS),
        )
    return sorted(devices.values(), key=lambda d: (d.name.lower(), d.host))


def manual_device(host: str, name: str = "") -> Device:
    """Build a device from a manually typed IP (mDNS-blocked fallback, R6)."""
    host = str(host or "").strip()
    return Device(
        uuid="",
        name=name or host,
        host=host,
        port=8009,
        model="",
        online=True,
        codecs=list(DEFAULT_CODECS),
    )


def _load_cache() -> dict:
    if not DEVICE_CACHE.exists():
        return {}
    try:
        data = json.loads(DEVICE_CACHE.read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else {}
    except (json.JSONDecodeError, OSError):
        return {}


@contextmanager
def _file_lock(path: Path):
    """Advisory exclusive lock around a state/cache read-modify-write."""
    try:
        import fcntl
    except ImportError:  # pragma: no cover - Linux-only project
        yield
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(str(path) + ".lock", "a", encoding="utf-8") as handle:
        try:
            fcntl.flock(handle, fcntl.LOCK_EX)
            yield
        finally:
            fcntl.flock(handle, fcntl.LOCK_UN)


def _save_cache(cache: dict) -> None:
    try:
        STATE_DIR.mkdir(parents=True, exist_ok=True)
        with _file_lock(DEVICE_CACHE):
            # Same symlink-safe atomic write as session.py's state file.
            _atomic.write_text(
                DEVICE_CACHE, json.dumps(cache, indent=2) + "\n")
    except OSError:
        pass


def _apply_cached_codecs(devices: list[Device], cache: dict) -> None:
    for dev in devices:
        cached = cache.get(dev.uuid or dev.host)
        if isinstance(cached, dict) and isinstance(cached.get("codecs"), list) and cached["codecs"]:
            dev.codecs = list(cached["codecs"])


def probe_codecs(host: str, timeout: float = EUREKA_TIMEOUT) -> list[str]:
    """Best-effort codec probe via the Cast ``eureka_info`` endpoint (R3)."""
    host_str = str(host or "").strip()
    if host_str.startswith("[") and host_str.endswith("]"):
        authority = host_str
    elif ":" in host_str:
        authority = f"[{host_str}]"
    else:
        authority = host_str
    url = f"http://{authority}:8008/setup/eureka_info?options=detail"
    try:
        with urllib.request.urlopen(url, timeout=timeout) as resp:
            info = json.loads(resp.read().decode("utf-8", "replace"))
    except Exception:  # noqa: BLE001 - a network probe must never be fatal
        return list(DEFAULT_CODECS)
    return codecs_from_eureka(info)


def _zeroconf_discover(timeout: float, log: logging.Logger) -> list[Device]:
    """One-shot mDNS browse; returns whatever resolved within ``timeout``."""
    try:
        from zeroconf import ServiceBrowser, ServiceListener, Zeroconf
    except ImportError as exc:
        log.warning("zeroconf unavailable: %s", exc)
        return []

    found: dict[str, Device] = {}

    class _Listener(ServiceListener):
        def _resolve(self, zc, type_, name):
            info = zc.get_service_info(type_, name, timeout=int(timeout * 1000))
            if info is None:
                return
            props = _decode_props(info.properties)
            host = _first_ipv4(info.parsed_addresses())
            if not host:
                return
            uuid = props.get("id", "")
            found[uuid or host] = Device(
                uuid=uuid,
                name=props.get("fn") or _clean_name(name),
                host=host,
                port=info.port or 8009,
                model=props.get("md", ""),
                online=True,
                codecs=list(DEFAULT_CODECS),
            )

        def add_service(self, zc, type_, name):  # noqa: N802
            self._resolve(zc, type_, name)

        def update_service(self, zc, type_, name):  # noqa: N802
            self._resolve(zc, type_, name)

        def remove_service(self, zc, type_, name):  # noqa: N802
            pass

    zc = None
    try:
        zc = Zeroconf()
        browser = ServiceBrowser(zc, SERVICE_TYPE, _Listener())
    except (OSError, RuntimeError) as exc:
        if zc is not None:
            try:
                zc.close()
            except Exception:  # noqa: BLE001 - cleanup must not mask the error
                pass
        log.warning("zeroconf discovery failed: %s", exc)
        return []
    try:
        time.sleep(timeout)
    finally:
        browser.cancel()
        zc.close()
    return sorted(found.values(), key=lambda d: (d.name.lower(), d.host))


def _avahi_discover(log: logging.Logger) -> list[Device]:
    """Fallback discovery via ``avahi-browse`` when zeroconf is unavailable."""
    if shutil.which("avahi-browse") is None:
        return []
    try:
        result = subprocess.run(
            ["avahi-browse", "-rtp", AVAHI_SERVICE_TYPE],
            capture_output=True, text=True, timeout=6,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        log.warning("avahi-browse failed: %s", exc)
        return []
    if result.returncode != 0:
        log.warning(
            "avahi-browse exited %s: %s",
            result.returncode, (result.stderr or "").strip(),
        )
        return []
    return parse_avahi(result.stdout)


def discover_once(timeout: float, log: logging.Logger, host: str = "") -> list[Device]:
    """Resolve the current device list, probing + caching codecs once per device."""
    if host:
        return [manual_device(host)]
    devices = _zeroconf_discover(timeout, log)
    if not devices:
        log.info("zeroconf found nothing; trying avahi-browse fallback")
        devices = _avahi_discover(log)
    cache = _load_cache()
    _apply_cached_codecs(devices, cache)
    changed = False
    for dev in devices:
        key = dev.uuid or dev.host
        if key not in cache:
            dev.codecs = probe_codecs(dev.host)
            cache[key] = {
                "name": dev.name, "model": dev.model,
                "host": dev.host, "codecs": dev.codecs,
            }
            changed = True
    if changed:
        _save_cache(cache)
    return devices


def _watch(args: argparse.Namespace, log: logging.Logger) -> int:
    """Long-lived zeroconf browser streaming incremental snapshots as JSONL."""
    if args.host:
        emit({
            "type": "discovery",
            "devices": [manual_device(args.host).as_dict()],
            "browsing": False,
        })
        emit({"type": "phase", "phase": "idle", "detail": "manual host"})
        return 0

    try:
        from zeroconf import ServiceBrowser, ServiceListener, Zeroconf
    except ImportError as exc:
        log.error("zeroconf unavailable: %s", exc)
        emit({"type": "phase", "phase": "error", "detail": f"zeroconf not available: {exc}"})
        return 1

    found: dict[str, Device] = {}
    lock = threading.Lock()
    cache = _load_cache()
    started = time.monotonic()

    def publish() -> None:
        with lock:
            devices = sorted(found.values(), key=lambda d: (d.name.lower(), d.host))
        # `browsing` keeps the panel spinner honest: an empty early snapshot
        # does not mean discovery has finished.
        browsing = not devices and (time.monotonic() - started) < DISCOVERY_SETTLE
        emit({
            "type": "discovery",
            "devices": [d.as_dict() for d in devices],
            "browsing": browsing,
        })

    class _Listener(ServiceListener):
        def _resolve(self, zc, type_, name):
            info = zc.get_service_info(type_, name, timeout=2000)
            if info is None:
                return
            props = _decode_props(info.properties)
            host = _first_ipv4(info.parsed_addresses())
            if not host:
                return
            uuid = props.get("id", "")
            key = uuid or host
            dev = Device(
                uuid=uuid,
                name=props.get("fn") or _clean_name(name),
                srv=_clean_name(name),
                host=host,
                port=info.port or 8009,
                model=props.get("md", ""),
                online=True,
                codecs=list(DEFAULT_CODECS),
            )
            cached = cache.get(key)
            if isinstance(cached, dict) and cached.get("codecs"):
                dev.codecs = list(cached["codecs"])
            else:
                dev.codecs = probe_codecs(dev.host)
                cache[key] = {
                    "name": dev.name, "model": dev.model,
                    "host": dev.host, "codecs": dev.codecs,
                }
                _save_cache(cache)
            with lock:
                found[key] = dev
            publish()

        def add_service(self, zc, type_, name):  # noqa: N802
            self._resolve(zc, type_, name)

        def update_service(self, zc, type_, name):  # noqa: N802
            self._resolve(zc, type_, name)

        def remove_service(self, zc, type_, name):  # noqa: N802
            clean = _clean_name(name)
            with lock:
                _mark_devices_offline(found, clean)
            publish()

    zc = None
    try:
        zc = Zeroconf()
        browser = ServiceBrowser(zc, SERVICE_TYPE, _Listener())
    except (OSError, RuntimeError) as exc:
        if zc is not None:
            try:
                zc.close()
            except Exception:  # noqa: BLE001 - cleanup must not mask the error
                pass
        log.error("zeroconf discovery failed: %s", exc)
        emit({"type": "phase", "phase": "error", "detail": f"zeroconf unavailable: {exc}"})
        return 1
    emit({"type": "phase", "phase": "discovering", "detail": "browsing mDNS"})
    publish()  # initial, possibly empty, snapshot (still marked `browsing`)

    stop = threading.Event()
    settled = False

    def _on_signal(signum, _frame):
        log.info("discovery signal %s received", signum)
        stop.set()

    signal.signal(signal.SIGINT, _on_signal)
    signal.signal(signal.SIGTERM, _on_signal)
    try:
        while not stop.is_set():
            if not settled and time.monotonic() - started >= DISCOVERY_SETTLE:
                settled = True
                publish()  # final empty snapshot with browsing=false
            time.sleep(0.5)
    finally:
        browser.cancel()
        zc.close()
    emit({"type": "phase", "phase": "idle", "detail": "discovery stopped"})
    return 0


# ---------------------------------------------------------------------------
# Commands
# ---------------------------------------------------------------------------
def cmd_discovery(args: argparse.Namespace) -> int:
    log = setup_logging(args.debug)
    if args.host:
        emit({"type": "discovery", "devices": [manual_device(args.host).as_dict()]})
        return 0
    if args.watch:
        return _watch(args, log)
    devices = discover_once(args.timeout, log)
    emit({"type": "discovery", "devices": [d.as_dict() for d in devices]})
    return 0


def cmd_stream(args: argparse.Namespace) -> int:
    log = setup_logging(args.debug)
    # Install the SIGINT/SIGTERM handlers before anything else: resolve_codec
    # probes ffmpeg (up to 10 s) and the wl-screenrec help probe runs too, and
    # a stop arriving before the handlers exist kills the process outright and
    # skips the teardown that would otherwise clean up the FIFO/tempdir.
    stop = threading.Event()

    def _on_signal(signum, _frame):
        log.info("signal %s received", signum)
        stop.set()

    signal.signal(signal.SIGINT, _on_signal)
    signal.signal(signal.SIGTERM, _on_signal)
    log.info(
        "stream start device=%s host=%s output=%s codec=%s fps=%s bitrate=%s port=%s",
        args.device, args.host, args.output, args.codec, args.fps, args.bitrate, args.port,
    )
    # Register early so the panel sees "starting" and `remove` can always find us.
    # Write the output under `name`: that is the key every lifecycle consumer
    # in session.py reads (`reconcile`, `remove`, `status`); `output` is kept
    # for the frontend's `name || output` fallback.
    stream_record = session_state.update_active({
        "pid": os.getpid(),
        "name": args.output,
        "ownedBy": session_state.OWNER,
        "output": args.output,
        "phase": "starting",
    }) or {}
    # Snapshot of the record this engine registered, used by the identity-
    # guarded writes below: a newer create's record must never be stamped by
    # an old engine between the startup-abort checks and the cast/stop writes.
    if not isinstance(stream_record, dict) or stream_record.get("pid") != os.getpid():
        stream_record = {"pid": os.getpid(), "name": args.output}

    if not args.device and not args.host:
        emit({"type": "phase", "phase": "error", "detail": "one of --device or --host is required"})
        # #94/#98: keep the session record in agreement with the terminal event.
        # Identity-guarded: never stamp a concurrent create's fresh record.
        session_state.mark_stopped_if(stream_record, "error")
        return 1

    try:
        import pychromecast
    except ImportError as exc:
        log.error("pychromecast unavailable: %s", exc)
        emit({"type": "phase", "phase": "error", "detail": f"pychromecast not available: {exc}"})
        session_state.mark_stopped_if(stream_record, "error")
        return 1

    emit({"type": "phase", "phase": "starting", "detail": "preparing pipeline"})

    device_info = session_state.device_info(args.device, args.host)
    device_codecs = list(device_info.get("codecs") or [])
    receiver_host = args.host or str(device_info.get("host") or "")
    codec = resolve_codec(
        args.codec, log, codecs=device_codecs,
        host=receiver_host, device_uuid=args.device,
        allow_experimental_av1=args.experimental_av1,
    )
    gop = args.gop or max(1, args.fps // 2)
    render_node = detect_render_node(args.render_node)
    try:
        backend = detect_capture_backend(args.backend, log, ll_hls=not args.no_ll)
    except RuntimeError as exc:
        # #98: fail before binding a port or spawning anything when no
        # capture tool exists; a clear error phase beats a later opaque
        # "could not start capture pipeline" from Popen.
        log.error("%s", exc)
        emit({"type": "phase", "phase": "error", "detail": str(exc)})
        session_state.mark_stopped_if(stream_record, "error")
        return 1
    log.info("capture backend=%s render-node=%s codec=%s gop=%s", backend, render_node, codec, gop)

    # The capture tools are Wayland clients: a missing display makes them exit
    # immediately, so validate the environment before binding or spawning
    # anything (same fail-fast shape as the backend check above).
    env_error = _wayland_ready()
    if env_error:
        log.error("%s", env_error)
        emit({"type": "phase", "phase": "error", "detail": env_error})
        session_state.mark_stopped_if(stream_record, "error")
        return 1

    buf = HlsBuffer(
        part_dur=args.part_dur,
        seg_parts=args.seg_parts,
        list_parts=args.list_parts,
        keep_segments=args.keep_segments,
        ll_parts=not args.no_ll,
    )

    debug_dir = None
    capture_log = None

    # The stream URL must point at this machine, so resolve the local LAN
    # address first and bind the HTTP server to exactly that interface rather
    # than 0.0.0.0 (M3 [perf]).
    ip = lan_ip()
    # The stream server has no other authentication. An unguessable token in
    # the path keeps any web page the user visits from fetching the live
    # screen through CORS, while the receiver simply follows the URL it was
    # given. `token_urlsafe(24)` is 192 bits.
    stream_token = secrets.token_urlsafe(24)
    url = f"http://{ip}:{args.port}/{stream_token}/stream.m3u8"
    handler = make_handler(buf, log, stream_token)
    srv = None
    run_dir = None
    cap = ff = None
    mc = None
    browser = None
    terminal_phase = ""
    failed = False

    def _aborted_during_startup(step: str) -> bool:
        """True when a stop arrived mid-startup: unwind cleanly right now.

        Startup blocks for tens of seconds (buffer, discovery, connect,
        takeover, playback) while session.py SIGKILLs after 6 s, so a stop
        during startup must abort between the steps into the finally below --
        otherwise it is never seen, the FIFO/tempdir leak and the record
        freezes on "starting".
        """
        nonlocal terminal_phase
        if not stop.is_set():
            return False
        log.info("stop received during %s; aborting startup", step)
        terminal_phase = "stopped"
        return True

    try:
        try:
            srv = _HlsServer((ip, args.port), handler)
        except OSError as exc:
            log.error("cannot bind %s:%s: %s", ip, args.port, exc)
            emit({
                "type": "phase", "phase": "error",
                "detail": f"cannot bind {ip}:{args.port}: {exc}",
            })
            terminal_phase = "error"
            failed = True
            return 1
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        log.info("serving %s", url)

        # Debug dumps are opt-in and best-effort, but creating their directory
        # is fallible (ENOSPC/EACCES). It must happen inside the guarded
        # region so a failure unwinds via the finally below (server shutdown,
        # mark_stopped) instead of leaking the bound socket and leaving the
        # session stuck in "starting" (#80).
        if args.debug:
            debug_dir = DEBUG_DIR
            _atomic.secure_dir(debug_dir)

        # Capture -> encode. The capture tool encodes; ffmpeg remuxes to
        # fragmented MP4. The FIFO is a pipe (not a buffer); segments
        # themselves stay in RAM.
        run_dir = Path(tempfile.mkdtemp(prefix="omascreencast-"))
        fifo = run_dir / "capture.stream"
        os.mkfifo(fifo)

        # Capture stderr into a debug artifact instead of discarding it: VAAPI
        # init failures, unsupported codecs and missing displays used to
        # surface only as a bare "capture/encode exited". A file (like the
        # debug dumps) keeps the merged stream.log readable; when the file
        # cannot be created the pipeline must still run.
        capture_log_path = run_dir / "capture.log"
        stderr_target = subprocess.DEVNULL
        try:
            capture_log = capture_log_path.open("ab")
            stderr_target = capture_log
        except OSError as exc:
            log.warning("capture.log unavailable (%s); capture stderr is discarded", exc)

        cap = subprocess.Popen(
            capture_command(
                backend, args.output, args.fps, codec, render_node,
                args.bitrate, gop, fifo,
                help_text=tool_help("wl-screenrec") if backend == "wl-screenrec" else "",
            ),
            stdout=subprocess.DEVNULL, stderr=stderr_target,
        )
        ff = subprocess.Popen(
            [
                "ffmpeg", "-hide_banner", "-loglevel", "error", "-i", str(fifo),
                "-c", "copy",
                "-movflags", "frag_keyframe+empty_moov+default_base_moof",
                "-f", "mp4", "-",
            ],
            stdout=subprocess.PIPE, stderr=stderr_target,
        )
        threading.Thread(
            target=guarded_segmenter,
            args=(ff, buf, log, debug_dir, stream_record), daemon=True
        ).start()

        # Start casting as soon as the init segment and two parts exist
        # (condition wait, not a fixed polling loop): shorter time-to-first-frame.
        if not buf.wait_ready(timeout=10, stop=stop):
            if _aborted_during_startup("buffer"):
                return 0
            log.error("pipeline produced no segments in time")
            emit({"type": "phase", "phase": "error", "detail": "no segments produced"})
            # #97: early error returns must agree with the finally block.
            terminal_phase = "error"
            failed = True
            return 1

        emit({"type": "phase", "phase": "discovering", "detail": "locating receiver"})
        cast = None
        if args.host:
            # A manual IP must not pay the fixed mDNS browse timeout (10 s).
            # Connect directly first; discovery is only a fallback (R6).
            try:
                cast = _cast_from_host(
                    args.host, log, uuid=args.device,
                    name=str(device_info.get("name") or ""),
                    model=str(device_info.get("model") or ""),
                )
            except Exception as exc:  # noqa: BLE001
                log.warning("direct connect to %s failed: %s", args.host, exc)
        if cast is None:
            casts, browser = pychromecast.get_chromecasts(timeout=10)
            cast = _select_cast(casts, args.device, args.host)
        if cast is None:
            if _aborted_during_startup("discovery"):
                return 0
            log.error("receiver not found device=%s host=%s", args.device, args.host)
            emit({"type": "phase", "phase": "error", "detail": "receiver not found"})
            terminal_phase = "error"
            failed = True
            return 1
        if _aborted_during_startup("discovery"):
            return 0

        try:
            cast.wait(timeout=10)
        except TypeError:  # older pychromecast: no timeout argument
            cast.wait()
        if _aborted_during_startup("connect"):
            return 0
        # Force the Default Media Receiver to the foreground. Without this a
        # native app (Spotify et al.) keeps the session and play_media is
        # silently ignored.
        if not force_takeover(cast, log):
            log.warning("receiver takeover failed; sending LOAD anyway")
        if _aborted_during_startup("takeover"):
            return 0
        mc = cast.media_controller
        drop: dict[str, str] = {}
        drop_seen = threading.Event()

        def _on_drop(reason: str) -> None:
            if not drop_seen.is_set():
                drop["reason"] = reason
                drop_seen.set()

        listener = _ReceiverDropListener(_on_drop)
        try:
            mc.register_status_listener(listener)
        except Exception as exc:  # noqa: BLE001
            log.debug("register_status_listener: %s", exc)
        try:
            # The same listener also tracks the Cast channel: a receiver whose
            # socket dies produces no media-status callback at all, so without
            # this the engine would keep encoding into the void forever.
            cast.register_connection_listener(listener)
        except Exception as exc:  # noqa: BLE001
            log.debug("register_connection_listener: %s", exc)

        mc.play_media(url, HLS_MIME)
        state = wait_for_playback(mc, timeout=PLAYBACK_START_TIMEOUT, stop=stop)
        if _aborted_during_startup("playback"):
            return 0
        if state not in ("PLAYING", "BUFFERING"):
            log.error("receiver did not start playback (state=%s)", state)
            emit({
                "type": "phase", "phase": "error",
                "detail": f"receiver did not start playback (state={state})",
            })
            terminal_phase = "error"
            failed = True
            return 1

        if not session_state.update_active_if(stream_record, {
            "pid": os.getpid(),
            "deviceUuid": args.device,
            "url": url,
            "port": args.port,
            "codec": codec,
            "phase": "casting",
            "startedAt": _utc_now(),
        }):
            # The record changed hands during startup: a concurrent create
            # owns the session file now. Stamping its fresh record would
            # describe a session we do not own, so keep the writes off.
            log.warning("session record changed hands; cast update skipped")
            return 1
        emit({"type": "phase", "phase": "casting", "url": url, "device": args.device})
        log.info("casting %s", url)

        deadline = time.time() + args.duration if args.duration else None
        while not stop.is_set():
            if deadline is not None and time.time() >= deadline:
                break
            if drop_seen.is_set():
                terminal_phase = "disconnected"
                reason = drop.get("reason") or "receiver disconnected"
                log.warning("receiver disappeared: %s", reason)
                emit({"type": "phase", "phase": "disconnected", "detail": reason})
                break
            if cap.poll() is not None or ff.poll() is not None:
                log.warning("pipeline process exited early")
                emit({"type": "phase", "phase": "error",
                      "detail": _capture_exit_detail(capture_log_path)})
                # #94: keep the session file, terminal event and exit code in
                # agreement instead of reporting a clean stop afterwards.
                terminal_phase = "error"
                failed = True
                break
            time.sleep(0.5)
    except (OSError, subprocess.SubprocessError) as exc:
        # A missing capture tool or ffmpeg must surface as an error phase
        # (the QML side keys on it); otherwise the finally below would emit a
        # misleading idle/"stopped" for a stream that never started.
        terminal_phase = "error"
        failed = True
        emit({
            "type": "phase", "phase": "error",
            "detail": f"could not start capture pipeline: {exc}",
        })
    except Exception as exc:  # noqa: BLE001
        # Any other crash in the stream body (e.g. a pychromecast protocol
        # error, or a runtime failure in the segmenter/HTTP paths) must also
        # surface as an error phase: falling through to the finally below
        # would report a clean stop for a crashed cast (#94 agreement).
        terminal_phase = "error"
        failed = True
        emit({
            "type": "phase", "phase": "error",
            "detail": f"stream failed: {exc}",
        })
    finally:
        if capture_log is not None:
            try:
                capture_log.close()
            except Exception:  # noqa: BLE001 - teardown still handles it
                pass
        if mc is not None and 'listener' in locals():
            try:
                mc.unregister_status_listener(listener)
            except Exception:  # noqa: BLE001
                pass
        _teardown(cap, ff, srv, mc, run_dir, log, browser=browser)
        if terminal_phase:
            # Identity-guarded: only stamp when the record still belongs to
            # this engine (a newer create's record must never be marked
            # pid-less "stopped" by an old engine's teardown).
            session_state.mark_stopped_if(stream_record, terminal_phase)
            log.info("stream ended (%s); buffer stats=%s", terminal_phase, buf.stats())
        else:
            session_state.mark_stopped_if(stream_record)
            log.info("stream stopped; buffer stats=%s", buf.stats())
            emit({"type": "phase", "phase": "idle", "detail": "stopped"})
    return 1 if failed else 0


def cmd_stop(args: argparse.Namespace) -> int:
    log = setup_logging(False)
    active = session_state.load().get("active") or {}
    pid = active.get("pid")
    if not pid:
        emit({"type": "phase", "phase": "idle", "detail": "no active session"})
        return 0

    log.info("stopping pid %s (device=%s)", pid, active.get("deviceUuid"))
    if not session_state.stop_process(pid):
        log.error("pid %s did not exit", pid)
        emit({"type": "phase", "phase": "error", "detail": f"cannot stop pid {pid}"})
        return 1

    # Identity-guarded: the stop of the old pid can take up to ~6 s, during
    # which a concurrent create may install a fresh record — that record must
    # never be stamped pid-less "stopped" by this stop.
    if not session_state.mark_stopped_if(active, "stopped"):
        log.warning("session record changed hands; stop stamp skipped")
        return 0
    emit({"type": "phase", "phase": "idle", "detail": "stopped"})
    return 0


# Cast-session remote commands (issue: "Google TV remote"). The Android TV
# Remote protocol (tv_remote.py) drives the D-pad and system keys; these
# volume/media actions go through the Cast receiver instead, so they work for
# plain Chromecasts too. One JSONL event per invocation, like cmd_stop.
CAST_REMOTE_COMMANDS = (
    "volume-up", "volume-down", "mute", "unmute", "play", "pause", "stop",
)


def cmd_remote(args: argparse.Namespace) -> int:
    log = setup_logging(False)
    # The positional is `action`, not `command`: the subparser already stores
    # the subcommand name ("remote") in args.command.
    command = str(args.action or "").strip().lower()
    actions = {
        "volume-up": lambda cast: cast.volume_up(),
        "volume-down": lambda cast: cast.volume_down(),
        "mute": lambda cast: cast.set_volume_muted(True),
        "unmute": lambda cast: cast.set_volume_muted(False),
        "play": lambda cast: cast.media_controller.play(),
        "pause": lambda cast: cast.media_controller.pause(),
        "stop": lambda cast: cast.media_controller.stop(),
    }
    if command not in actions:
        emit({"type": "error", "reason": "unknown_command",
              "detail": f"unknown remote command {command!r}; expected one of: "
                        + ", ".join(CAST_REMOTE_COMMANDS)})
        return 1
    try:
        cast = _cast_from_host(args.host, log)
        # The socket worker only starts on wait(): without it the action races
        # a never-connected receiver and fails as unreachable (cmd_stream
        # waits the same way).
        try:
            cast.wait(timeout=10)
        except TypeError:  # older pychromecast: no timeout argument
            cast.wait()
        actions[command](cast)
    except Exception as exc:  # noqa: BLE001 - one JSONL error line, no traceback
        log.error("remote %s on %s failed: %s", command, args.host, exc)
        emit({"type": "error", "reason": "receiver_unreachable",
              "detail": f"cannot reach receiver {args.host}: {exc}"})
        return 1
    emit({"type": "cast_remote", "command": command, "host": args.host, "ok": True})
    return 0


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------
def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    disc = sub.add_parser("discovery", help="discover Chromecast devices")
    disc.add_argument("--timeout", type=float, default=DEFAULT_DISCOVERY_TIMEOUT,
                      help="seconds to browse mDNS in one-shot mode")
    disc.add_argument("--watch", action="store_true",
                      help="keep a long-lived browser and stream incremental JSONL snapshots")
    disc.add_argument("--host", default="", help="manual receiver IP (skips mDNS, R6)")
    disc.add_argument("--debug", action="store_true", help="verbose logging")

    stream = sub.add_parser("stream", help="capture a virtual output and cast it")
    stream.add_argument("--device", default="", help="receiver uuid")
    stream.add_argument("--host", default="", help="receiver IP (alternative to --device)")
    stream.add_argument("--output", default="HEADLESS-1", help="HEADLESS-* output name")
    stream.add_argument("--codec", default="auto", choices=("auto", "hevc", "h264", "vp9", "av1"))
    stream.add_argument("--fps", type=int, default=30)
    stream.add_argument("--bitrate", default="6M", help="encoder bitrate, e.g. 6M")
    stream.add_argument("--render-node", default=DEFAULT_RENDER_NODE,
                        help="VAAPI render node ('auto' enumerates /dev/dri/renderD*)")
    stream.add_argument("--backend", default="auto",
                        choices=("auto", "wf-recorder", "wl-screenrec"),
                        help="capture backend (auto prefers wf-recorder while "
                             "LL-HLS parts are enabled, wl-screenrec otherwise)")
    stream.add_argument("--experimental-av1", action="store_true",
                        help="allow AV1 negotiation (off by default)")
    stream.add_argument("--port", type=int, default=DEFAULT_PORT, help="local HTTP port")
    stream.add_argument("--gop", type=int, default=0, help="encoder GOP in frames (0 = fps/2)")
    stream.add_argument("--part-dur", type=float, default=PART_DUR, help="seconds per partial segment")
    stream.add_argument("--seg-parts", type=int, default=SEG_PARTS, help="parts per full segment")
    stream.add_argument("--list-parts", type=int, default=LIST_PARTS, help="parts kept in the ring buffer")
    stream.add_argument("--keep-segments", type=int, default=KEEP_SEGMENTS, help="full segments kept")
    stream.add_argument("--no-ll", action="store_true", help="plain fMP4 HLS (no LL-HLS tags)")
    stream.add_argument("--duration", type=float, default=0.0, help="auto-stop after N seconds (0 = until signalled)")
    stream.add_argument("--debug", action="store_true",
                        help="verbose logging + dump segments to ~/.local/state/omascreencast/debug")

    stop = sub.add_parser("stop", help="stop the active cast")

    remote = sub.add_parser(
        "remote", help="cast-session remote: volume and media keys (JSONL)")
    remote.add_argument("--host", required=True, help="receiver IP address")
    remote.add_argument("action", choices=CAST_REMOTE_COMMANDS,
                        help="volume-up | volume-down | mute | unmute | play | pause | stop")

    return parser.parse_args()


def main() -> int:
    args = parse_args()
    handlers = {"discovery": cmd_discovery, "stream": cmd_stream, "stop": cmd_stop,
                "remote": cmd_remote}
    try:
        return handlers[args.command](args)
    except (OSError, subprocess.SubprocessError) as exc:
        # Any exception escaping a cmd_* handler (e.g. a capture-tool or
        # ffmpeg spawn failure in cmd_stream) must surface as a machine
        # readable phase event, not a raw traceback: the panel keys on
        # `phase: "error"` and `session.py events` follows this stdout.
        emit({"type": "phase", "phase": "error",
              "detail": f"{args.command} failed: {exc}"})
        return 1
    except Exception as exc:  # noqa: BLE001
        # Same contract for every other runtime error: a raw traceback would
        # break the JSONL stdout the panel and `events` parse.
        emit({"type": "phase", "phase": "error",
              "detail": f"{args.command} failed: {exc}"})
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
