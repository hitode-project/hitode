#!/usr/bin/env python3
"""Extract named ordinal aliases from official x86 Windows SDK import libraries.

Only IMPORT_OBJECT_HEADER records with IMPORT_ORDINAL are projected. The SDK
library SHA-256 is recorded; no implementation bytes or DLLs enter the output.
XInput 1.4 uses the SDK's xinput.lib rather than a DLL-stem library name.
"""
from __future__ import annotations
import argparse
import hashlib
import os
from pathlib import Path
import re
import struct


MACHINES = {"x86": 0x14c, "amd64": 0x8664}
DATA_ABI_DIR = Path(__file__).resolve().parents[2] / "data" / "abi"
DEFAULT_X86_OUTPUT = DATA_ABI_DIR / "import-ordinals.tsv"


def is_within(path: Path, directory: Path) -> bool:
    """True when `path` (resolving ancestor and leaf symlinks and filesystem identity) targets `directory`."""
    real_target = Path(os.path.realpath(path))
    real_protected = Path(os.path.realpath(directory))
    if real_protected.exists():
        for candidate in (real_target, *real_target.parents):
            if not candidate.exists():
                continue
            try:
                if os.path.samefile(candidate, real_protected):
                    return True
            except OSError:
                continue
    norm_target = os.path.normcase(str(real_target))
    norm_protected = os.path.normcase(str(real_protected))
    return norm_target == norm_protected or norm_target.startswith(norm_protected + os.sep)


def _iter_short_imports(data: bytes):
    if not data.startswith(b"!<arch>\n"):
        raise ValueError("not a COFF archive")
    offset = 8
    while offset < len(data):
        header = data[offset:offset + 60]
        if len(header) != 60 or header[58:60] != b"`\n":
            raise ValueError("invalid archive member")
        length = int(header[48:58].decode("ascii").strip())
        body = data[offset + 60:offset + 60 + length]
        if len(body) != length:
            raise ValueError("truncated archive member")
        offset += 60 + length + (length & 1)
        if len(body) < 20 or body[:4] != b"\0\0\xff\xff":
            continue
        version, machine, _, size, ordinal, flags = struct.unpack_from("<HHIIHH", body, 4)
        yield version, machine, size, ordinal, flags, body


def imports(data: bytes, arch: str = "x86"):
    if arch not in MACHINES:
        raise ValueError(f"unsupported architecture: {arch}")
    expected_machine = MACHINES[arch]
    for version, machine, size, ordinal, flags, body in _iter_short_imports(data):
        if version != 0 or machine != expected_machine or flags & 3 != 0 or (flags >> 2) & 7 != 0:
            continue
        payload = body[20:20 + size]
        if len(payload) != size:
            raise ValueError("truncated short import")
        symbol, module, _ = payload.split(b"\0", 2)
        symbol = symbol.decode("ascii")
        # i386 C symbols have a leading underscore and optional stdcall suffix;
        # AMD64 COFF symbols have no leading underscore or @N decoration.
        name = re.sub(r"@\d+$", "", symbol.removeprefix("_")) if arch == "x86" else symbol
        yield module.decode("ascii").lower(), ordinal, name


def generate(sdk: Path, modules: Path, arch: str = "x86") -> str:
    if arch not in MACHINES:
        raise ValueError(f"unsupported architecture: {arch}")
    if not sdk.is_dir():
        raise ValueError("SDK import library directory does not exist")
    expected_machine = MACHINES[arch]
    sources = []
    aliases = {}
    mismatched_machines = set()
    libraries = {"xinput1_4.dll": "xinput.lib"}
    selected = modules.read_text(encoding="utf-8").splitlines()
    for module in dict.fromkeys([*selected, *libraries]):
        if not module or module.startswith("#"):
            continue
        library = sdk / libraries.get(module, Path(module).stem + ".lib")
        if not library.exists():
            continue
        data = library.read_bytes()
        for version, machine, _, _, _, _ in _iter_short_imports(data):
            if version == 0 and machine != expected_machine:
                mismatched_machines.add(machine)
        entries = list(imports(data, arch=arch))
        if entries:
            sources.append(f"# {library.name} SHA256 {hashlib.sha256(data).hexdigest()}")
        for dll, ordinal, name in entries:
            key = (dll, ordinal)
            if key in aliases and aliases[key] != name:
                raise ValueError(f"conflicting ordinal: {key}")
            aliases[key] = name
    if not aliases:
        if mismatched_machines:
            seen = ", ".join(f"{machine:#x}" for machine in sorted(mismatched_machines))
            raise ValueError(f"no {arch} short imports found (saw incompatible COFF machines: {seen})")
        raise ValueError(f"no {arch} short imports found in {sdk}")
    header = [f"# Official Windows SDK {arch} short imports; dll\tordinal\texport", *sources]
    return "\n".join(header + [f"{dll}\t{ordinal}\t{name}" for (dll, ordinal), name in sorted(aliases.items())]) + "\n"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sdk-dir", type=Path, required=True)
    parser.add_argument("--arch", choices=tuple(MACHINES), default="x86")
    parser.add_argument("--modules", type=Path, default=Path("data/abi/modules.txt"))
    parser.add_argument("--output", type=Path, default=None)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args(argv)
    if args.arch == "x86":
        output_path = args.output or Path("data/abi/import-ordinals.tsv")
    else:
        if args.output is None:
            parser.error(f"--output is required for --arch {args.arch}")
        if is_within(args.output, DATA_ABI_DIR):
            parser.error(f"refusing to target pinned x86 directory data/abi with --arch {args.arch}")
        output_path = args.output
    output = generate(args.sdk_dir, args.modules, arch=args.arch)
    if args.check:
        if output_path.read_text(encoding="utf-8") != output:
            raise SystemExit("import ordinal projection differs")
    else:
        output_path.parent.mkdir(parents=True, exist_ok=True)
        output_path.write_text(output, encoding="utf-8", newline="\n")
    print(f"import ordinals: {sum(not row.startswith('#') for row in output.splitlines())}")


if __name__ == "__main__":
    main()
