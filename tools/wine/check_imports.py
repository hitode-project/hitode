#!/usr/bin/env python3
"""Verify Hitode's static import lookup with adv-run and the pinned Wine build."""

import argparse
import json
import subprocess
import tempfile
from pathlib import Path

DLL_NOT_FOUND = 0xC0000135


def build(root: Path, output: str, source: str, *args: str) -> None:
    subprocess.run(
        ["i686-w64-mingw32-gcc", "-O2", "-o", output, "-x", "c", "-", "-x", "none", *args],
        input=source, text=True, cwd=root, check=True,
    )


# spec: WINE-SYS-18, NAT-BODY-22
def check(runner: Path, dist: Path, root: Path) -> None:
    build(root, "ab.dll", "__declspec(dllexport) int value(void) { return 11; }", "-shared")
    build(root, "first.dll", "__declspec(dllexport) int value(void) { return 22; }", "-shared")
    build(root, "missing.dll", "__declspec(dllexport) int other(void) { return 33; }", "-shared")
    build(root, "broken.dll", "__declspec(dllimport) int other(void); "
          "__declspec(dllexport) int value(void) { return other(); }", "-shared", "missing.dll")
    build(root, "probe.exe", "__declspec(dllimport) int value(void); int main(void) { return value(); }",
          "ab.dll")
    image = (root / "probe.exe").read_bytes()
    if image.count(b"ab.dll") != 1:
        raise RuntimeError("expected a single import of ab.dll")
    build(root, "parent.dll", "__declspec(dllimport) int value(void); "
          "__declspec(dllexport) int imported(void) { return value(); }", "-shared", "ab.dll")
    build(root, "search.exe", """#include <windows.h>
        int main(void) {
            WCHAR path[MAX_PATH];
            if (!GetFullPathNameW(L"later", MAX_PATH, path, NULL) || !SetDllDirectoryW(path)) return 1;
            HMODULE parent = LoadLibraryW(L"parent.dll");
            if (!parent) return 2;
            int (*imported)(void) = (void *)GetProcAddress(parent, "imported");
            return imported ? imported() : 3;
        }""")

    for cp, name in [(932, "あ.dll"), (936, "中.dll"), (950, "字.dll")]:
        # Keep the authored probe's import descriptor and name length fixed.
        raw = name.encode(f"cp{cp}")
        original = raw.decode("latin1")
        build(root, "dynamic.exe", f"""#include <windows.h>
            int main(void) {{
                const WCHAR name[] = {{{raw[0]}, {raw[1]}, '.', 'd', 'l', 'l', 0}};
                return LoadLibraryW(name) ? 1 : 0;
            }}""")
        for case, expected in [("first", 22), ("broken", DLL_NOT_FOUND),
                               ("absent", DLL_NOT_FOUND), ("fallback", 11),
                               ("interpreter", 11), ("dynamic", 0), ("later", 22)]:
            work = root / f"{cp}-{case}"
            game = work / "game"
            game.mkdir(parents=True)
            exe = game / "probe.exe"
            if case == "later":
                # The original name later in Wine's path must beat the decoded
                # name in the application directory.
                (game / "later").mkdir()
                (game / "later" / original).write_bytes((root / "first.dll").read_bytes())
                parent = (root / "parent.dll").read_bytes()
                (game / "parent.dll").write_bytes(parent.replace(b"ab.dll", raw))
                exe.write_bytes((root / "search.exe").read_bytes())
            elif case == "dynamic":
                exe.write_bytes((root / "dynamic.exe").read_bytes())
            else:
                exe.write_bytes(image.replace(b"ab.dll", raw))
            if case != "absent":
                (game / name).write_bytes((root / "ab.dll").read_bytes())
            if case in ("first", "broken"):
                (game / original).write_bytes((root / f"{case}.dll").read_bytes())
            report = work / "report.json"
            result = subprocess.run([
                runner, exe, "--wine", dist, "--codepage", str(cp), "--headless",
                "--data-dir", work / "data", "--wine-prefix", work / "prefix",
                "--backend", "interpreter" if case == "interpreter" else "jit",
                "--seconds", "30", "--report", report,
            ], capture_output=True, timeout=45)
            data = json.loads(report.read_bytes()) if report.exists() else {}
            if data.get("stop_reason") != "guest_exit" or data.get("guest_exit_code") != expected:
                raise RuntimeError(f"{work.name}: expected {expected}, got {data.get('guest_exit_code')}, "
                                   f"{result.stderr.decode(errors='replace')}")
            print(f"{work.name} passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("runner", type=Path)
    parser.add_argument("dist", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as temporary:
        check(args.runner.resolve(), args.dist.resolve(), Path(temporary))
