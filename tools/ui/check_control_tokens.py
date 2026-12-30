#!/usr/bin/env python3
"""Audit launcher frontend controls to ensure they go through the shared CSS token layer.

The shared token layer lives in:
  - apps/adv-launcher/src/themes.css
  - apps/adv-launcher/src/app.css
  - apps/adv-launcher/src/controls.css
  - apps/adv-launcher/src/subpages.css

Every Svelte component/page control (`button`, `.primary`, `.secondary`, `.quiet`,
`.btn`, `.field`, `input`, `select`, `textarea`) must consume design tokens
(`var(--action-height*)`, `var(--control-height)`, `var(--radius-pill)`,
`var(--radius-control)`, `var(--text-*)`, semantic color tokens) instead of
hardcoding raw pixel metrics, raw colors, inline styles, or fixed single-line
action heights that clip translated labels.

Genuine non-token surfaces (such as translucent video-overlay HUDs or custom
canvas hit targets) may opt out per rule with `/* token-exempt: reason */` or
`<!-- token-exempt: reason -->` on the same or preceding line.

Pre-existing legacy files carry an exact ratchet ceiling in LEGACY_CEILINGS:
violations may never increase, new files start at 0, and reducing a file below
its ceiling prompts lowering the ceiling toward 0.
"""
from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent
SRC = ROOT / "apps/adv-launcher/src"

CTRL_SEL = re.compile(
    r"(^|[,\s>+~])(button|\.primary|\.secondary|\.quiet|\.btn|\.field|input|select|textarea)"
    r"(?=[\s,.:#\[>+~]|$)"
)
ACTION_SEL = re.compile(r"(^|[,\s>+~])(\.primary|\.secondary|\.quiet|\.btn)(?=[\s,.:#\[>+~]|$)")
COLOR_PROP = re.compile(
    r"(?<![\w-])(?:background(?:-color)?|color|border(?:-color)?|outline)\s*:\s*[^;]*"
    r"(?:#[0-9a-fA-F]{3,8}\b|rgba?\(|hsla?\()"
)
METRIC_PROP = re.compile(
    r"(?<![\w-])(?:min-)?height\s*:\s*\d+(?:\.\d+)?px"
    r"|(?<![\w-])border-radius\s*:\s*\d+(?:\.\d+)?px"
)
FIXED_HEIGHT = re.compile(r"(?<![\w-])height\s*:\s*(?!auto\b|100%\b|fit-content\b)[^;]+")
INLINE_BAD = re.compile(
    r"(?<![\w-])(height|min-height|border-radius|background|color|font-size|padding)\s*:\s*[^;]*"
    r"(?:\d+px|#[0-9a-fA-F]{3,8}\b|rgba?\(|hsla?\()"
)

# Container classes recognized by controls.css for `.quiet` pill token styling.
TOKEN_CONTAINERS = {
    "row", "row-acts", "toolbar", "tools", "inline-form", "offer", "batch-acts",
    "tx-acts", "tx-actions", "file-row", "shot-row", "cache-row", "summary", "item",
    "fill", "fonts", "rw", "profile-actions", "profile-select-wrap", "actions",
    "acts", "link-row", "sec-head", "head-acts", "heading", "foot",
}

