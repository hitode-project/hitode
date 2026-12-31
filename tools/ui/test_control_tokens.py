"""Tests for tools/ui/check_control_tokens.py."""
from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("check_control_tokens", HERE / "check_control_tokens.py")
gate = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(gate)


class ControlTokenRules(unittest.TestCase):
    def test_accepts_token_driven_controls(self) -> None:
        source = """
<div class="toolbar">
  <button class="primary">Save</button>
  <button class="quiet">Cancel</button>
</div>
<style>
  .toolbar button {
    min-height: var(--action-height);
    height: auto;
    padding: 5px var(--action-padding);
    border-radius: var(--radius-pill);
    color: var(--fg);
  }
</style>
"""
        self.assertEqual(gate.scan_svelte_source(source), [])

    def test_rejects_hardcoded_metric_color_inline_style_and_fixed_height(self) -> None:
        source = """
<button class="quiet" style="height: 40px; color: #123456">Bad</button>
<style>
  .primary {
    height: 38px;
    border-radius: 19px;
    background: #3366ff;
  }
</style>
"""
        issues = gate.scan_svelte_source(source)
        kinds = [msg.split(":", 1)[0] for _, msg in issues]
        self.assertIn("inline-style on <button>", kinds)
        self.assertIn("hardcoded-metric in `.primary`", kinds)
        self.assertIn("fixed-action-height in `.primary`", kinds)
        self.assertIn("hardcoded-color in `.primary`", kinds)

    def test_allows_explicit_token_exempt_comment(self) -> None:
        source = """
<!-- token-exempt: translucent video HUD -->
<button class="hud" style="height: 36px">HUD</button>
<style>
  .hud button {
    /* token-exempt: video surface contrast */
    color: #ffffff;
  }
</style>
"""
        self.assertEqual(gate.scan_svelte_source(source), [])

    def test_allows_small_square_checkbox_inputs(self) -> None:
        source = """
<style>
  .pick input {
    width: 16px;
    height: 16px;
  }
</style>
"""
        self.assertEqual(gate.scan_svelte_source(source), [])

    def test_ratchet_rejects_new_violations_and_stale_ceilings(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "apps/adv-launcher/src/components"
            src.mkdir(parents=True)
            clean = src / "Clean.svelte"
            clean.write_text("<style>.quiet { min-height: var(--action-height); }</style>\n", encoding="utf-8")
            bad = src / "Bad.svelte"
            bad.write_text("<style>.quiet { min-height: 40px; }</style>\n", encoding="utf-8")

            failures, stale = gate.audit_directory(root / "apps/adv-launcher/src", root, {})
            self.assertTrue(any("Bad.svelte" in line for line in failures))
            self.assertEqual(stale, [])

            failures2, stale2 = gate.audit_directory(
                root / "apps/adv-launcher/src",
                root,
                {"apps/adv-launcher/src/components/Clean.svelte": 1, "apps/adv-launcher/src/components/Bad.svelte": 1},
            )
            self.assertEqual(failures2, [])
            self.assertTrue(any("Clean.svelte" in line for line in stale2))


if __name__ == "__main__":
    unittest.main()
