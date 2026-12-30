"""Unit tests for the M4 literal-only monitor-config editor.

No Hyprland or real monitors.lua is touched: every test uses a temporary file.

Run with:  python3 -m unittest discover -s tests -v
"""

from __future__ import annotations

import importlib.util
import argparse
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
SCRIPTS = ROOT / "scripts"

SOURCE = '''\
-- See https://hypr.land
local omarchy_monitor_scale = 1

hl.env("GDK_SCALE", tostring(1))

-- primary
hl.monitor({ output = "HDMI-A-1", mode = "preferred", position = "0x0",
             scale = omarchy_monitor_scale })

-- internal
hl.monitor({ output = "desc:Lenovo Group Limited 0x4169",
             mode = "1920x1080@60.00000", position = "13x1080", scale = 1,
             transform = 0, disabled = false, mirror = "" })
'''


def _load():
    spec = importlib.util.spec_from_file_location("display_config", SCRIPTS / "display_config.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules["display_config"] = module
    spec.loader.exec_module(module)
    return module


class ParseRulesTest(unittest.TestCase):
    def setUp(self):
        self.dc = _load()

    def test_parses_multiline_rules(self):
        rules = self.dc.parse_rules(SOURCE)
        self.assertEqual(len(rules), 2)
        self.assertEqual(rules[0]["output"], "HDMI-A-1")
        self.assertEqual(rules[0]["fields"]["mode"], "preferred")
        self.assertIn("scale", rules[0]["nonLiteral"])
        self.assertEqual(rules[1]["output"], "desc:Lenovo Group Limited 0x4169")
        self.assertEqual(rules[1]["fields"]["position"], "13x1080")
        self.assertFalse(rules[1]["fields"]["disabled"])

    def test_comments_and_strings_do_not_confuse_the_scanner(self):
        source = '''
-- hl.monitor({ output = "FAKE", mode = "preferred" })
local note = "hl.monitor({ output = 'NOPE' })"
hl.monitor({ output = "eDP-1", mode = "1920x1080@60", position = "-100x0" })
'''
        rules = self.dc.parse_rules(source)
        self.assertEqual([r["output"] for r in rules], ["eDP-1"])

    def test_unbalanced_source_is_rejected(self):
        with self.assertRaises(self.dc.ConfigError):
            self.dc.parse_rules('hl.monitor({ output = "eDP-1"')

    def test_long_bracket_strings_and_comments_are_not_rules(self):
        source = '''\
local doc = [[
hl.monitor({ output = "DOC-1", mode = "preferred" })
]]
--[==[ hl.monitor({ output = "DOC-2" }) ]==]
hl.monitor({ output = "eDP-1", position = "0x0" })
'''
        self.assertEqual([r["output"] for r in self.dc.parse_rules(source)], ["eDP-1"])

    def test_non_table_call_is_skipped_without_hiding_other_rules(self):
        source = '''\
hl.monitor("eDP-1,preferred,0x0,1")
hl.monitor({ output = "DP-1", position = "1920x0" })
'''
        self.assertEqual([r["output"] for r in self.dc.parse_rules(source)], ["DP-1"])

    def test_huge_numeric_literal_is_non_literal_without_crashing(self):
        digits = "9" * 4301
        source = f'hl.monitor({{ output = "eDP-1", scale = {digits} }})\n'
        rules = self.dc.parse_rules(source)
        self.assertEqual(len(rules), 1)
        self.assertIn("scale", rules[0]["nonLiteral"])
        self.assertNotIn("scale", rules[0]["fields"])
        updated, changed = self.dc.update_rule(source, "eDP-1", {
            "output": "eDP-1", "scale": 1.5,
        })
        self.assertFalse(changed)
        self.assertEqual(updated, source)
        self.assertIn(f"scale = {digits}", updated)

    def test_decimal_literal_overflowing_float_is_non_literal(self):
        literal = "9" * 400 + ".0"
        source = f'hl.monitor({{ output = "eDP-1", scale = {literal} }})\n'
        rules = self.dc.parse_rules(source)
        self.assertEqual(len(rules), 1)
        self.assertIn("scale", rules[0]["nonLiteral"])
        self.assertNotIn("scale", rules[0]["fields"])
        # `rules` is serialized for Model.js, whose JSON.parse rejects
        # non-standard `Infinity` tokens.
        self.assertNotIn("Infinity", json.dumps(rules))


class RewriteTest(unittest.TestCase):
    def setUp(self):
        self.dc = _load()

    def test_existing_rule_values_are_updated_in_place(self):
        selector = "desc:Lenovo Group Limited 0x4169"
        updated, changed = self.dc.update_rule(SOURCE, selector, {
            "output": selector,
            "mode": "1920x1080@60",
            "position": "1920x0",
            "scale": 1.25,
            "transform": 1,
            "disabled": True,
            "mirror": "",
        })
        self.assertTrue(changed)
        self.assertIn('position = "1920x0"', updated)
        self.assertIn("scale = 1.25", updated)
        self.assertIn("transform = 1", updated)
        self.assertIn("disabled = true", updated)
        # The unrelated HDMI rule (including its variable-valued scale) and the
        # comments must survive untouched.
        self.assertIn('hl.env("GDK_SCALE", tostring(1))', updated)
        self.assertIn("scale = omarchy_monitor_scale", updated)
        self.assertIn("-- internal", updated)

    def test_missing_field_is_appended(self):
        selector = "HDMI-A-1"
        updated, _ = self.dc.update_rule(SOURCE, selector, {
            "output": selector, "transform": 2, "mirror": "eDP-1",
        })
        self.assertIn("transform = 2", updated)
        self.assertIn('mirror = "eDP-1"', updated)
        # Still a single rule for that output.
        rules = [r for r in self.dc.parse_rules(updated) if r["output"] == selector]
        self.assertEqual(len(rules), 1)

    def test_missing_fields_after_trailing_comma_comment(self):
        source = '''\
hl.monitor({
  output = "eDP-1",
  mode = "1920x1080@60",
  position = "0x0",  -- laptop panel
})
'''
        updated, _ = self.dc.update_rule(source, "eDP-1", {
            "output": "eDP-1", "mode": "1920x1080@60", "position": "1920x0",
            "scale": 1, "transform": 0, "disabled": False, "mirror": "",
        })
        self.assertIn('position = "1920x0", scale = 1', updated)
        self.assertIn('mirror = "",  -- laptop panel', updated)
        self.assertNotIn(", ,", updated)
        self.assertNotIn(",\n,", updated)
        rules = self.dc.parse_rules(updated)
        self.assertEqual(len(rules), 1)
        self.assertEqual(rules[0]["fields"]["scale"], 1)
        self.assertEqual(rules[0]["fields"]["transform"], 0)
        self.assertFalse(rules[0]["fields"]["disabled"])
        self.assertEqual(rules[0]["fields"]["mirror"], "")

    def test_non_literal_field_is_preserved_on_unrelated_edit(self):
        # Editing another field of a rule with an expression-valued scale must
        # not flatten the expression to a number.
        updated, changed = self.dc.update_rule(SOURCE, "HDMI-A-1", {
            "output": "HDMI-A-1", "mode": "1920x1080@60", "position": "0x0",
            "scale": 1.25, "transform": 0, "disabled": False, "mirror": "",
        })
        self.assertTrue(changed)
        self.assertIn("scale = omarchy_monitor_scale", updated)
        self.assertNotIn("scale = 1.25", updated)
        self.assertIn('mode = "1920x1080@60"', updated)
        rules = [r for r in self.dc.parse_rules(updated) if r["output"] == "HDMI-A-1"]
        self.assertEqual(len(rules), 1)
        self.assertIn("scale", rules[0]["nonLiteral"])

    def test_non_literal_field_is_reported_as_preserved(self):
        preserved: list[str] = []
        self.dc.update_rule(
            SOURCE, "HDMI-A-1", {"output": "HDMI-A-1", "scale": 2},
            preserved=preserved,
        )
        self.assertEqual(preserved, ["scale"])

    def test_rewrite_of_only_non_literal_field_is_a_no_op(self):
        updated, changed = self.dc.update_rule(SOURCE, "HDMI-A-1", {
            "output": "HDMI-A-1", "scale": 2,
        })
        self.assertFalse(changed)
        self.assertEqual(updated, SOURCE)

    def test_comment_before_field_is_skipped_when_parsing(self):
        source = '''\
hl.monitor({
  output = "eDP-1",
  mode = "1920x1080@60",
  -- laptop panel
  scale = 1
})
'''
        fields = self.dc.parse_rules(source)[0]["fields"]
        self.assertEqual(fields["output"], "eDP-1")
        self.assertEqual(fields["mode"], "1920x1080@60")
        self.assertEqual(fields["scale"], 1)

    def test_comment_before_non_final_field_does_not_duplicate_it(self):
        source = '''\
hl.monitor({
  output = "eDP-1",
  -- laptop panel
  scale = 1,
  mode = "1920x1080@60"
})
'''
        updated, _ = self.dc.update_rule(source, "eDP-1", {"scale": 1.5})
        self.assertNotIn(",,", updated)
        rules = [r for r in self.dc.parse_rules(updated) if r["output"] == "eDP-1"]
        self.assertEqual(len(rules), 1)
        self.assertEqual(rules[0]["fields"]["scale"], 1.5)

    def test_unknown_output_appends_a_new_rule(self):
        selector = "HEADLESS-1"
        updated, changed = self.dc.update_rule(SOURCE, selector, {
            "output": selector, "mode": "1920x1080@60", "position": "1920x0", "scale": 1,
        })
        self.assertTrue(changed)
        rules = self.dc.parse_rules(updated)
        self.assertEqual(len(rules), 3)
        self.assertEqual(rules[-1]["output"], "HEADLESS-1")

    def test_every_matching_rule_is_rewritten(self):
        # A stale duplicate (legacy name rule + migrated desc rule) must not
        # survive: Hyprland applies the last matching rule, so the stale one
        # would silently win after the first is rewritten.
        source = (
            'hl.monitor({ output = "HEADLESS-1", mode = "preferred",'
            ' position = "0x0" })\n'
            'hl.monitor({ output = "desc:TV", mode = "highres",'
            ' position = "0x0" })\n'
        )
        updated, changed = self.dc.update_rule(
            source, "desc:TV", {"mode": "1920x1080@60"},
            aliases=("HEADLESS-1",),
        )
        self.assertTrue(changed)
        self.assertNotIn('output = "HEADLESS-1"', updated)
        rules = [
            r for r in self.dc.parse_rules(updated) if r["output"] == "desc:TV"
        ]
        self.assertEqual(len(rules), 2)
        for rule in rules:
            self.assertEqual(rule["fields"]["mode"], "1920x1080@60")

    def test_render_rule_is_literal(self):
        rule = self.dc.render_rule({
            "output": "HEADLESS-1", "mode": "1920x1080@60",
            "position": "1920x0", "scale": 1, "disabled": False,
        })
        self.assertEqual(
            rule,
            'hl.monitor({ output = "HEADLESS-1", mode = "1920x1080@60", '
            'position = "1920x0", scale = 1, disabled = false })',
        )

    def test_string_values_round_trip_every_emitted_escape(self):
        # Every escape form the renderer can emit must read back to the
        # original string: json-style \uXXXX is not valid Lua 5.3, so control
        # bytes are rendered as three-digit decimal escapes instead.
        samples = [
            "plain", "desc:Lenovo Group Limited 0x4169", "ä-ö",
            'has "quote"', "has \\backslash", "line\nbreak", "cr\rhere",
            "tab\there", "\x01 control", "\x7f delete", "\x1b[31m",
        ]
        for value in samples:
            for key in ("output", "mode", "position", "mirror"):
                rendered = self.dc.render_value(key, value)
                self.assertEqual(
                    self.dc._parse_lua_string(rendered), (value, len(rendered)),
                    (key, value),
                )

    def test_rendered_rule_reparses_with_the_same_fields(self):
        fields = {
            "output": "eDP-1", "mode": "1920x1080@60", "position": "13x1080",
            "scale": 1, "transform": 0, "disabled": False, "mirror": "",
        }
        source = self.dc.render_rule(fields)
        parsed = self.dc.parse_rules(source)
        self.assertEqual(len(parsed), 1)
        self.assertEqual(parsed[0]["fields"], fields)
        self.assertEqual(parsed[0]["nonLiteral"], [])

    def test_control_characters_reach_the_parser_as_decimal_escapes(self):
        # A control byte must not corrupt monitors.lua: it is emitted as an
        # escape (never raw), and the escape is never absorbed into a
        # following digit.
        for value in ("\x01", "\x01x", "\x0b", "\x7f"):
            rendered = self.dc.render_value("mirror", value)
            self.assertNotIn(value, rendered)
            self.assertEqual(self.dc._parse_lua_string(rendered)[0], value)


class ValidationTest(unittest.TestCase):
    def setUp(self):
        self.dc = _load()

    def test_rejects_injection(self):
        for rule in (
            {"output": 'X", scale=1 }); os.exit()', "parameter": "oops"},
            {"output": "eDP-1", "mode": "not-a-mode"},
            {"output": "eDP-1", "position": "0,0"},
            {"output": "eDP-1", "scale": 0},
            {"output": "eDP-1", "scale": int("9" * 400)},
            {"output": "eDP-1", "transform": 9},
            {"output": "eDP-1", "transform": 1e400},
            {"output": "eDP-1", "disabled": "yes"},
            {"output": "eDP-1", "bogus": 1},
        ):
            with self.assertRaises(self.dc.ConfigError):
                self.dc.normalize_rule(rule)

    def test_control_characters_are_rejected_in_string_fields(self):
        # Beyond quote/backslash/newline/CR/tab, every other C0 control byte
        # (and DEL) must also fail validation: they would corrupt the rendered
        # Lua file even through the decimal escape the renderer emits.
        for value in ("\x00", "\x01x", "\x0b", "\x1f", "\x7f", "\n", "\r", "\t"):
            with self.assertRaises(self.dc.ConfigError):
                self.dc.validate_field("mirror", f"eDP-1{value}")
            with self.assertRaises(self.dc.ConfigError):
                self.dc._validate_output(f"desc:bad{value}")
            with self.assertRaises(self.dc.ConfigError):
                self.dc.validate_field("output", f"HEADLESS{value}")

    def test_desc_selector_is_allowed(self):
        self.assertEqual(
            self.dc.selector_for_monitor({
                "name": "eDP-1", "description": "Lenovo Group Limited 0x4169",
            }),
            "desc:Lenovo Group Limited 0x4169",
        )

    def test_name_selector_when_no_description(self):
        self.assertEqual(self.dc.selector_for_monitor({"name": "HEADLESS-1"}), "HEADLESS-1")

    def test_mode_without_refresh_is_valid(self):
        self.assertEqual(self.dc.validate_field("mode", "1920x1080"), "1920x1080")

    def test_single_digit_refresh_is_valid(self):
        self.assertEqual(self.dc.validate_field("mode", "1024x768@5"), "1024x768@5")

    def test_garbage_mode_is_still_invalid(self):
        for mode in ("", "1920", "1920x1080@", "1920x1080@Hz",
                     "1920x1080@12345", "prefered"):
            with self.subTest(mode=mode):
                with self.assertRaises(self.dc.ConfigError):
                    self.dc.validate_field("mode", mode)


class GuardVisibleLayoutTest(unittest.TestCase):
    def setUp(self):
        self.dc = _load()
        self.monitors = [
            {"name": "eDP-1", "disabled": False, "mirrorOf": "none"},
        ]

    def test_refuses_to_disable_the_last_display(self):
        with self.assertRaises(self.dc.ConfigError):
            self.dc.guard_visible_layout(
                {"output": "eDP-1", "disabled": True}, self.monitors)

    def test_allows_disabling_when_another_display_remains(self):
        monitors = self.monitors + [
            {"name": "HDMI-A-1", "disabled": False, "mirrorOf": "none"},
        ]
        self.dc.guard_visible_layout(
            {"output": "eDP-1", "disabled": True}, monitors)

    def test_refuses_mirroring_every_remaining_output(self):
        monitors = [
            {"name": "eDP-1", "disabled": True, "mirrorOf": "none"},
            {"name": "HDMI-A-1", "disabled": False, "mirrorOf": "none"},
        ]
        with self.assertRaises(self.dc.ConfigError):
            self.dc.guard_visible_layout(
                {"output": "HDMI-A-1", "mirror": "eDP-1"}, monitors)

    def test_unknown_output_is_allowed(self):
        # A just-created HEADLESS output may not be in the monitor list yet.
        self.dc.guard_visible_layout(
            {"output": "HEADLESS-1", "disabled": False}, self.monitors)


class SaveRuleTest(unittest.TestCase):
    def setUp(self):
        self.dc = _load()
        self._tmp = tempfile.TemporaryDirectory()
        self.path = Path(self._tmp.name) / "monitors.lua"
        self.addCleanup(self._tmp.cleanup)

    def test_new_file_is_created_with_a_rule(self):
        result = self.dc.save_rule(
            self.path, {"name": "HEADLESS-1"},
            {"output": "HEADLESS-1", "mode": "1920x1080@60", "position": "1920x0"},
        )
        self.assertTrue(result["ok"])
        self.assertEqual(result["backup"], "")
        self.assertIn('output = "HEADLESS-1"', self.path.read_text())

    def test_existing_file_is_backed_up_before_write(self):
        self.path.write_text(SOURCE, encoding="utf-8")
        result = self.dc.save_rule(
            self.path, {"name": "HEADLESS-1"},
            {"output": "HEADLESS-1", "mode": "1920x1080@60", "position": "1920x0"},
        )
        self.assertTrue(Path(result["backup"]).exists())
        self.assertIn(SOURCE, Path(result["backup"]).read_text())
        self.assertIn('output = "HEADLESS-1"', self.path.read_text())

    def test_save_preserves_expression_scale_and_reports_it(self):
        self.path.write_text(SOURCE, encoding="utf-8")
        result = self.dc.save_rule(
            self.path,
            {"name": "HDMI-A-1"},
            {"output": "HDMI-A-1", "mode": "2560x1440@60", "scale": 1.25},
        )
        self.assertTrue(result["changed"])
        self.assertEqual(result["preserved"], ["scale"])
        text = self.path.read_text()
        self.assertIn("scale = omarchy_monitor_scale", text)
        self.assertIn('mode = "2560x1440@60"', text)
        self.assertNotIn("scale = 1.25", text)

    def test_save_rewrites_every_matching_rule(self):
        self.path.write_text(
            'hl.monitor({ output = "HEADLESS-1", mode = "preferred",'
            ' position = "0x0" })\n'
            'hl.monitor({ output = "desc:TV", mode = "highres",'
            ' position = "0x0" })\n',
            encoding="utf-8",
        )
        result = self.dc.save_rule(
            self.path,
            {"name": "HEADLESS-1", "description": "TV"},
            {"output": "desc:TV", "mode": "1920x1080@60", "position": "0x0"},
        )
        self.assertTrue(result["ok"])
        text = self.path.read_text()
        # No stale legacy rule may survive the save.
        self.assertNotIn('output = "HEADLESS-1"', text)
        for rule in self.dc.parse_rules(text):
            self.assertEqual(rule["fields"]["mode"], "1920x1080@60")

    def test_expression_output_raises_the_conflict(self):
        self.path.write_text(
            'hl.monitor({ output = omarchy_monitor_output(),'
            ' mode = "preferred", position = "0x0" })\n',
            encoding="utf-8",
        )
        with self.assertRaises(self.dc.ConfigError) as ctx:
            self.dc.save_rule(
                self.path,
                {"name": "HEADLESS-1"},
                {"output": "HEADLESS-1", "mode": "1920x1080@60"},
            )
        self.assertIn("non-literal", str(ctx.exception))
        # Nothing was written.
        self.assertEqual(
            self.path.read_text(encoding="utf-8").count("hl.monitor("), 1)

    def test_save_uses_desc_selector(self):
        self.path.write_text(SOURCE, encoding="utf-8")
        result = self.dc.save_rule(
            self.path,
            {"name": "eDP-1", "description": "Lenovo Group Limited 0x4169"},
            {"output": "eDP-1", "mode": "1920x1080@60", "position": "13x1080"},
        )
        self.assertEqual(result["selector"], "desc:Lenovo Group Limited 0x4169")
        self.assertEqual(
            len([r for r in self.dc.parse_rules(self.path.read_text())
                 if r["output"] == result["selector"]]),
            1,
        )

    def test_name_rule_is_migrated_to_desc_selector(self):
        self.path.write_text(
            'hl.monitor({ output = "eDP-1", mode = "preferred", position = "0x0" })\n',
            encoding="utf-8",
        )
        result = self.dc.save_rule(
            self.path,
            {"name": "eDP-1", "description": "BOE 0x0A1F"},
            {"output": "eDP-1", "mode": "1920x1080@60", "position": "0x0"},
        )
        self.assertEqual(result["selector"], "desc:BOE 0x0A1F")
        rules = self.dc.parse_rules(self.path.read_text())
        self.assertEqual(len(rules), 1)
        self.assertEqual(rules[0]["output"], "desc:BOE 0x0A1F")
        self.assertNotIn('output = "eDP-1"', self.path.read_text())

    def test_long_bracket_documentation_survives_save(self):
        source = (
            'local doc = [[\nhl.monitor({ output = "DOC-1" })\n]]\n'
            'hl.monitor({ output = "HEADLESS-1", position = "0x0" })\n'
        )
        self.path.write_text(source, encoding="utf-8")
        self.dc.save_rule(
            self.path, {"name": "HEADLESS-1"},
            {"output": "HEADLESS-1", "position": "1920x0"},
        )
        text = self.path.read_text()
        self.assertIn('hl.monitor({ output = "DOC-1" })', text)
        self.assertIn('position = "1920x0"', text)

    def test_atomic_write_preserves_mode(self):
        self.path.write_text("-- empty\n", encoding="utf-8")
        self.path.chmod(0o640)
        self.dc._atomic_write(self.path, "-- updated\n")
        self.assertEqual(self.path.stat().st_mode & 0o777, 0o640)

    def test_save_preserves_symlink_and_updates_target(self):
        target = Path(self._tmp.name) / "real-monitors.lua"
        target.write_text(
            'hl.monitor({ output = "eDP-1", mode = "1920x1080@60" })\n',
            encoding="utf-8",
        )
        self.path.symlink_to(target)
        result = self.dc.save_rule(
            self.path, {"name": "eDP-1"}, {"position": "0x0"},
        )
        self.assertTrue(result["ok"])
        self.assertTrue(self.path.is_symlink())
        self.assertIn('position = "0x0"', target.read_text())
        self.assertIn('position = "0x0"', self.path.read_text())
        self.assertEqual(Path(result["backup"]).parent, target.parent)

    def test_backups_are_pruned(self):
        self.path.write_text(SOURCE, encoding="utf-8")
        for index in range(5):
            stale = self.path.with_suffix(f".lua.omascreencast-stale{index}.bak")
            stale.write_text("old", encoding="utf-8")
        self.dc.backup_config(self.path)
        backups = list(self.path.parent.glob(self.path.name + ".omascreencast-*.bak"))
        self.assertLessEqual(len(backups), 3)

    def test_invalid_generated_source_never_replaces_the_file(self):
        # A rule whose selector collides with an existing broken call would
        # fail re-parsing; save_rule must leave the file untouched.
        broken = 'hl.monitor({ output = "HEADLESS-1"'
        self.path.write_text(broken, encoding="utf-8")
        with self.assertRaises(self.dc.ConfigError):
            self.dc.save_rule(
                self.path, {"name": "HEADLESS-1"},
                {"output": "HEADLESS-1", "mode": "1920x1080@60", "position": "1920x0"},
            )
        self.assertEqual(self.path.read_text(), broken)

    def test_restore_uses_the_newest_valid_backup(self):
        self.path.write_text(SOURCE, encoding="utf-8")
        self.dc.backup_config(self.path)
        self.path.write_text("-- changed\n", encoding="utf-8")
        result = self.dc.restore_config(self.path)
        self.assertTrue(result["ok"])
        self.assertEqual(self.path.read_text(), SOURCE)

    def test_restore_skips_a_corrupt_newest_backup(self):
        self.path.write_text("-- current\n", encoding="utf-8")
        older = self.path.with_suffix(
            self.path.suffix + ".omascreencast-20200101T000000Z.bak"
        )
        newer = self.path.with_suffix(
            self.path.suffix + ".omascreencast-20250101T000000Z.bak"
        )
        older.write_text(SOURCE, encoding="utf-8")
        newer.write_text('hl.monitor({ output = "broken"', encoding="utf-8")
        result = self.dc.restore_config(self.path)
        self.assertTrue(result["ok"])
        self.assertEqual(result["restored"], str(older))
        self.assertEqual(self.path.read_text(), SOURCE)

    def test_restore_refuses_a_corrupt_backup(self):
        self.path.write_text(SOURCE, encoding="utf-8")
        backup = Path(self.dc.backup_config(self.path))
        backup.write_text('hl.monitor({ output = "broken"', encoding="utf-8")
        self.path.write_text("-- current\n", encoding="utf-8")
        with self.assertRaises(self.dc.ConfigError):
            self.dc.restore_config(self.path)
        self.assertEqual(self.path.read_text(), "-- current\n")


class CmdSaveRollbackTest(unittest.TestCase):
    """Persistence failure must roll back the already-applied runtime (#81)."""

    def setUp(self):
        self.dc = _load()
        self._tmp = tempfile.TemporaryDirectory()
        self.path = Path(self._tmp.name) / "monitors.lua"
        self.addCleanup(self._tmp.cleanup)
        self.path.write_text(SOURCE, encoding="utf-8")
        self.applies = []

        def fake_apply(fields):
            self.applies.append(dict(fields))
            return {"ok": True, "rule": "hl.monitor({...})", "result": "ok"}

        self.dc.apply_rule = fake_apply

    def _save_with_failing_persistence(self):
        args = argparse.Namespace(
            config=str(self.path),
            rule='{"name": "HDMI-A-1", "mode": "2560x1440@60"}',
        )
        with mock.patch.object(self.dc, "save_rule",
                               side_effect=self.dc.ConfigError("atomic write failed")):
            code = self.dc.cmd_save(args)
        self.assertEqual(code, 1)
        return self.applies

    def test_persistence_failure_reapplies_previous_rule(self):
        applies = self._save_with_failing_persistence()
        self.assertEqual(len(applies), 2, applies)
        self.assertEqual(applies[0]["output"], "HDMI-A-1")
        self.assertEqual(applies[0]["mode"], "2560x1440@60")
        # The rollback re-applies the rule still on disk.
        self.assertEqual(applies[1]["output"], "HDMI-A-1")
        self.assertEqual(applies[1]["mode"], "preferred")
        self.assertEqual(applies[1]["position"], "0x0")
        self.assertEqual(self.path.read_text(), SOURCE)

    def test_persistence_failure_without_previous_rule_skips_rollback(self):
        args = argparse.Namespace(
            config=str(self.path),
            rule='{"name": "HEADLESS-9", "position": "3840x0"}',
        )
        with mock.patch.object(self.dc, "load_monitors", return_value=[]), \
                mock.patch.object(self.dc, "save_rule",
                                  side_effect=self.dc.ConfigError("disk full")):
            code = self.dc.cmd_save(args)
        self.assertEqual(code, 1)
        self.assertEqual(len(self.applies), 1)

    def test_unreadable_config_rolls_back_to_live_layout(self):
        live = [
            {"name": "HDMI-A-1", "width": 2560, "height": 1440,
             "refreshRate": 59.95, "x": 0, "y": 0, "scale": 1.5,
             "transform": 0, "disabled": False, "mirrorOf": "none"},
            {"name": "eDP-1", "width": 1920, "height": 1080,
             "refreshRate": 60, "x": 0, "y": 1440, "scale": 1,
             "transform": 0, "disabled": False, "mirrorOf": "none"},
        ]
        args = argparse.Namespace(
            config=str(self.path),
            rule='{"name": "HDMI-A-1", "mode": "1920x1080@60"}',
        )
        with mock.patch.object(self.dc, "load_monitors", return_value=live), \
                mock.patch.object(self.dc, "read_config",
                                  side_effect=self.dc.ConfigError("corrupt config")), \
                mock.patch.object(self.dc, "save_rule",
                                  side_effect=self.dc.ConfigError("atomic write failed")):
            code = self.dc.cmd_save(args)
        self.assertEqual(code, 1)
        self.assertEqual(len(self.applies), 2, self.applies)
        rolled_back = self.applies[1]
        self.assertEqual(rolled_back["output"], "HDMI-A-1")
        self.assertEqual(rolled_back["mode"], "2560x1440@59.95")
        self.assertEqual(rolled_back["position"], "0x0")
        self.assertEqual(rolled_back["scale"], 1.5)

    def test_stale_stored_disabled_rule_cannot_blank_the_display(self):
        # A stored disabled = true is stale: the display is visible right
        # now, so the rollback that runs during a persistence failure obeys
        # the same layout guard as the forward path and falls back to the
        # live snapshot instead of disabling the last display mid-error.
        self.path.write_text(
            'hl.monitor({ output = "eDP-1", disabled = true })\n',
            encoding="utf-8")
        live = [
            {"name": "eDP-1", "width": 1920, "height": 1080,
             "refreshRate": 60, "x": 0, "y": 0, "scale": 1,
             "transform": 0, "disabled": False, "mirrorOf": "none"},
        ]
        args = argparse.Namespace(
            config=str(self.path),
            rule='{"name": "eDP-1", "mode": "1280x720@60"}',
        )
        with mock.patch.object(self.dc, "load_monitors", return_value=live), \
                mock.patch.object(self.dc, "save_rule",
                                  side_effect=self.dc.ConfigError("disk full")):
            code = self.dc.cmd_save(args)
        self.assertEqual(code, 1)
        self.assertEqual(len(self.applies), 2, self.applies)
        rolled_back = self.applies[1]
        self.assertEqual(rolled_back["output"], "eDP-1")
        # The display stays visible: the stale stored literals were dropped.
        self.assertFalse(rolled_back.get("disabled"))
        self.assertFalse(rolled_back.get("mirror"))

    def test_failure_before_apply_does_not_rollback(self):
        args = argparse.Namespace(
            config=str(self.path),
            rule='{"name": "eDP-1", "disabled": true}',
        )
        with mock.patch.object(self.dc, "load_monitors",
                               return_value=[{"name": "eDP-1"}]), \
                mock.patch.object(self.dc, "save_rule",
                                  side_effect=self.dc.ConfigError("disk full")):
            code = self.dc.cmd_save(args)
        self.assertEqual(code, 1)
        # guard_visible_layout refuses the rule, so nothing was ever applied.
        self.assertEqual(self.applies, [])

    def _error_payload(self, args, **patches):
        """Run cmd_save and return the single emitted (failing) payload."""
        payloads = []
        with mock.patch.object(self.dc, "_emit", side_effect=payloads.append), \
                mock.patch.object(self.dc, "load_monitors",
                                  return_value=self.live), \
                mock.patch.object(self.dc, "save_rule",
                                  side_effect=self.dc.ConfigError("disk full")):
            code = self.dc.cmd_save(args)
        self.assertEqual(code, 1)
        self.assertEqual(len(payloads), 1)
        self.assertFalse(payloads[0]["ok"])
        return payloads[0]["error"]

    def test_fallback_success_reports_the_restored_live_arrangement(self):
        # The stale stored disabled = true fails the guarded rollback; the
        # live snapshot restores the prior arrangement. The error must still
        # name the persistence failure and admit the stored literals were
        # skipped instead of reporting success or a bare "disk full".
        self.path.write_text(
            'hl.monitor({ output = "eDP-1", disabled = true })\n',
            encoding="utf-8")
        self.live = [
            {"name": "eDP-1", "width": 1920, "height": 1080,
             "refreshRate": 60, "x": 0, "y": 0, "scale": 1,
             "transform": 0, "disabled": False, "mirrorOf": "none"},
        ]
        args = argparse.Namespace(
            config=str(self.path),
            rule='{"name": "eDP-1", "mode": "1280x720@60"}',
        )
        error = self._error_payload(args)
        self.assertIn("disk full", error)
        self.assertIn("rolled back to the live snapshot", error)
        self.assertIn("stored literals were skipped", error)

    def test_both_rollback_failures_are_reported(self):
        # The guarded stored-rule rollback fails on the stale disabled rule
        # and the live-snapshot fallback fails too: the final error must
        # carry both reasons, not only the fallback's.
        self.path.write_text(
            'hl.monitor({ output = "eDP-1", disabled = true })\n',
            encoding="utf-8")
        self.live = [
            {"name": "eDP-1", "width": 1920, "height": 1080,
             "refreshRate": 60, "x": 0, "y": 0, "scale": 1,
             "transform": 0, "disabled": False, "mirrorOf": "none"},
        ]
        args = argparse.Namespace(
            config=str(self.path),
            rule='{"name": "eDP-1", "mode": "1280x720@60"}',
        )

        def fake_apply(fields):
            self.applies.append(dict(fields))
            if len(self.applies) > 1:
                # The forward apply succeeds; every rollback attempt fails.
                raise self.dc.ConfigError("mode unavailable")
            return {"ok": True, "rule": "hl.monitor({...})", "result": "ok"}

        with mock.patch.object(self.dc, "apply_rule", fake_apply), \
                mock.patch.object(self.dc, "_emit") as emit, \
                mock.patch.object(self.dc, "load_monitors",
                                  return_value=self.live), \
                mock.patch.object(self.dc, "save_rule",
                                  side_effect=self.dc.ConfigError("disk full")):
            code = self.dc.cmd_save(args)
        self.assertEqual(code, 1)
        error = emit.call_args[0][0]["error"]
        self.assertIn("disk full", error)
        # The stored-literal rollback failure ...
        self.assertIn("refusing to disable the last display", error)
        # ... and the live-snapshot fallback failure are both reported.
        self.assertIn("mode unavailable", error)
        self.assertEqual(len(self.applies), 2)


if __name__ == "__main__":
    unittest.main()