# Pre-existing legacy ceilings. Never add new files here; shrink counts toward 0.
LEGACY_CEILINGS: dict[str, int] = {
    "apps/adv-launcher/src/components/AddGameButton.svelte": 1,
    "apps/adv-launcher/src/components/AndroidStorageSetting.svelte": 1,
    "apps/adv-launcher/src/components/CoverEditor.svelte": 3,
    "apps/adv-launcher/src/components/CoverManager.svelte": 5,
    "apps/adv-launcher/src/components/CustomKeys.svelte": 4,
    "apps/adv-launcher/src/components/Dictionaries.svelte": 1,
    "apps/adv-launcher/src/components/EditTitle.svelte": 6,
    "apps/adv-launcher/src/components/FailureReport.svelte": 1,
    "apps/adv-launcher/src/components/FeedbackMail.svelte": 2,
    "apps/adv-launcher/src/components/FolderChoice.svelte": 6,
    "apps/adv-launcher/src/components/GameActions.svelte": 4,
    "apps/adv-launcher/src/components/GamepadKeyPicker.svelte": 3,
    "apps/adv-launcher/src/components/GamepadPanel.svelte": 3,
    "apps/adv-launcher/src/components/GamepadSettingRow.svelte": 1,
    "apps/adv-launcher/src/components/GlossaryAnki.svelte": 1,
    "apps/adv-launcher/src/components/ImmersiveLibrary.svelte": 3,
    "apps/adv-launcher/src/components/ImportMini.svelte": 2,
    "apps/adv-launcher/src/components/Introduction.svelte": 1,
    "apps/adv-launcher/src/components/JitRow.svelte": 2,
    "apps/adv-launcher/src/components/MemoryNotice.svelte": 6,
    "apps/adv-launcher/src/components/MetadataGuide.svelte": 6,
    "apps/adv-launcher/src/components/NetworkLimit.svelte": 2,
    "apps/adv-launcher/src/components/PhoneImportMini.svelte": 2,
    "apps/adv-launcher/src/components/PhoneImportPermission.svelte": 6,
    "apps/adv-launcher/src/components/PhoneSettingsGameForm.svelte": 1,
    "apps/adv-launcher/src/components/RadialEditor.svelte": 3,
    "apps/adv-launcher/src/components/RadialSettingRow.svelte": 1,
    "apps/adv-launcher/src/components/RecordDialog.svelte": 6,
    "apps/adv-launcher/src/components/ReportDetails.svelte": 1,
    "apps/adv-launcher/src/components/ReportHistory.svelte": 1,
    "apps/adv-launcher/src/components/ResumeGame.svelte": 2,
    "apps/adv-launcher/src/components/SaveImportSheet.svelte": 4,
    "apps/adv-launcher/src/components/SaveStorageSetting.svelte": 1,
    "apps/adv-launcher/src/components/ScanExe.svelte": 4,
    "apps/adv-launcher/src/components/SettingsAccent.svelte": 10,
    "apps/adv-launcher/src/components/SettingsAppearance.svelte": 2,
    "apps/adv-launcher/src/components/SettingsGameForm.svelte": 1,
    "apps/adv-launcher/src/components/SettingsSeg.svelte": 6,
    "apps/adv-launcher/src/components/StorageRow.svelte": 1,
    "apps/adv-launcher/src/components/SubtitleAppearance.svelte": 3,
    "apps/adv-launcher/src/components/SubtitleBar.svelte": 12,
    "apps/adv-launcher/src/components/SubtitleGlossary.svelte": 2,
    "apps/adv-launcher/src/components/SubtitleHud.svelte": 5,
    "apps/adv-launcher/src/components/SubtitleSources.svelte": 3,
    "apps/adv-launcher/src/components/TouchControls.svelte": 2,
    "apps/adv-launcher/src/components/TranslationProfileSelect.svelte": 4,
    "apps/adv-launcher/src/components/TranslationService.svelte": 8,
    "apps/adv-launcher/src/components/TranslationTransfer.svelte": 3,
    "apps/adv-launcher/src/components/Vndb.svelte": 9,
    "apps/adv-launcher/src/components/WineEnvironmentSetting.svelte": 1,
    "apps/adv-launcher/src/components/WordLookup.svelte": 1,
    "apps/adv-launcher/src/pages/Advanced.svelte": 1,
    "apps/adv-launcher/src/pages/GalleryLibrary.svelte": 1,
    "apps/adv-launcher/src/pages/Game.svelte": 31,
    "apps/adv-launcher/src/pages/Import.svelte": 1,
    "apps/adv-launcher/src/pages/Install.svelte": 5,
    "apps/adv-launcher/src/pages/Library.svelte": 1,
    "apps/adv-launcher/src/pages/Network.svelte": 2,
    "apps/adv-launcher/src/pages/Reports.svelte": 2,
    "apps/adv-launcher/src/pages/Scan.svelte": 3,
    "apps/adv-launcher/src/pages/Settings.svelte": 1,
    "apps/adv-launcher/src/pages/WineEnvironment.svelte": 1,
    "apps/adv-launcher/src/phone/GameSettings.svelte": 3,
    "apps/adv-launcher/src/phone/Install.svelte": 2,
    "apps/adv-launcher/src/phone/Launch.svelte": 6,
    "apps/adv-launcher/src/phone/Library.svelte": 7,
    "apps/adv-launcher/src/phone/Report.svelte": 1,
    "apps/adv-launcher/src/phone/Scan.svelte": 2,
}


