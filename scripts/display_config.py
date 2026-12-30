#!/usr/bin/env python3
"""omascreencast display configuration (M4).

Reads and updates Omarchy Quattro's Hyprland monitor rules in
``~/.config/hypr/monitors.lua``, which use the Lua form:

    hl.monitor({ output = "eDP-1", mode = "1920x1080@60", position = "0x0",
                 scale = 1, transform = 0, disabled = false, mirror = "" })

    hl.env("GDK_SCALE", tostring(omarchy_gdk_scale))

Design rules
------------
- **Literal-only editing.** The file is never evaluated. A small scanner finds
  ``hl.monitor({...})`` calls while skipping strings and comments; only literal
  field *values* are rewritten, and new rules are rendered from validated
  literals. ``hl.env(...)`` and unknown / variable-valued fields are preserved.
- **Runtime changes are ephemeral.** ``apply`` uses ``hyprctl eval`` with a
  rendered ``hl.monitor({...})`` rule (``hyprctl keyword monitor`` is rejected
  on this Hyprland build — Spike I).
- **Persistence is explicit and safe.** ``save`` applies the rule at runtime,
  backs up ``monitors.lua``, writes atomically, and validates the generated
  source before replacing the file. Persistence uses a stable selector
  (``desc:<description>`` when known, otherwise the output name).
- Never change the firewall, never invoke sudo.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import shutil
import subprocess
import tempfile
from datetime import datetime, timezone
from pathlib import Path

DEFAULT_CONFIG = Path.home() / ".config" / "hypr" / "monitors.lua"

MONITOR_KEYS = ("output", "mode", "position", "scale", "transform", "disabled", "mirror")
_ORDER = {key: index for index, key in enumerate(MONITOR_KEYS)}

_NAME_RE = re.compile(r"^[A-Za-z0-9._:-]+$")
# `@Hz` is optional (real-world spellings include a bare `WxH`, and a monitor
# may report a one-digit rate such as `1024x768@5`), so a refreshless live
# snapshot can still be validated for rollback instead of failing silently.
_MODE_RE = re.compile(r"^(\d{2,5}x\d{2,5}(?:@\d{1,3}(?:\.\d+)?)?|preferred|highres|highrr|auto)$")
_POSITION_RE = re.compile(r"^-?\d+x-?\d+$")
_NUMBER_RE = re.compile(r"^-?\d+(?:\.\d+)?$")
_KEY_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
_LONG_OPEN_RE = re.compile(r"\[(=*)\[")


class ConfigError(ValueError):
    """A rule or the config source could not be parsed/validated safely."""


# ---------------------------------------------------------------------------
# Literal Lua scanning (never evaluates user code)
# ---------------------------------------------------------------------------
def _skip_string(text: str, index: int) -> int:
    """Return the index just past the quoted string starting at ``index``."""
    quote = text[index]
    i = index + 1
    while i < len(text):
        char = text[i]
        if char == "\\":
            i += 2
            continue
        if char == quote:
            return i + 1
        i += 1
    return len(text)


def _long_bracket_end(text: str, index: int) -> int | None:
    """Return the index past a Lua long-bracket literal, or None.

    Handles ``[[...]]`` and the levelled ``[=[...]=]`` forms used by long
    strings and long comments. Without this, text inside documentation could be
    mistaken for a real ``hl.monitor`` call.
    """
    match = _LONG_OPEN_RE.match(text, index)
    if match is None:
        return None
    close = "]" + match.group(1) + "]"
    end = text.find(close, match.end())
    return len(text) if end < 0 else end + len(close)


def _skip_comment(text: str, index: int) -> int:
    """Return the index just past a Lua comment starting at ``index``."""
    if text.startswith("--", index):
        long_end = _long_bracket_end(text, index + 2)
        if long_end is not None:
            return long_end
    end = text.find("\n", index)
    return len(text) if end < 0 else end + 1


def _mask_comments(text: str) -> str:
    """Blank out Lua comments while preserving length and line breaks.

    Masking keeps character offsets valid, so callers can search or slice the
    returned text and still map positions back onto the original source.
    """
    out: list[str] = []
    i = 0
    while i < len(text):
        if text.startswith("--", i):
            end = _skip_comment(text, i)
            out.append("".join("\n" if char == "\n" else " " for char in text[i:end]))
            i = end
            continue
        char = text[i]
        if char in ("'", '"'):
            end = _skip_string(text, i)
            out.append(text[i:end])
            i = end
            continue
        if char == "[":
            long_end = _long_bracket_end(text, i)
            if long_end is not None:
                out.append(text[i:long_end])
                i = long_end
                continue
        out.append(char)
        i += 1
    return "".join(out)


def _find_matching(text: str, open_index: int, open_ch: str, close_ch: str) -> int:
    """Find the matching close delimiter, skipping strings and comments."""
    depth = 0
    i = open_index
    while i < len(text):
        if text.startswith("--", i):
            i = _skip_comment(text, i)
            continue
        char = text[i]
        if char in ("'", '"'):
            i = _skip_string(text, i)
            continue
        if char == "[":
            long_end = _long_bracket_end(text, i)
            if long_end is not None:
                i = long_end
                continue
        if char == open_ch:
            depth += 1
        elif char == close_ch:
            depth -= 1
            if depth == 0:
                return i
        i += 1
    raise ConfigError(f"unbalanced {open_ch!r} in monitor config")


def _is_ident_char(char: str) -> bool:
    return char.isalnum() or char == "_"


def find_monitor_calls(text: str) -> list[tuple[int, int]]:
    """Return ``(start, end)`` spans of every ``hl.monitor(...)`` call."""
    calls: list[tuple[int, int]] = []
    i = 0
    marker = "hl.monitor"
    while i < len(text):
        if text.startswith("--", i):
            i = _skip_comment(text, i)
            continue
        if text[i] in ("'", '"'):
            i = _skip_string(text, i)
            continue
        if text[i] == "[":
            long_end = _long_bracket_end(text, i)
            if long_end is not None:
                i = long_end
                continue
        if text.startswith(marker, i):
            before_ok = i == 0 or not _is_ident_char(text[i - 1])
            after = i + len(marker)
            after_ok = after >= len(text) or not _is_ident_char(text[after])
            j = after
            while j < len(text) and text[j].isspace():
                j += 1
            if before_ok and after_ok and j < len(text) and text[j] == "(":
                close = _find_matching(text, j, "(", ")")
                calls.append((i, close + 1))
                i = close + 1
                continue
        i += 1
    return calls


def _split_top_level(text: str, separator: str = ",") -> list[tuple[int, int]]:
    """Split on ``separator`` outside strings/braces; return (start, end) spans."""
    spans: list[tuple[int, int]] = []
    depth = 0
    start = 0
    i = 0
    while i < len(text):
        if text.startswith("--", i):
            i = _skip_comment(text, i)
            continue
        char = text[i]
        if char in ("'", '"'):
            i = _skip_string(text, i)
            continue
        if char == "[":
            long_end = _long_bracket_end(text, i)
            if long_end is not None:
                i = long_end
                continue
        if char in "{([":
            depth += 1
        elif char in "})]":
            depth -= 1
        elif char == separator and depth == 0:
            spans.append((start, i))
            start = i + 1
        i += 1
    spans.append((start, len(text)))
    return [(a, b) for a, b in spans if text[a:b].strip()]


def _parse_lua_string(raw: str) -> tuple[str, int] | None:
    """Parse a quoted Lua string prefix; return (value, consumed) or None."""
    if not raw or raw[0] not in ("'", '"'):
        return None
    quote = raw[0]
    out: list[str] = []
    i = 1
    while i < len(raw):
        char = raw[i]
        if char == "\\" and i + 1 < len(raw):
            nxt = raw[i + 1]
            if nxt.isdigit():
                # Lua decimal escape: up to three digits. Our renderer always
                # emits three, so a following digit is never absorbed.
                digits = raw[i + 1:i + 4]
                take = 0
                while take < len(digits) and digits[take].isdigit():
                    take += 1
                if take == 0:
                    return None
                value = int(digits[:take])
                if value > 255:
                    return None
                out.append(chr(value))
                i += 1 + take
                continue
            out.append({"n": "\n", "r": "\r", "t": "\t"}.get(nxt, nxt))
            i += 2
            continue
        if char == quote:
            return "".join(out), i + 1
        out.append(char)
        i += 1
    return None


def _parse_literal(raw: str):
    """Return the literal value of ``raw``, or ``None`` when it is not literal."""
    text = raw.strip()
    if not text:
        return None
    string = _parse_lua_string(text)
    if string is not None:
        value, consumed = string
        return value if text[consumed:].strip() == "" else None
    if text == "true":
        return True
    if text == "false":
        return False
    if _NUMBER_RE.match(text):
        try:
            if "." in text:
                value = float(text)
                # A decimal literal with enough digits before the point
                # overflows to infinity. Treat it as non-literal so callers
                # preserve it instead of emitting invalid JSON (`Infinity`).
                return value if math.isfinite(value) else None
            return int(text)
        except (ValueError, OverflowError):
            # Python bounds int() digit strings (3.11+); an absurdly long
            # literal is not safely usable, so treat it as non-literal and
            # preserve it rather than escaping as a raw ValueError.
            return None
    return None


def _table_entries(call: str) -> tuple[list[dict], int, int]:
    """Parse ``hl.monitor({ key = value, ... })``.

    Returns ``(entries, brace_open, brace_close)`` where each entry has
    ``key``, ``value`` (literal or None), ``start``/``end`` value spans, and
    ``raw``. Spans are relative to ``call``.
    """
    paren = call.find("(")
    if paren < 0:
        raise ConfigError("monitor call has no argument list")
    brace = call.find("{", paren)
    if brace < 0:
        raise ConfigError("monitor call has no rule table")
    brace_close = _find_matching(call, brace, "{", "}")
    body = call[brace + 1:brace_close]

    entries: list[dict] = []
    for rel_start, rel_end in _split_top_level(body):
        chunk = body[rel_start:rel_end]
        # Comments are whitespace for the purpose of locating the key/value
        # split, but they must not become part of the key.
        masked = _mask_comments(chunk)
        eq = _find_assignment(masked)
        if eq < 0:
            continue
        key = masked[:eq].strip()
        if not _KEY_RE.match(key):
            continue
        value_raw = masked[eq + 1:]
        # Offset of the trimmed value within the original call.
        lead = len(value_raw) - len(value_raw.lstrip())
        value_start = brace + 1 + rel_start + eq + 1 + lead
        value_text = value_raw.strip()
        value_end = value_start + len(value_text)
        entries.append({
            "key": key,
            "raw": value_text,
            "value": _parse_literal(value_text),
            "start": value_start,
            "end": value_end,
        })
    return entries, brace, brace_close


def _has_trailing_comma(text: str) -> bool:
    """Return True when ``text`` ends with a comma outside comments."""
    out: list[str] = []
    i = 0
    while i < len(text):
        if text.startswith("--", i):
            i = _skip_comment(text, i)
            continue
        out.append(text[i])
        i += 1
    return "".join(out).rstrip().endswith(",")


def _first_comment(text: str) -> int:
    """Return the index of the first Lua comment in ``text``, or -1."""
    i = 0
    while i < len(text):
        if text.startswith("--", i):
            return i
        if text[i] in ("'", '"'):
            i = _skip_string(text, i)
            continue
        if text[i] == "[":
            long_end = _long_bracket_end(text, i)
            if long_end is not None:
                i = long_end
                continue
        i += 1
    return -1


def _find_assignment(chunk: str) -> int:
    depth = 0
    i = 0
    while i < len(chunk):
        if chunk.startswith("--", i):
            i = _skip_comment(chunk, i)
            continue
        char = chunk[i]
        if char in ("'", '"'):
            i = _skip_string(chunk, i)
            continue
        if char == "[":
            long_end = _long_bracket_end(chunk, i)
            if long_end is not None:
                i = long_end
                continue
        if char in "{([":
            depth += 1
        elif char in "})]":
            depth -= 1
        elif char == "=" and depth == 0:
            return i
        i += 1
    return -1


def parse_rules(text: str) -> list[dict]:
    """Parse every ``hl.monitor`` call into a plain dict rule."""
    rules: list[dict] = []
    for start, end in find_monitor_calls(text):
        call = text[start:end]
        try:
            entries, _brace, _close = _table_entries(call)
        except ConfigError:
            # A non-table call (legacy string form, etc.) must not make every
            # other rule unreadable.
            continue
        fields = {e["key"]: e["value"] for e in entries}
        raw = {e["key"]: e["raw"] for e in entries}
        output = fields.get("output")
        rules.append({
            "start": start,
            "end": end,
            "output": output if isinstance(output, str) else "",
            "fields": {k: v for k, v in fields.items() if v is not None},
            "nonLiteral": sorted(k for k, v in fields.items() if v is None),
            "raw": raw,
        })
    return rules


# ---------------------------------------------------------------------------
# Validation + rendering
# ---------------------------------------------------------------------------
def _has_forbidden_char(text: str) -> bool:
    """True when a string literal would be unsafe or unreadable in Lua.

    Quotes and backslashes cannot be escaped reliably in every hand-edited
    consumer, and C0 control characters (plus DEL) would corrupt monitors.lua
    even through the ``\\ddd`` escape the renderer emits.
    """
    return (any(ch in text for ch in "\"'\\")
            or any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in text))


def _validate_output(value) -> str:
    text = str(value)
    if not text or len(text) > 128:
        raise ConfigError(f"invalid output selector: {text!r}")
    if _has_forbidden_char(text):
        raise ConfigError(f"invalid output selector: {text!r}")
    # `desc:<free text>` is allowed; a plain output name is stricter.
    if text.startswith("desc:"):
        return text
    if not _NAME_RE.match(text):
        raise ConfigError(f"invalid output name: {text!r}")
    return text


def validate_field(key: str, value):
    """Validate one literal field value; return its normalized Python value."""
    if key not in MONITOR_KEYS:
        raise ConfigError(f"unknown monitor field: {key!r}")
    if key == "output":
        return _validate_output(value)
    if key == "mode":
        mode = str(value)
        if not _MODE_RE.match(mode):
            raise ConfigError(
                f"invalid mode: {mode!r} (expected WxH, WxH@Hz or preferred)")
        return mode
    if key == "position":
        position = str(value)
        if not _POSITION_RE.match(position):
            raise ConfigError(f"invalid position: {position!r} (expected XxY)")
        return position
    if key == "scale":
        try:
            scale = float(value)
        except (TypeError, ValueError, OverflowError) as exc:
            raise ConfigError(f"invalid scale: {value!r}") from exc
        if not math.isfinite(scale) or not 0 < scale <= 4:
            raise ConfigError(f"invalid scale: {value!r} (expected 0 < scale <= 4)")
        return scale
    if key == "transform":
        if isinstance(value, bool):
            raise ConfigError(f"invalid transform: {value!r}")
        try:
            transform = int(value)
        except (TypeError, ValueError, OverflowError) as exc:
            raise ConfigError(f"invalid transform: {value!r}") from exc
        if transform not in range(0, 8):
            raise ConfigError(f"invalid transform: {value!r} (expected 0-7)")
        return transform
    if key == "disabled":
        if not isinstance(value, bool):
            raise ConfigError(f"invalid disabled: {value!r} (expected true/false)")
        return value
    if key == "mirror":
        mirror = str(value)
        if _has_forbidden_char(mirror):
            raise ConfigError(f"invalid mirror target: {mirror!r}")
        return mirror
    raise ConfigError(f"unknown monitor field: {key!r}")


def normalize_rule(rule: dict) -> dict:
    """Validate a rule mapping and return only literal monitor fields."""
    if not isinstance(rule, dict):
        raise ConfigError("rule must be a JSON object")
    fields: dict = {}
    for key, value in rule.items():
        if key in ("name", "description"):
            continue
        if key not in MONITOR_KEYS:
            raise ConfigError(f"unknown monitor field: {key!r}")
        fields[key] = validate_field(key, value)
    if not fields.get("output"):
        name = rule.get("name")
        if name:
            fields["output"] = validate_field("output", name)
    if not fields.get("output"):
        raise ConfigError("rule requires an 'output' or 'name'")
    return fields


def _fmt_number(value) -> str:
    number = float(value)
    return str(int(number)) if number.is_integer() else str(number)


def _lua_string(value) -> str:
    """Render a Lua 5.3 double-quoted string literal.

    json.dumps would emit ``\\uXXXX`` for control characters, which is not
    valid Lua (it needs ``\\ddd`` or ``\\u{...}``), so control bytes are
    rendered as three-digit decimal escapes instead — always three digits, so
    a following digit can never be absorbed into the escape.
    """
    escapes = {"\"": "\\\"", "\\": "\\\\", "\n": "\\n", "\r": "\\r", "\t": "\\t"}
    out = ['"']
    for char in str(value):
        if char in escapes:
            out.append(escapes[char])
        elif ord(char) < 0x20 or ord(char) == 0x7F:
            out.append(f"\\{ord(char):03d}")
        else:
            out.append(char)
    out.append('"')
    return "".join(out)


def render_value(key: str, value) -> str:
    if key in ("output", "mode", "position", "mirror"):
        return _lua_string(value)
    if key == "scale":
        return _fmt_number(value)
    if key == "transform":
        return str(int(value))
    if key == "disabled":
        return "true" if value else "false"
    raise ConfigError(f"cannot render field: {key!r}")


def render_rule(fields: dict) -> str:
    """Render a fully literal ``hl.monitor({...})`` call."""
    ordered = sorted(
        ((k, v) for k, v in fields.items() if k in MONITOR_KEYS),
        key=lambda item: _ORDER.get(item[0], 99),
    )
    body = ", ".join(f"{key} = {render_value(key, value)}" for key, value in ordered)
    return f"hl.monitor({{ {body} }})"


def _rewrite_call(call: str, updates: dict) -> tuple[str, list[str]]:
    """Rewrite only the literal values of the given fields in one call.

    Returns ``(source, preserved)``. Fields whose current value is not a
    literal (for example ``scale = omarchy_monitor_scale``) are never
    replaced: the file is not evaluated, so writing a number over an
    expression would silently destroy the user's rule. Their keys are returned
    as ``preserved`` so callers can surface the conflict.
    """
    entries, brace, brace_close = _table_entries(call)
    by_key = {entry["key"]: entry for entry in entries}
    edits: list[tuple[int, int, str]] = []
    preserved: list[str] = []

    for key, value in updates.items():
        rendered = render_value(key, value)
        if key in by_key:
            entry = by_key[key]
            if entry["value"] is None:
                preserved.append(key)
                continue
            edits.append((entry["start"], entry["end"], rendered))

    missing = [k for k in updates if k not in by_key]
    if missing:
        fields_text = ", ".join(
            f"{key} = {render_value(key, updates[key])}"
            for key in sorted(missing, key=lambda k: _ORDER.get(k, 99))
        )
        if not entries:
            edits.append((brace_close, brace_close, fields_text))
        else:
            # Insert before any trailing comma/comment so the comment stays at
            # the end of the line instead of splitting a field separator.
            last = entries[-1]
            insert_at = last["end"]
            comment = _first_comment(call[last["start"]:brace_close])
            if comment >= 0:
                insert_at = min(insert_at, last["start"] + comment)
            tail = call[insert_at:brace_close]
            addition = ", " + fields_text
            if not _has_trailing_comma(tail) and _first_comment(tail) >= 0:
                addition += ","
            edits.append((insert_at, insert_at, addition))

    edits.sort(key=lambda edit: (edit[0], edit[1]))
    out: list[str] = []
    cursor = 0
    for start, end, replacement in edits:
        if start < cursor:
            continue
        out.append(call[cursor:start])
        out.append(replacement)
        cursor = end
    out.append(call[cursor:])
    return "".join(out), preserved


def update_rule(text: str, selector: str, fields: dict,
                aliases: tuple[str, ...] = (),
                preserved: list | None = None) -> tuple[str, bool]:
    """Update every rule for ``selector`` or append one; return (source, changed).

    ``aliases`` lets existing rules keyed by output *name* be migrated to the
    stable ``desc:`` selector instead of appending a duplicate rule. Every
    matching rule is rewritten in one pass: a stale duplicate (a legacy name
    rule beside a migrated ``desc:`` rule) must not survive, because Hyprland
    applies the last matching rule and the stale one would silently win. When
    ``preserved`` is a list, the non-literal fields left untouched by the
    rewrite are appended to it.
    """
    rules = parse_rules(text)
    matches = {selector, *aliases}
    edits: list[tuple[int, int, str]] = []
    matched = False
    for rule in rules:
        if rule["output"] not in matches:
            continue
        matched = True
        merged = dict(fields)
        merged["output"] = selector
        call = text[rule["start"]:rule["end"]]
        rewritten, skipped = _rewrite_call(call, merged)
        if preserved is not None:
            preserved.extend(skipped)
        if rewritten == call:
            # Every requested field was an expression and stays untouched;
            # there is nothing to write for this rule.
            continue
        edits.append((rule["start"], rule["end"], rewritten))
    if matched:
        if not edits:
            return text, False
        out: list[str] = []
        cursor = 0
        for start, end, rewritten in edits:  # rules arrive in file order
            out.append(text[cursor:start])
            out.append(rewritten)
            cursor = end
        out.append(text[cursor:])
        return "".join(out), True

    # No matching rule: append a standalone, fully literal rule.
    if any("output" in rule["nonLiteral"] for rule in rules):
        # A rule whose output is an expression (``output = omarchy_output()``,
        # a comment behind the string, a long-bracket string, ...) parses with
        # an empty output: no literal selector can ever match it, so a
        # duplicate appended beside it cannot be re-matched to this selector
        # after the write. Refuse instead of guessing which monitor the
        # expression governs.
        if preserved is not None:
            preserved.append("output")
        return text, False
    merged = dict(fields)
    merged["output"] = selector
    addition = render_rule(merged)
    if text and not text.endswith("\n"):
        text += "\n"
    return text + addition + "\n", True


def selector_for_monitor(monitor: dict) -> str:
    """Stable persistence selector: ``desc:...`` when known, else the name."""
    description = str(monitor.get("description") or "").strip()
    if description:
        return _validate_output("desc:" + description)
    return _validate_output(str(monitor.get("name") or ""))


def rule_for_monitor(rules: list[dict], monitor: dict) -> dict | None:
    """Find the rule that governs a monitor (by name or stable selector)."""
    name = str(monitor.get("name") or "")
    selector = ""
    try:
        selector = selector_for_monitor(monitor)
    except ConfigError:
        selector = ""
    for rule in rules:
        if rule["output"] and rule["output"] in (name, selector):
            return rule
    return None


def live_rule_fields(monitor: dict) -> dict:
    """Effective literal fields Hyprland currently applies to a monitor.

    A failed save must not leave the live layout diverged from the config it
    reports as unchanged. When the stored rule is unreadable (or uses an old
    selector), this live snapshot is the only rollback source available (#81).
    Expression-valued fields are returned as their resolved literals: they can
    be applied at runtime even though they cannot be written back to the file.
    """
    def _int(value, default: int = 0) -> int:
        try:
            return int(value)
        except (TypeError, ValueError, OverflowError):
            return default

    fields: dict = {}
    name = str(monitor.get("name") or "")
    if name:
        fields["output"] = _validate_output(name)
    width, height = _int(monitor.get("width")), _int(monitor.get("height"))
    if width > 0 and height > 0:
        try:
            hz = float(monitor.get("refreshRate") or 0)
        except (TypeError, ValueError, OverflowError):
            hz = 0.0
        if hz > 0:
            fields["mode"] = validate_field("mode", f"{width}x{height}@{round(hz, 3)}")
    fields["position"] = f"{_int(monitor.get('x'))}x{_int(monitor.get('y'))}"
    fields["scale"] = validate_field("scale", monitor.get("scale") or 1)
    fields["transform"] = validate_field("transform", monitor.get("transform") or 0)
    fields["disabled"] = monitor.get("disabled") is True
    mirror = str(monitor.get("mirrorOf") or "")
    fields["mirror"] = "" if mirror.lower() in ("", "none") else mirror
    return fields


# ---------------------------------------------------------------------------
# Guard rails (M6): never let a layout hide every display
# ---------------------------------------------------------------------------
def load_monitors() -> list[dict] | None:
    """Return ``hyprctl monitors all -j``.

    Returns ``None`` when the current monitor list cannot be queried (hyprctl
    missing, failed, timed out, or returned unreadable data) so callers can
    distinguish an unavailable compositor from a successful but empty result.
    """
    try:
        result = subprocess.run(
            ["hyprctl", "monitors", "all", "-j"],
            capture_output=True, text=True, timeout=5,
        )
    except (FileNotFoundError, subprocess.SubprocessError, OSError):
        return None
    if result.returncode != 0:
        return None
    try:
        data = json.loads(result.stdout or "[]")
    except json.JSONDecodeError:
        return None
    if not isinstance(data, list):
        return None
    return [m for m in data if isinstance(m, dict)]


def _layout_after(monitors: list[dict], fields: dict) -> list[dict]:
    """Return the layout Hyprland would have after applying one rule.

    Unspecified fields keep their current values, exactly like ``hyprctl eval``
    does for ``hl.monitor``. Mirrored outputs are included but never counted as
    independently visible space.
    """
    target = str(fields.get("output") or "")
    layout: list[dict] = []
    for monitor in monitors:
        name = str(monitor.get("name") or "")
        mirror = str(monitor.get("mirrorOf") or "")
        if mirror.lower() == "none":
            mirror = ""
        item = {
            "name": name,
            "disabled": monitor.get("disabled") is True,
            "mirror": mirror,
        }
        if target and name == target:
            if "disabled" in fields:
                item["disabled"] = fields["disabled"] is True
            if "mirror" in fields:
                mirror_value = str(fields.get("mirror") or "")
                item["mirror"] = "" if mirror_value.lower() == "none" else mirror_value
        layout.append(item)
    return layout


def _is_mirror_enabled(value) -> bool:
    """Return True when a rule field requests mirroring onto another output."""
    if value is None:
        return False
    mirror = str(value).strip()
    return mirror != "" and mirror.lower() != "none"


def guard_visible_layout(fields: dict, monitors: list[dict] | None = None) -> None:
    """Refuse arrangements that leave no independently visible display (M6).

    Disabling the last display, or mirroring every remaining output onto a
    disabled one, would leave the user with no way back except a TTY. A rule for
    an output Hyprland does not know yet (e.g. a just-created HEADLESS output)
    cannot hide an existing display, so it is allowed through when the monitor
    list itself is known. If the current monitors cannot be queried, dangerous
    rules fail closed instead of guessing.
    """
    if monitors is None:
        known = load_monitors()
        if known is None:
            if fields.get("disabled") is True:
                raise ConfigError(
                    "cannot verify display layout: current monitors are unavailable, "
                    "refusing to disable a display"
                )
            if _is_mirror_enabled(fields.get("mirror")):
                raise ConfigError(
                    "cannot verify display layout: current monitors are unavailable, "
                    "refusing a mirror arrangement that could hide every display"
                )
            return
    else:
        known = monitors

    if not known:
        return
    name = str(fields.get("output") or "")
    if name and not any(str(m.get("name") or "") == name for m in known):
        return
    layout = _layout_after(known, fields)
    visible = [
        item for item in layout
        if not item["disabled"] and item["mirror"] == ""
    ]
    if visible:
        return
    if fields.get("disabled") is True:
        raise ConfigError(
            "refusing to disable the last display: the layout would leave no "
            "visible output (save or apply an arrangement with another active display)"
        )
    raise ConfigError(
        "refusing an arrangement with no visible output: enable a display or "
        "stop mirroring every remaining output"
    )


# ---------------------------------------------------------------------------
# File handling
# ---------------------------------------------------------------------------
def read_config(path: Path) -> str:
    return path.read_text(encoding="utf-8") if path.exists() else ""


def _write_target(path: Path) -> Path:
    """Return the real file for ``path`` so writes preserve a symlink."""
    return path.resolve()


def backup_config(path: Path) -> str:
    """Copy the current config aside with a UTC timestamp; return the backup path."""
    target = _write_target(path)
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S.%fZ")
    backup = target.with_suffix(target.suffix + f".omascreencast-{stamp}.bak")
    shutil.copy2(target, backup)
    _prune_backups(target)
    return str(backup)


def _backups(path: Path) -> list[Path]:
    target = _write_target(path)
    try:
        return sorted(target.parent.glob(target.name + ".omascreencast-*.bak"))
    except OSError:
        return []


def latest_backup(path: Path) -> Path | None:
    """Return the newest timestamped backup of ``path``."""
    backups = _backups(path)
    return backups[-1] if backups else None


def _prune_backups(path: Path, keep: int = 3) -> None:
    """Keep only the most recent backups so the config dir does not grow forever."""
    backups = _backups(path)
    for old in backups[:-keep] if keep > 0 else backups:
        try:
            old.unlink()
        except OSError:
            pass


def _atomic_write(path: Path, content: str) -> None:
    target = _write_target(path)
    target.parent.mkdir(parents=True, exist_ok=True)
    try:
        mode = target.stat().st_mode & 0o777
    except OSError:
        mode = None
    handle, tmp_name = tempfile.mkstemp(
        prefix=target.name + ".", suffix=".tmp", dir=str(target.parent)
    )
    tmp = Path(tmp_name)
    try:
        with os.fdopen(handle, "w", encoding="utf-8") as stream:
            stream.write(content)
            stream.flush()
            os.fsync(stream.fileno())
        if mode is not None:
            os.chmod(tmp, mode)
        os.replace(tmp, target)
        try:
            dir_fd = os.open(target.parent, os.O_RDONLY)
            try:
                os.fsync(dir_fd)
            finally:
                os.close(dir_fd)
        except OSError:
            pass
    finally:
        if tmp.exists():
            tmp.unlink()


def save_rule(path: Path, monitor: dict, fields: dict) -> dict:
    """Persist a validated rule for ``monitor``; backup + atomic + validated.

    Expression-valued fields (``scale = omarchy_monitor_scale`` and friends)
    are preserved and reported in ``preserved`` instead of being flattened to
    numbers.
    """
    selector = selector_for_monitor(monitor)
    merged = dict(fields)
    merged["output"] = selector
    source = read_config(path)
    name = str(monitor.get("name") or "")
    aliases = (name,) if name and name != selector else ()
    preserved: list[str] = []
    updated, changed = update_rule(
        source, selector, merged, aliases=aliases, preserved=preserved,
    )
    if not changed:
        if "output" in preserved:
            # The file drives the output for this monitor through an
            # expression: a literal rule cannot be written beside it without
            # guessing, so name the conflict instead of a silent no-op or the
            # misleading re-parse error.
            raise ConfigError(
                "output is set to a non-literal value; edit monitors.lua manually"
            )
        return {
            "ok": True, "changed": False, "selector": selector,
            "backup": "", "preserved": preserved,
        }

    # Re-parse what we are about to write; a parse failure must never replace
    # the user's file.
    try:
        written = [r for r in parse_rules(updated) if r["output"] == selector]
    except ConfigError:
        written = []
    if not written:
        raise ConfigError("generated monitor config did not re-parse; refusing to write")

    backup = backup_config(path) if path.exists() else ""
    _atomic_write(path, updated)
    return {
        "ok": True, "changed": True, "selector": selector,
        "backup": backup, "preserved": preserved,
    }


def restore_config(path: Path) -> dict:
    """Restore the newest valid backup atomically (M6 recovery).

    Candidates are tried newest-to-oldest; an unreadable or corrupt backup is
    skipped so a bad newest backup does not block an older valid one. The
    restored backup is parsed first; a corrupt backup can never replace the
    current file. The current file is backed up before restoring, so a restore
    is itself reversible.
    """
    backups = _backups(path)
    if not backups:
        raise ConfigError(f"no backup found for {path}")
    content = ""
    backup = None
    failures: list[str] = []
    for candidate in reversed(backups):
        try:
            candidate_content = candidate.read_text(encoding="utf-8")
            if not candidate_content.strip():
                raise ConfigError("backup is empty")
            parse_rules(candidate_content)
        except (OSError, ConfigError) as exc:
            failures.append(f"{candidate}: {exc}")
            continue
        content = candidate_content
        backup = candidate
        break
    if backup is None:
        raise ConfigError(
            "refusing to restore unreadable backup(s): " + "; ".join(failures)
        )
    previous = backup_config(path) if path.exists() else ""
    _atomic_write(path, content)
    return {"ok": True, "restored": str(backup), "backup": previous}


# ---------------------------------------------------------------------------
# Runtime application (hyprctl eval; Spike I)
# ---------------------------------------------------------------------------
def apply_rule(fields: dict) -> dict:
    """Apply a literal rule at runtime (ephemeral) via ``hyprctl eval``."""
    normalized = normalize_rule(fields)
    rule = render_rule(normalized)
    try:
        result = subprocess.run(
            ["hyprctl", "eval", rule], capture_output=True, text=True, timeout=5,
        )
    except FileNotFoundError as exc:
        raise ConfigError("`hyprctl` not found — is this a Hyprland session?") from exc
    except subprocess.SubprocessError as exc:
        raise ConfigError(f"hyprctl eval failed: {exc}") from exc

    message = (result.stdout or result.stderr or "").strip()
    lowered = message.lower()
    if result.returncode != 0 or "error" in lowered or "invalid" in lowered:
        raise ConfigError(f"could not apply monitor rule: {message or 'unknown error'}")
    return {"ok": True, "rule": rule, "result": message}


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------
def _emit(payload: dict) -> None:
    print(json.dumps(payload, separators=(",", ":"), allow_nan=False))


def _load_rule(raw: str) -> dict:
    try:
        data = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise ConfigError(f"--rule is not valid JSON: {exc}") from exc
    if not isinstance(data, dict):
        raise ConfigError("--rule must be a JSON object")
    return data


def _rule_name(rule: dict) -> str:
    name = rule.get("name") or rule.get("output") or ""
    return validate_field("output", name) if name else ""


def cmd_show(args: argparse.Namespace) -> int:
    print(read_config(Path(args.config)), end="")
    return 0


def cmd_rules(args: argparse.Namespace) -> int:
    path = Path(args.config)
    try:
        source = read_config(path)
        rules = parse_rules(source)
    except (OSError, ConfigError) as exc:
        _emit({"ok": False, "error": str(exc), "rules": []})
        return 1
    _emit({
        "ok": True,
        "config": str(path),
        "rules": [
            {
                "output": rule["output"],
                "fields": rule["fields"],
                "nonLiteral": rule["nonLiteral"],
            }
            for rule in rules
        ],
    })
    return 0


def cmd_backup(args: argparse.Namespace) -> int:
    path = Path(args.config)
    if not path.exists():
        _emit({"ok": False, "error": f"not found: {path}"})
        return 1
    _emit({"ok": True, "backup": backup_config(path)})
    return 0


def cmd_restore(args: argparse.Namespace) -> int:
    path = Path(args.config)
    try:
        _emit(restore_config(path))
        return 0
    except (ConfigError, OSError) as exc:
        _emit({"ok": False, "error": str(exc)})
        return 1


def cmd_apply(args: argparse.Namespace) -> int:
    try:
        rule = _load_rule(args.rule)
        name = _rule_name(rule)
        fields = normalize_rule(rule)
        if not fields.get("output") and name:
            fields["output"] = name
        # Runtime application always uses the output *name* (persistence uses
        # the stable desc: selector). A rule carrying a desc: selector alone
        # cannot be applied at runtime.
        if str(fields.get("output", "")).startswith("desc:"):
            raise ConfigError("apply needs the output name, not a desc: selector")
        guard_visible_layout(fields)
        result = apply_rule(fields)
        result["output"] = fields["output"]
        _emit(result)
        return 0
    except (ConfigError, OSError) as exc:
        _emit({"ok": False, "error": str(exc)})
        return 1


def cmd_save(args: argparse.Namespace) -> int:
    path = Path(args.config)
    try:
        rule = _load_rule(args.rule)
        name = _rule_name(rule)
        fields = normalize_rule(rule)
        if not fields.get("output") and name:
            fields["output"] = name
        if not name:
            raise ConfigError("save requires a 'name' (or 'output')")

        # Apply at runtime first (by name), then persist under the stable
        # selector (desc:... when a description is supplied).
        runtime = dict(fields)
        runtime["output"] = name
        monitor = {"name": name, "description": str(rule.get("description") or "")}
        known = load_monitors()
        guard_visible_layout(runtime, known)
        # Snapshot both the on-disk rule and the live arrangement before
        # applying: a persistence failure below must be able to restore what
        # the user saw, even when the config is unreadable or uses a stale
        # selector (#81).
        try:
            previous = rule_for_monitor(parse_rules(read_config(path)), monitor)
        except (ConfigError, OSError):
            previous = None
        live = None
        if known:
            for candidate in known:
                if str(candidate.get("name") or "") == name:
                    try:
                        live = live_rule_fields(candidate)
                    except ConfigError:
                        live = None
                    break
        applied = apply_rule(runtime)
        try:
            persisted = save_rule(path, monitor, fields)
        except (ConfigError, OSError) as exc:
            if applied.get("ok"):
                # The runtime arrangement is already live, but persistence
                # failed: re-apply the prior arrangement so the display never
                # diverges from the config the command reports as unchanged.
                # Stored literals win over the live snapshot; non-literal
                # fields (expressions the file editor preserves) keep their
                # currently resolved values.
                rollback = dict(live or {})
                if previous is not None:
                    rollback.update(previous.get("fields") or {})
                rollback["output"] = name
                if not rollback or set(rollback) == {"output"}:
                    raise ConfigError(
                        f"{exc} (rollback of the applied arrangement failed:"
                        " no prior layout could be read)"
                    ) from exc
                try:
                    # The rollback obeys the same layout guard as the forward
                    # path: a stale stored rule (disabled = true, a mirror of
                    # the last display) must never blank the screen exactly
                    # while the command is already failing (#81).
                    guard_visible_layout(rollback, known)
                    apply_rule(rollback)
                except (ConfigError, OSError) as rollback_exc:
                    # The stored literals can be stale; retry with the live
                    # snapshot values only. The forward apply already left the
                    # output enabled, so geometry-only literals restore the
                    # prior arrangement and the user is never left without a
                    # visible display.
                    fallback = dict(live or {})
                    fallback["output"] = name
                    if not fallback or set(fallback) == {"output"}:
                        raise ConfigError(
                            f"{exc} (rollback of the applied arrangement"
                            f" failed: {rollback_exc})"
                        ) from exc
                    try:
                        guard_visible_layout(fallback, known)
                        apply_rule(fallback)
                    except (ConfigError, OSError) as fallback_exc:
                        raise ConfigError(
                            f"{exc} (rollback of the applied arrangement"
                            f" failed: {rollback_exc}; the live-snapshot"
                            f" fallback failed too: {fallback_exc})"
                        ) from exc
                    # The live arrangement is back on screen, but the save
                    # still failed and the stored literals were skipped: the
                    # command must not pretend the config is unchanged.
                    raise ConfigError(
                        f"{exc} (the applied arrangement was rolled back to"
                        " the live snapshot; stored literals were skipped)"
                    ) from exc
            raise
        _emit({
            "ok": True,
            "output": name,
            "rule": applied["rule"],
            **persisted,
        })
        return 0
    except (ConfigError, OSError) as exc:
        _emit({"ok": False, "error": str(exc)})
        return 1


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", default=str(DEFAULT_CONFIG), help="path to monitors.lua")
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("show", help="print the current monitor config")
    sub.add_parser("rules", help="print parsed hl.monitor rules as JSON")
    sub.add_parser("backup", help="back up the monitor config")
    sub.add_parser("restore", help="restore the newest timestamped backup")
    apply = sub.add_parser("apply", help="apply an ephemeral arrangement rule")
    apply.add_argument("--rule", required=True,
                       help='JSON rule, e.g. {"name":"HEADLESS-1","position":"1920x0"}')
    save = sub.add_parser("save", help="apply and persist an arrangement rule")
    save.add_argument("--rule", required=True, help="JSON rule with name/description/fields")
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    handlers = {
        "show": cmd_show,
        "rules": cmd_rules,
        "backup": cmd_backup,
        "restore": cmd_restore,
        "apply": cmd_apply,
        "save": cmd_save,
    }
    return handlers[args.command](args)


if __name__ == "__main__":
    raise SystemExit(main())
