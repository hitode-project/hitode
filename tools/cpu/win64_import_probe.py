#!/usr/bin/env python3
"""Build the authored AMD64 EXE+DLL fixture and run its native ABI oracle."""

import argparse
from hashlib import sha256
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[2]
SOURCES = ROOT / "crates/adv-runtime/tests/probe"
ASM = SOURCES / "win64_imports.S"
EXPORTS = SOURCES / "win64_imports.def"
ORACLE = Path(__file__).resolve().with_name("win64_import_native.c")
CROSS = "x86_64-w64-mingw32-"
BASE = "0x140000000"
DLL = "hitodelink.dll"
EXE = "win64_imports.exe"
KERNEL32_IMPORT_LIB = Path("/usr/x86_64-w64-mingw32/lib/libkernel32.a")


def mingw_kernel32_available() -> bool:
    """Whether the MinGW-w64 kernel32 import library is present for the PE link."""
    if KERNEL32_IMPORT_LIB.is_file():
        return True
    gcc = shutil.which(CROSS + "gcc")
    if gcc is None:
        return False
    printed = subprocess.run(
        [gcc, "-print-file-name=libkernel32.a"],
        stdout=subprocess.PIPE, text=True, timeout=5, check=False,
    )
    return Path(printed.stdout.strip()).is_file()


def prepare(work: Path) -> None:
    def run(*command: str) -> str:
        result = subprocess.run(
            command, cwd=work, env={**os.environ, "LC_ALL": "C"},
            stdout=subprocess.PIPE, text=True, check=True, timeout=20,
        )
        return result.stdout

    run("as", "--64", str(ASM), "-o", "native.o")
    run("cc", "-O2", "-Wall", "-Wextra", "-Werror", str(ORACLE), "native.o", "-o", "oracle")
    run("./oracle")
    run(CROSS + "as", "--defsym", "PE_DLL=1", str(ASM), "-o", "linked.obj")
    run(
        CROSS + "ld", "--dll", "--entry", "0", "--strip-all", "--no-insert-timestamp",
        "--image-base", BASE, "--out-implib", "linked.a", "linked.obj", str(EXPORTS),
        "-o", DLL,
    )
    run(CROSS + "as", "--defsym", "PE_ENTRY=1", str(ASM), "-o", "entry.obj")
    run(
        CROSS + "ld", "--subsystem", "console", "--strip-all", "--no-insert-timestamp",
        "--image-base", BASE, "--entry", "hitode_win64_link_entry", "entry.obj",
        "linked.a", "-lkernel32", "-o", EXE,
    )
    imports = run("objdump", "-p", EXE)
    exports = run("objdump", "-p", DLL)
    text = run("objdump", "-d", EXE)
    if not all(re.search(r"ImageBase\s+0*140000000\b", pe) for pe in (imports, exports)):
        raise SystemExit("the two AMD64 images must overlap at their preferred base")
    if not re.search(r"AddressOfEntryPoint\s+0+\b", exports) or "DIR64" not in exports:
        raise SystemExit("the DLL must have no initializer and contain a real base fixup")
    # GNU objdump 2.42 prints one <none> on an ordinal import; older dumps print two.
    if imports.count(f"DLL Name: {DLL}") != 1 or not re.search(
        r"\b0*7\s+<none>(?:\s+<none>)?", imports,
    ) or "hitode_by_name" not in imports:
        raise SystemExit("expected one app-local DLL with name and ordinal imports")
    if "DLL Name: KERNEL32.dll" not in imports or "ExitProcess" not in imports:
        raise SystemExit("expected a kernel32 ExitProcess import")
    if "hitode_by_ordinal" in exports or len(re.findall(r"\bcall\s+\*.+\(%rip\)", text)) != 3:
        raise SystemExit("expected an unnamed ordinal and three real IAT calls")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=Path("target/win64-imports"))
    args = parser.parse_args()
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        parser.error("the native oracle requires x86-64 Linux")
    if not mingw_kernel32_available():
        parser.error("the import fixture requires the MinGW-w64 kernel32 import library")
    with tempfile.TemporaryDirectory(prefix="hitode-imports-") as tmp:
        work = Path(tmp)
        prepare(work)
        args.output.mkdir(parents=True, exist_ok=True)
        for name in (EXE, DLL):
            image = (work / name).read_bytes()
            path = args.output / name
            path.write_bytes(image)
            print(f"{sha256(image).hexdigest()}  {path}")
    print("Native integer result 0x123456700000002f; expected Win64 guest exit 47")


if __name__ == "__main__":
    main()