def scan_svelte_source(text: str) -> list[tuple[int, str]]:
    """Return (line_number, message) violations for one Svelte source file."""
    violations: list[tuple[int, str]] = []

    # Strip <script> and <style> while preserving line numbers for template checks.
    template = re.sub(
        r"<script[^>]*>.*?</script>|<style[^>]*>.*?</style>",
        lambda m: "\n" * m.group(0).count("\n"),
        text,
        flags=re.S,
    )
    tlines = template.splitlines()
    for match in re.finditer(r"<(button|input|select|textarea)\b([^>]*)>", template, re.S):
        tag, attrs = match.group(1), match.group(2)
        style_match = re.search(r'\bstyle\s*=\s*"([^"]+)"', attrs)
        if style_match and INLINE_BAD.search(style_match.group(1)):
            ln = template[: match.start()].count("\n") + 1
            prev = tlines[ln - 2] if ln > 1 else ""
            if "token-exempt:" not in tlines[ln - 1] and "token-exempt:" not in prev:
                violations.append((ln, f"inline-style on <{tag}>: {style_match.group(1).strip()}"))

    style_match = re.search(r"<style[^>]*>(.*)</style>", text, re.S)
    if not style_match:
        return violations

    style_start_line = text[: style_match.start(1)].count("\n") + 1
    css = style_match.group(1)
    for blk in re.finditer(r"([^{}@]+)\{([^{}]+)\}", css):
        sel = " ".join(blk.group(1).split())
        body = blk.group(2)
        if not CTRL_SEL.search(sel):
            continue
        # Native checkbox/radio small square sizing is exempt.
        is_input_only = bool(re.search(r"\binput\b", sel)) and not re.search(
            r"button|\.primary|\.secondary|\.quiet|\.btn|\.field|select|textarea", sel
        )
        if is_input_only and re.search(r"\bheight\s*:\s*1\dpx\b", body) and re.search(r"\bwidth\s*:\s*1\dpx\b", body):
            continue

        lines = body.splitlines()
        for idx, raw in enumerate(lines):
            ln = style_start_line + css[: blk.start(2)].count("\n") + idx
            prev = lines[idx - 1] if idx > 0 else ""
            if "token-exempt:" in raw or "token-exempt:" in prev:
                continue
            code = re.sub(r"/\*.*?\*/", "", raw)
            if COLOR_PROP.search(code):
                violations.append((ln, f"hardcoded-color in `{sel}`: {code.strip()}"))
            if METRIC_PROP.search(code):
                violations.append((ln, f"hardcoded-metric in `{sel}`: {code.strip()}"))
            if (
                ACTION_SEL.search(sel)
                and FIXED_HEIGHT.search(code)
                and "min-height" not in body
                and "height: auto" not in body
            ):
                violations.append((ln, f"fixed-action-height in `{sel}`: {code.strip()}"))

    return violations


def audit_directory(src_root: Path = SRC, repo_root: Path = ROOT, ceilings: dict[str, int] | None = None) -> tuple[list[str], list[str]]:
    """Audit all Svelte files under src_root. Returns (failures, stale_ceilings)."""
    if ceilings is None:
        ceilings = LEGACY_CEILINGS
    failures: list[str] = []
    stale: list[str] = []
    seen: set[str] = set()

    for path in sorted(src_root.rglob("*.svelte")):
        rel = path.relative_to(repo_root).as_posix()
        seen.add(rel)
        found = scan_svelte_source(path.read_text(encoding="utf-8"))
        allowed = ceilings.get(rel, 0)
        if len(found) > allowed:
            failures.append(f"{rel}: {len(found)} violation(s) (ceiling {allowed})")
            for ln, msg in found:
                failures.append(f"  {rel}:{ln}: {msg}")
        elif rel in ceilings and len(found) < allowed:
            stale.append(f"{rel}: has {len(found)} violation(s), lower LEGACY_CEILINGS from {allowed} to {len(found)}")

    for rel in sorted(set(ceilings) - seen):
        stale.append(f"{rel}: file removed, delete from LEGACY_CEILINGS")

    return failures, stale


def main() -> int:
    failures, stale = audit_directory()
    if failures:
        print("UI controls must consume shared CSS tokens (themes.css / controls.css / app.css):")
        print("\n".join(failures))
        return 1
    if stale:
        print("Tighten LEGACY_CEILINGS in tools/ui/check_control_tokens.py:")
        print("\n".join(f"  {line}" for line in stale))
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
