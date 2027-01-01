"""Check template extraction from an authored wineboot installation tree."""
import os
import subprocess
import tempfile
import unittest
from pathlib import Path


class PrefixTemplateTests(unittest.TestCase):
    # spec: WINE-SES-6
    def test_system32_subdirectories_keep_installed_modules_and_data(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            install = root / "install"
            binaries = install / "bin"
            modules = install / "lib/wine/i386-windows"
            binaries.mkdir(parents=True)
            modules.mkdir(parents=True)
            (modules / "wbemprox.dll").write_bytes(b"authored module fixture")
            host_font_path = r'"Font"="Z:\\usr\\share\\fonts\\fixture.ttf"'  # privacy: allow synthetic Wine host-root line
            wine = binaries / "wine"
            wine.write_text(f'''#!/bin/sh
set -eu
[ "$1" = wineboot ] || exit 0
if [ -n "${{WINEARCH:-}}" ]; then
    echo "unexpected WINEARCH=$WINEARCH in legacy i386 install" >&2
    exit 1
fi
modules="$(dirname "$0")/../lib/wine/i386-windows"
mkdir -p "$WINEPREFIX/drive_c/windows/system32/wbem"
mkdir -p "$WINEPREFIX/drive_c/windows/system32/catroot"
mkdir -p "$WINEPREFIX/drive_c/windows/syswow64"
mkdir -p "$WINEPREFIX/drive_c/windows/globalization"
for file in system.reg user.reg userdef.reg; do
    cat >"$WINEPREFIX/$file" <<'EOF'
WINE REGISTRY Version 2
#arch=win32
"Hostname"="build-host"
"NV Hostname"="build-host"
{host_font_path}
"Keep"="ok"
EOF
done
cp "$modules/wbemprox.dll" "$WINEPREFIX/drive_c/windows/system32/wbem/wbemprox.dll"
cp "$modules/wbemprox.dll" "$WINEPREFIX/drive_c/windows/system32/wbemprox.dll"
printf 'installed data' >"$WINEPREFIX/drive_c/windows/system32/wbem/data"
printf 'excluded' >"$WINEPREFIX/drive_c/windows/syswow64/data"
printf 'excluded' >"$WINEPREFIX/drive_c/windows/globalization/data"
''')
            wine.chmod(0o755)
            server = binaries / "wineserver"
            server.write_text("#!/bin/sh\nexit 0\n")
            server.chmod(0o755)
            output = root / "template"
            subprocess.run(
                ["sh", str(Path(__file__).with_name("prefix-template.sh")),
                 str(install), str(output)], check=True,
            )
            self.assertEqual(
                (output / "links.tsv").read_text(),
                "drive_c/windows/system32/wbem/wbemprox.dll\twbemprox.dll\n",
            )
            system = output / "drive_c/windows/system32"
            self.assertEqual((system / "wbem/data").read_text(), "installed data")
            self.assertTrue((system / "catroot").is_dir())
            self.assertFalse((system / "wbemprox.dll").exists())
            self.assertFalse((output / "drive_c/windows/syswow64").exists())
            self.assertFalse((output / "drive_c/windows/globalization").exists())
            for reg in ("system.reg", "user.reg", "userdef.reg"):
                text = (output / reg).read_text()
                self.assertIn("#arch=win32\n", text)
                self.assertIn('"Keep"="ok"\n', text)
                self.assertNotIn("Z:\\\\", text)  # privacy: allow verifying stripped host root
                self.assertNotIn('"Hostname"=', text)
                self.assertNotIn('"NV Hostname"=', text)

    # spec: WINE-SES-6
    def test_unified_win64_wow64_preserves_syswow64_deduplicates_both_arches_and_strips_host_paths(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            install = root / "install"
            binaries = install / "bin"
            modules64 = install / "lib/wine/x86_64-windows"
            modules32 = install / "lib/wine/i386-windows"
            nls = install / "share/wine/nls"
            for directory in (binaries, modules64, modules32, nls):
                directory.mkdir(parents=True)
            (modules64 / "wbemprox.dll").write_bytes(b"authored x86_64 wbemprox")
            (modules32 / "wbemprox.dll").write_bytes(b"authored i386 wbemprox")
            (modules64 / "comctl32_v6.dll").write_bytes(b"authored x86_64 comctl32 v6")
            (modules32 / "comctl32_v6.dll").write_bytes(b"authored i386 comctl32 v6")
            (modules64 / "notepad.exe").write_bytes(b"authored x86_64 notepad")
            (modules32 / "regsvr32.exe").write_bytes(b"authored i386 regsvr32")
            (nls / "c_1252.nls").write_bytes(b"authored nls fixture")

            host_font_path = r'"Font"="Z:\\usr\\share\\fonts\\fixture.ttf"'  # privacy: allow synthetic Wine host-root line
            log = root / "wine-calls.log"
            wine = binaries / "wine"
            wine.write_text(f'''#!/bin/sh
set -eu
printf '%s | %s\\n' "${{WINEARCH:-unset}}" "$*" >>"{log}"
[ "$1" = wineboot ] || exit 0
if [ "${{WINEARCH:-}}" != win64 ]; then
    echo "expected WINEARCH=win64 for unified install" >&2
    exit 1
fi
m64="$(dirname "$0")/../lib/wine/x86_64-windows"
m32="$(dirname "$0")/../lib/wine/i386-windows"
nls="$(dirname "$0")/../share/wine/nls"
mkdir -p "$WINEPREFIX/drive_c/windows/system32/wbem"
mkdir -p "$WINEPREFIX/drive_c/windows/system32/catroot"
mkdir -p "$WINEPREFIX/drive_c/windows/syswow64/wbem"
mkdir -p "$WINEPREFIX/drive_c/windows/syswow64/catroot"
mkdir -p "$WINEPREFIX/drive_c/windows/winsxs/amd64_common"
mkdir -p "$WINEPREFIX/drive_c/windows/winsxs/x86_common"
mkdir -p "$WINEPREFIX/drive_c/windows/globalization"
for file in system.reg user.reg userdef.reg; do
    cat >"$WINEPREFIX/$file" <<'EOF'
WINE REGISTRY Version 2
;; All keys relative to \\Machine

#arch=win64
"Hostname"="build-host"
"NV Hostname"="build-host"
{host_font_path}
"Keep"="win64-ok"
EOF
done
cp "$m64/wbemprox.dll" "$WINEPREFIX/drive_c/windows/system32/wbemprox.dll"
cp "$m64/wbemprox.dll" "$WINEPREFIX/drive_c/windows/system32/wbem/wbemprox.dll"
cp "$m32/wbemprox.dll" "$WINEPREFIX/drive_c/windows/system32/wbem/foreign32.dll"
cp "$m32/wbemprox.dll" "$WINEPREFIX/drive_c/windows/syswow64/wbemprox.dll"
cp "$m32/regsvr32.exe" "$WINEPREFIX/drive_c/windows/syswow64/regsvr32.exe"
cp "$m32/wbemprox.dll" "$WINEPREFIX/drive_c/windows/syswow64/wbem/wbemprox.dll"
cp "$nls/c_1252.nls" "$WINEPREFIX/drive_c/windows/system32/c_1252.nls"
cp "$nls/c_1252.nls" "$WINEPREFIX/drive_c/windows/syswow64/c_1252.nls"
cp "$m64/notepad.exe" "$WINEPREFIX/drive_c/windows/notepad.exe"
cp "$m64/comctl32_v6.dll" "$WINEPREFIX/drive_c/windows/winsxs/amd64_common/comctl32.dll"
cp "$m32/comctl32_v6.dll" "$WINEPREFIX/drive_c/windows/winsxs/x86_common/comctl32.dll"
printf 'sys32 top data' >"$WINEPREFIX/drive_c/windows/system32/custom.dat"
printf 'sys32 wbem data' >"$WINEPREFIX/drive_c/windows/system32/wbem/data"
printf 'wow64 top data' >"$WINEPREFIX/drive_c/windows/syswow64/data"
printf 'wow64 wbem data' >"$WINEPREFIX/drive_c/windows/syswow64/wbem/data"
printf 'excluded' >"$WINEPREFIX/drive_c/windows/globalization/data"
''')
            wine.chmod(0o755)
            server = binaries / "wineserver"
            server.write_text("#!/bin/sh\nexit 0\n")
            server.chmod(0o755)
            output = root / "template"
            subprocess.run(
                ["sh", str(Path(__file__).with_name("prefix-template.sh")),
                 str(install), str(output)], check=True,
            )

            # Both 64-bit and WoW64 regsvr32 ran under WINEARCH=win64.
            calls = log.read_text().splitlines()
            self.assertIn("win64 | wineboot --init", calls)
            self.assertIn("win64 | regsvr32 /s winegstreamer.dll", calls)
            self.assertIn(r"win64 | C:\windows\syswow64\regsvr32.exe /s winegstreamer.dll", calls)

            # Verify links.tsv entries are unambiguous, arch-qualified, and non-duplicated.
            expected_links = [
                ("drive_c/windows/notepad.exe", "x86_64-windows/notepad.exe"),
                ("drive_c/windows/system32/wbem/wbemprox.dll", "x86_64-windows/wbemprox.dll"),
                ("drive_c/windows/syswow64/wbem/wbemprox.dll", "i386-windows/wbemprox.dll"),
                ("drive_c/windows/winsxs/amd64_common/comctl32.dll", "x86_64-windows/comctl32_v6.dll"),
                ("drive_c/windows/winsxs/x86_common/comctl32.dll", "i386-windows/comctl32_v6.dll"),
            ]
            actual_lines = (output / "links.tsv").read_text().splitlines()
            self.assertEqual(actual_lines, [f"{dst}\t{src}" for dst, src in expected_links])
            for dst, src in expected_links:
                self.assertTrue((install / "lib/wine" / src).is_file(), f"missing target {src}")
                self.assertFalse((output / dst).exists(), f"deduplicated file copied: {dst}")

            # Top-level modules and NLS files are skipped; non-module files and subdirs stay.
            system32 = output / "drive_c/windows/system32"
            syswow64 = output / "drive_c/windows/syswow64"
            self.assertFalse((system32 / "wbemprox.dll").exists())
            self.assertFalse((system32 / "c_1252.nls").exists())
            self.assertFalse((syswow64 / "wbemprox.dll").exists())
            self.assertFalse((syswow64 / "regsvr32.exe").exists())
            self.assertFalse((syswow64 / "c_1252.nls").exists())
            self.assertEqual((system32 / "custom.dat").read_text(), "sys32 top data")
            self.assertEqual((system32 / "wbem/data").read_text(), "sys32 wbem data")
            self.assertEqual((system32 / "wbem/foreign32.dll").read_bytes(), b"authored i386 wbemprox")
            self.assertTrue((system32 / "catroot").is_dir())
            self.assertEqual((syswow64 / "data").read_text(), "wow64 top data")
            self.assertEqual((syswow64 / "wbem/data").read_text(), "wow64 wbem data")
            self.assertTrue((syswow64 / "catroot").is_dir())
            self.assertFalse((output / "drive_c/windows/globalization").exists())

            # Registry files keep #arch=win64 and strip build-machine host paths and hostnames.
            for reg in ("system.reg", "user.reg", "userdef.reg"):
                text = (output / reg).read_text()
                self.assertIn("#arch=win64\n", text)
                self.assertIn('"Keep"="win64-ok"\n', text)
                self.assertNotIn("Z:\\\\", text)  # privacy: allow verifying stripped host root
                self.assertNotIn('"Hostname"=', text)
                self.assertNotIn('"NV Hostname"=', text)
                self.assertNotIn("build-host", text)

    # spec: WINE-SES-6
    def test_filenames_with_spaces_succeed_and_tab_or_newline_paths_are_rejected(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            install = root / "install"
            binaries = install / "bin"
            modules64 = install / "lib/wine/x86_64-windows"
            modules32 = install / "lib/wine/i386-windows"
            for directory in (binaries, modules64, modules32):
                directory.mkdir(parents=True)
            (modules32 / "sample.dll").write_bytes(b"authored i386 sample")
            (modules64 / "sample.dll").write_bytes(b"authored x86_64 sample")

            wine = binaries / "wine"
            wine.write_text(r'''#!/bin/sh
set -eu
[ "$1" = wineboot ] || exit 0
m32="$(dirname "$0")/../lib/wine/i386-windows"
m64="$(dirname "$0")/../lib/wine/x86_64-windows"
mkdir -p "$WINEPREFIX/drive_c/Program Files (x86)/My App"
mkdir -p "$WINEPREFIX/drive_c/Program Files/Common Files"
for file in system.reg user.reg userdef.reg; do
    printf 'WINE REGISTRY Version 2\n#arch=win64\n' >"$WINEPREFIX/$file"
done
cp "$m32/sample.dll" "$WINEPREFIX/drive_c/Program Files (x86)/My App/sample.dll"
cp "$m64/sample.dll" "$WINEPREFIX/drive_c/Program Files/Common Files/sample.dll"
printf 'spaced data' >"$WINEPREFIX/drive_c/Program Files (x86)/My App/my file.txt"
if [ -n "${BAD_NAME_KIND:-}" ]; then
    python3 - "$WINEPREFIX" "$BAD_NAME_KIND" <<'PY'
import os, sys
prefix, kind = sys.argv[1], sys.argv[2]
bad = "bad\tname.txt" if kind == "tab" else "bad\nname.txt"
with open(os.path.join(prefix, "drive_c/Program Files", bad), "wb") as fh:
    fh.write(b"invalid")
PY
fi
''')
            wine.chmod(0o755)
            server = binaries / "wineserver"
            server.write_text("#!/bin/sh\nexit 0\n")
            server.chmod(0o755)

            output = root / "template-spaces"
            subprocess.run(
                ["sh", str(Path(__file__).with_name("prefix-template.sh")),
                 str(install), str(output)], check=True,
            )
            self.assertEqual(
                (output / "links.tsv").read_text().splitlines(),
                [
                    "drive_c/Program Files (x86)/My App/sample.dll\ti386-windows/sample.dll",
                    "drive_c/Program Files/Common Files/sample.dll\tx86_64-windows/sample.dll",
                ],
            )
            self.assertEqual(
                (output / "drive_c/Program Files (x86)/My App/my file.txt").read_text(),
                "spaced data",
            )

            # Filenames with tabs or newlines must fail explicitly instead of corrupting links.tsv.
            for kind in ("tab", "newline"):
                bad_wine = binaries / "wine"
                bad_out = root / f"template-{kind}"
                env = dict(subprocess.os.environ)
                # prefix-template.sh uses `env -i` for wine, so bake the trigger into the fake wine binary.
                script = bad_wine.read_text()
                marker = 'if [ -n "${BAD_NAME_KIND:-}" ]; then'
                self.assertIn(marker, script)
                bad_wine.write_text(script.replace(marker, f'BAD_NAME_KIND={kind}\n{marker}', 1))
                bad_wine.chmod(0o755)
                try:
                    proc = subprocess.run(
                        ["sh", str(Path(__file__).with_name("prefix-template.sh")),
                         str(install), str(bad_out)],
                        capture_output=True, text=True, env=env,
                    )
                finally:
                    bad_wine.write_text(script)
                    bad_wine.chmod(0o755)
                self.assertNotEqual(proc.returncode, 0, f"{kind} filename unexpectedly succeeded")
                self.assertIn("tab or newline", proc.stderr)

    # spec: WINE-SES-6
    def test_relative_output_path_and_top_level_v6_aliases_work_across_arches(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            install = root / "install"
            binaries = install / "bin"
            modules64 = install / "lib/wine/x86_64-windows"
            modules32 = install / "lib/wine/i386-windows"
            for directory in (binaries, modules64, modules32):
                directory.mkdir(parents=True)
            # Only comctl32_v6.dll and other_v6.dll exist (no comctl32.dll or other.dll).
            (modules64 / "comctl32_v6.dll").write_bytes(b"authored x86_64 comctl32 v6")
            (modules32 / "comctl32_v6.dll").write_bytes(b"authored i386 comctl32 v6")
            (modules64 / "other_v6.dll").write_bytes(b"authored x86_64 other v6")
            (modules32 / "other_v6.dll").write_bytes(b"authored i386 other v6")
            (modules64 / "wbemprox.dll").write_bytes(b"authored x86_64 wbemprox")
            (modules32 / "wbemprox.dll").write_bytes(b"authored i386 wbemprox")

            wine = binaries / "wine"
            wine.write_text(r'''#!/bin/sh
set -eu
[ "$1" = wineboot ] || exit 0
m64="$(dirname "$0")/../lib/wine/x86_64-windows"
m32="$(dirname "$0")/../lib/wine/i386-windows"
mkdir -p "$WINEPREFIX/drive_c/windows/system32"
mkdir -p "$WINEPREFIX/drive_c/windows/syswow64"
for file in system.reg user.reg userdef.reg; do
    printf 'WINE REGISTRY Version 2\n#arch=win64\n' >"$WINEPREFIX/$file"
done
# Exact top-level module names are skipped because sessions link them directly.
cp "$m64/wbemprox.dll" "$WINEPREFIX/drive_c/windows/system32/wbemprox.dll"
cp "$m32/wbemprox.dll" "$WINEPREFIX/drive_c/windows/syswow64/wbemprox.dll"
# Renamed top-level aliases backed only by *_v6.dll must emit links.tsv entries.
cp "$m64/comctl32_v6.dll" "$WINEPREFIX/drive_c/windows/system32/comctl32.dll"
cp "$m32/comctl32_v6.dll" "$WINEPREFIX/drive_c/windows/syswow64/comctl32.dll"
# Divergent bytes for an existing *_v6.dll candidate must be retained as regular files.
printf 'custom x86_64 other' >"$WINEPREFIX/drive_c/windows/system32/other.dll"
printf 'custom i386 other' >"$WINEPREFIX/drive_c/windows/syswow64/other.dll"
printf 'keep me' >"$WINEPREFIX/drive_c/windows/syswow64/note.txt"
''')
            wine.chmod(0o755)
            server = binaries / "wineserver"
            server.write_text("#!/bin/sh\nexit 0\n")
            server.chmod(0o755)

            # Invoke with relative install and output paths under CDPATH=. from `root`.
            rel_output = Path("nested/rel-template")
            cdpath_env = {**os.environ, "CDPATH": "."}
            subprocess.run(
                ["sh", str(Path(__file__).with_name("prefix-template.sh")),
                 "install", str(rel_output)],
                cwd=root,
                env=cdpath_env,
                check=True,
            )
            output = root / rel_output
            for reg in ("system.reg", "user.reg", "userdef.reg"):
                self.assertIn("#arch=win64\n", (output / reg).read_text())
            self.assertEqual(
                (output / "links.tsv").read_text().splitlines(),
                [
                    "drive_c/windows/system32/comctl32.dll\tx86_64-windows/comctl32_v6.dll",
                    "drive_c/windows/syswow64/comctl32.dll\ti386-windows/comctl32_v6.dll",
                ],
            )
            self.assertFalse((output / "drive_c/windows/system32/wbemprox.dll").exists())
            self.assertFalse((output / "drive_c/windows/syswow64/wbemprox.dll").exists())
            self.assertFalse((output / "drive_c/windows/system32/comctl32.dll").exists())
            self.assertFalse((output / "drive_c/windows/syswow64/comctl32.dll").exists())
            self.assertEqual((output / "drive_c/windows/system32/other.dll").read_text(), "custom x86_64 other")
            self.assertEqual((output / "drive_c/windows/syswow64/other.dll").read_text(), "custom i386 other")
            self.assertEqual((output / "drive_c/windows/syswow64/note.txt").read_text(), "keep me")

            # Legacy i386-only mode also resolves relative output paths and emits bare *_v6.dll aliases.
            legacy_install = root / "legacy-install"
            legacy_bin = legacy_install / "bin"
            legacy_m32 = legacy_install / "lib/wine/i386-windows"
            for directory in (legacy_bin, legacy_m32):
                directory.mkdir(parents=True)
            (legacy_m32 / "comctl32_v6.dll").write_bytes(b"authored legacy comctl32 v6")
            (legacy_m32 / "other_v6.dll").write_bytes(b"authored legacy other v6")
            (legacy_m32 / "wbemprox.dll").write_bytes(b"authored legacy wbemprox")
            legacy_wine = legacy_bin / "wine"
            legacy_wine.write_text(r'''#!/bin/sh
set -eu
[ "$1" = wineboot ] || exit 0
m32="$(dirname "$0")/../lib/wine/i386-windows"
mkdir -p "$WINEPREFIX/drive_c/windows/system32"
for file in system.reg user.reg userdef.reg; do
    printf 'WINE REGISTRY Version 2\n#arch=win32\n' >"$WINEPREFIX/$file"
done
cp "$m32/wbemprox.dll" "$WINEPREFIX/drive_c/windows/system32/wbemprox.dll"
cp "$m32/comctl32_v6.dll" "$WINEPREFIX/drive_c/windows/system32/comctl32.dll"
printf 'custom legacy other' >"$WINEPREFIX/drive_c/windows/system32/other.dll"
''')
            legacy_wine.chmod(0o755)
            legacy_server = legacy_bin / "wineserver"
            legacy_server.write_text("#!/bin/sh\nexit 0\n")
            legacy_server.chmod(0o755)
            legacy_rel = Path("nested/legacy-rel-template")
            subprocess.run(
                ["sh", str(Path(__file__).with_name("prefix-template.sh")),
                 "legacy-install", str(legacy_rel)],
                cwd=root,
                env=cdpath_env,
                check=True,
            )
            legacy_out = root / legacy_rel
            self.assertIn("#arch=win32\n", (legacy_out / "system.reg").read_text())
            self.assertEqual(
                (legacy_out / "links.tsv").read_text().splitlines(),
                ["drive_c/windows/system32/comctl32.dll\tcomctl32_v6.dll"],
            )
            self.assertFalse((legacy_out / "drive_c/windows/system32/wbemprox.dll").exists())
            self.assertFalse((legacy_out / "drive_c/windows/system32/comctl32.dll").exists())
            self.assertEqual((legacy_out / "drive_c/windows/system32/other.dll").read_text(), "custom legacy other")

    # spec: WINE-SES-6
    def test_standalone_win64_install_uses_win64_arch_and_x86_64_links(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            install = root / "win64-only"
            binaries = install / "bin"
            modules64 = install / "lib/wine/x86_64-windows"
            for directory in (binaries, modules64):
                directory.mkdir(parents=True)
            (modules64 / "wbemprox.dll").write_bytes(b"authored win64 wbemprox")
            wine = binaries / "wine"
            wine.write_text(r'''#!/bin/sh
set -eu
[ "$1" = wineboot ] || exit 0
if [ "${WINEARCH:-}" != win64 ]; then
    echo "expected WINEARCH=win64 for standalone win64 install" >&2
    exit 1
fi
m64="$(dirname "$0")/../lib/wine/x86_64-windows"
mkdir -p "$WINEPREFIX/drive_c/windows/system32/wbem"
mkdir -p "$WINEPREFIX/drive_c/windows/syswow64"
for file in system.reg user.reg userdef.reg; do
    printf 'WINE REGISTRY Version 2\n#arch=win64\n' >"$WINEPREFIX/$file"
done
cp "$m64/wbemprox.dll" "$WINEPREFIX/drive_c/windows/system32/wbemprox.dll"
cp "$m64/wbemprox.dll" "$WINEPREFIX/drive_c/windows/system32/wbem/wbemprox.dll"
printf 'excluded' >"$WINEPREFIX/drive_c/windows/syswow64/data"
''')
            wine.chmod(0o755)
            server = binaries / "wineserver"
            server.write_text("#!/bin/sh\nexit 0\n")
            server.chmod(0o755)

            output = root / "template-win64"
            subprocess.run(
                ["sh", str(Path(__file__).with_name("prefix-template.sh")),
                 str(install), str(output)],
                check=True,
            )
            self.assertIn("#arch=win64\n", (output / "system.reg").read_text())
            self.assertEqual(
                (output / "links.tsv").read_text().splitlines(),
                ["drive_c/windows/system32/wbem/wbemprox.dll\tx86_64-windows/wbemprox.dll"],
            )
            self.assertFalse((output / "drive_c/windows/system32/wbemprox.dll").exists())
            self.assertFalse((output / "drive_c/windows/syswow64").exists())

    # spec: WINE-SES-6
    def test_strips_machine_computername_and_tcpip_domain_only_in_identity_sections(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            install = root / "install"
            binaries = install / "bin"
            modules64 = install / "lib/wine/x86_64-windows"
            modules32 = install / "lib/wine/i386-windows"
            for directory in (binaries, modules64, modules32):
                directory.mkdir(parents=True)
            wine = binaries / "wine"
            wine.write_text(r'''#!/bin/sh
set -eu
[ "$1" = wineboot ] || exit 0
mkdir -p "$WINEPREFIX/drive_c/windows/system32"
cat >"$WINEPREFIX/system.reg" <<'EOF'
WINE REGISTRY Version 2
#arch=win64

[System\\CurrentControlSet\\Control\\ComputerName\\ActiveComputerName] 1700000000
"ComputerName"="BUILD-HOST-ACTIVE"
"KeepActive"="yes"

[System\\CurrentControlSet\\Control\\ComputerName\\ComputerName] 1700000000
"ComputerName"="BUILD-HOST-STATIC"
"KeepStatic"="yes"

[System\\CurrentControlSet\\Services\\Tcpip\\Parameters] 1700000000
"Hostname"="build-host"
"NV Hostname"="build-host"
"Domain"="corp.internal"
"DhcpDomain"="dhcp.internal"
"KeepTcpip"="yes"

[Software\\Example\\Unrelated] 1700000000
"ComputerName"="preserved-app-value"
"Domain"="preserved-domain-value"
EOF
for file in user.reg userdef.reg; do
    printf 'WINE REGISTRY Version 2\n#arch=win64\n' >"$WINEPREFIX/$file"
done
''')
            wine.chmod(0o755)
            server = binaries / "wineserver"
            server.write_text("#!/bin/sh\nexit 0\n")
            server.chmod(0o755)

            output = root / "template-identity"
            subprocess.run(
                ["sh", str(Path(__file__).with_name("prefix-template.sh")),
                 str(install), str(output)],
                check=True,
            )
            system_reg = (output / "system.reg").read_text(encoding="utf-8")
            self.assertNotIn("BUILD-HOST-ACTIVE", system_reg)
            self.assertNotIn("BUILD-HOST-STATIC", system_reg)
            self.assertNotIn("build-host", system_reg)
            self.assertNotIn("corp.internal", system_reg)
            self.assertNotIn("dhcp.internal", system_reg)
            self.assertIn('"KeepActive"="yes"', system_reg)
            self.assertIn('"KeepStatic"="yes"', system_reg)
            self.assertIn('"KeepTcpip"="yes"', system_reg)
            self.assertIn('"ComputerName"="preserved-app-value"', system_reg)
            self.assertIn('"Domain"="preserved-domain-value"', system_reg)


if __name__ == "__main__":
    unittest.main()
