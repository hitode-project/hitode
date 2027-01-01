#!/usr/bin/env python3
"""Check the generated graphics layouts against target-architecture sizeof and offsetof results."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess
from tempfile import TemporaryDirectory

DATA = Path(__file__).resolve().parents[2] / "data/abi"
COMPILERS = {
    "x86": "i686-w64-mingw32-gcc",
    "amd64": "x86_64-w64-mingw32-gcc",
}


def compile_probe(source, sdk, output, arch="x86"):
    manifest = json.loads((DATA / "sdk-source.json").read_text())
    metadata = manifest["graphics_layout_probe"]
    sdk_header = sdk / Path(metadata["header"]).name
    raw = sdk_header.read_bytes()
    if hashlib.sha256(raw).hexdigest() != metadata["sha256"]:
        raise SystemExit("SDK d3d11.h hash mismatch")
    # MinGW 14 supplies the other records and the shared resource tier enum.
    name = "D3D11_FEATURE_DATA_DISPLAYABLE"
    typedef = re.search(rf"typedef struct {name}\s*\{{[^}}]*\}}\s*{name}\s*;", raw.decode())[0]
    with TemporaryDirectory() as directory:
        headers = Path(directory)
        (headers / "gfx-layout-sdk.h").write_text(typedef + "\n")
        # Use the pinned legacy SDK headers. Modern dependencies come from MinGW.
        for path, expected in manifest["direct3d7"]["headers"].items():
            name = Path(path).name
            data = (sdk / name).read_bytes()
            if hashlib.sha256(data).hexdigest() != expected:
                raise SystemExit(f"SDK header hash mismatch: {name}")
            (headers / name).write_bytes(data)
        subprocess.run([COMPILERS[arch], "-I", headers, source, "-o", output], check=True)


def check(path, structs_path=DATA / "structs.rs", arch="x86"):
    if arch not in COMPILERS:
        raise SystemExit(f"Unsupported architecture: {arch}")
    structs_text = structs_path.read_text(encoding="utf-8")
    first_struct_line = structs_text.splitlines()[0] if structs_text.splitlines() else ""
    if f", {arch} " not in first_struct_line:
        raise SystemExit(
            f"Structs header in {structs_path} does not match --arch {arch}: {first_struct_line!r}"
        )
    parts = structs_text.split("// Graphics records.\n")
    if len(parts) < 2:
        raise SystemExit(f"Missing graphics records section in {structs_path}")
    source = parts[1]
    expected = {
        (name, kind): int(value)
        for kind, name, value in re.findall(r"(size|align)_of::<(\w+)>\(\) == (\d+)", source)
    }
    expected.update({
        (name, field): int(value)
        for name, field, value in re.findall(r"offset_of!\((\w+), (\S+)\) == (\d+)", source)
    })
    rows = path.read_text(encoding="utf-8").splitlines()
    headers = [row for row in rows if row.startswith("#")]
    if not any(row.startswith(f"# {arch} ") or row.strip() == f"# arch: {arch}" for row in headers):
        raise SystemExit(
            f"Layout results in {path} do not declare '# {arch} ' or '# arch: {arch}' header"
        )
    measured = {}
    for row in rows:
        if row.startswith("#") or not row:
            continue
        name, field, value = row.split("\t")
        measured[name, field] = int(value)
    if not expected or not measured:
        raise SystemExit(
            f"Empty graphics layout comparison for {arch} (structs={len(expected)}, measured={len(measured)})"
        )
    if expected != measured:
        for name, field in sorted(expected.keys() | measured.keys()):
            generated = expected.get((name, field))
            native = measured.get((name, field))
            if generated != native:
                print(f"{name}.{field}: Rust={generated}, {arch} Windows={native}")
        raise SystemExit("Graphics layout mismatch")
    count = sum(field == "size" for _, field in measured)
    if count == 0:
        raise SystemExit(f"No {arch} record sizes found in {path}")
    print(f"Verified {count} {arch} records ({len(expected)} sizes, alignments and offsets).")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("results", nargs="?", type=Path, default=None)
    parser.add_argument("--arch", choices=tuple(COMPILERS), default="x86")
    parser.add_argument("--structs", type=Path, default=None)
    parser.add_argument("--compile", nargs=3, type=Path, metavar=("SOURCE", "SDK_UM", "EXE"))
    args = parser.parse_args(argv)
    if args.compile:
        compile_probe(*args.compile, arch=args.arch)
    else:
        if args.arch == "x86":
            results = args.results or (DATA / "gfx-layout.tsv")
            structs = args.structs or (DATA / "structs.rs")
        else:
            if args.results is None or args.structs is None:
                parser.error(
                    f"--arch {args.arch} requires explicit layout results path and --structs"
                )
            results = args.results
            structs = args.structs
        check(results, structs_path=structs, arch=args.arch)


if __name__ == "__main__":
    main()
