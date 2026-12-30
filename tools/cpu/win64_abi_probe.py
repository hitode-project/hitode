#!/usr/bin/env python3
"""Build a checked AMD64 probe, or compare a recorded result for an authored calculation."""

import argparse
from hashlib import sha256
import json
from pathlib import Path
import platform
import struct
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[2]
SOURCES = ROOT / "crates/adv-runtime/tests/probe"
ASSEMBLY = SOURCES / "win64_integer_abi.S"
ORACLE = Path(__file__).resolve().with_name("win64_abi_native.c")
CALCULATION_ORACLE = ORACLE.with_name("win64_calculation_native.c")
CALCULATIONS = {
    "score_sum": 76, "weighted_score": 18, "clip_coordinates": 13, "jit_index": 0x10000004e,
    "jit_add": 0x10000001b, "jit_packed": 0x100000058,
}
JIT_COUNTS = {
    "jit_index": (4, 3),
    "jit_add": (4, 3),
    "jit_packed": (14, 13),
}
IMAGE_BASE = 0x140000000


def fixture_layout(probe: bytes) -> tuple[int, int, int]:
    """Return the PE optional-header offset, entry RVA and code RVA of our fixture."""
    try:
        pe, = struct.unpack_from("<I", probe, 0x3C)
        optional = pe + 24
        entry, code_base = struct.unpack_from("<II", probe, optional + 16)
        magic, = struct.unpack_from("<H", probe, optional)
        image_base, = struct.unpack_from("<Q", probe, optional + 24)
    except struct.error:
        raise SystemExit("truncated AMD64 fixture") from None
    if (not probe.startswith(b"MZ") or probe[pe:pe + 6] != b"PE\0\0\x64\x86"
            or magic != 0x20B or image_base != IMAGE_BASE):
        raise SystemExit("expected an AMD64 PE32+ fixture at the expected image base")
    return optional, entry, code_base


def verify_guest(
    runner: Path, work: Path, entry: int, status: int, *, jit_counts: tuple[int, int] | None = None,
) -> None:
    backend = "jit" if jit_counts is not None else "interpreter"
    report_path = work / "guest-report.json"
    process = subprocess.run(
        [
            str(runner.resolve(strict=True)), "--headless", "--backend", backend,
            "--exe", str(work / "probe.exe"), "--seconds", "3", "--report", str(report_path),
        ],
        cwd=work,
        capture_output=True,
        text=True,
        timeout=10,
    )
    if process.returncode != status:
        raise SystemExit(
            f"adv-run exited {process.returncode}, expected {status}: {process.stderr.strip()}"
        )
    check_report(report_path, entry, status, jit_counts=jit_counts)


def check_report(
    path: Path, entry: int, status: int, *, jit_counts: tuple[int, int] | None = None,
) -> None:
    try:
        report = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeError, ValueError) as error:
        raise SystemExit(f"cannot read adv-run report: {error}") from None
    if not isinstance(report, dict):
        raise SystemExit("adv-run report must be a JSON object")
    backend = "jit" if jit_counts is not None else "interpreter"
    expected_report = {
        "backend": backend,
        "guest_arch": "amd64",
        "stop_reason": "guest_exit",
        "guest_exit_code": status,
        "guest_entry": entry,
    }
    if jit_counts is not None:
        expected_report.update(instructions=jit_counts[0], native_instructions=jit_counts[1])
    for key, expected in expected_report.items():
        observed = report.get(key)
        if type(observed) is not type(expected) or observed != expected:
            raise SystemExit(f"adv-run guest report: {key} was {observed!r}, expected {expected!r}")
    instructions = report.get("instructions")
    if type(instructions) is not int or instructions <= 0:
        raise SystemExit("adv-run did not report retired guest instructions")
    native = f" ({jit_counts[1]} native)" if jit_counts is not None else ""
    print(f"adv-run report matches guest exit {status} after {instructions} instructions{native} at {entry:#x}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, help="override the default path in target/")
    probe = parser.add_mutually_exclusive_group()
    probe.add_argument(
        "--mismatch", action="store_true", help="build the fixture that exits 73"
    )
    probe.add_argument(
        "--calculation", choices=CALCULATIONS, help="build a single freestanding calculation instead"
    )
    parser.add_argument(
        "--adv-run", type=Path, help="also verify the guest with this adv-run executable"
    )
    parser.add_argument(
        "--check-result", nargs=4, metavar=("PE", "BUILD_SHA256", "REPORT", "HOST_EXIT"),
        help="check a transferred calculation fixture and its recorded result without running any code",
    )
    args = parser.parse_args()
    calculation = args.calculation
    jit_counts = JIT_COUNTS.get(calculation)
    jit_calculation = jit_counts is not None
    native_result = CALCULATIONS[calculation] if calculation else (73 if args.mismatch else 0)
    status = native_result & 0xffffffff
    if args.check_result is not None:
        if not calculation or args.output is not None or args.adv_run is not None:
            parser.error("--check-result needs --calculation and does not build or run a fixture")
        fixture, digest, report, host_exit = args.check_result
        try:
            probe = Path(fixture).read_bytes()
            code = int(host_exit)
        except (OSError, ValueError) as error:
            parser.error(str(error))
        if sha256(probe).hexdigest() != digest.lower():
            raise SystemExit("fixture SHA-256 differs from the build")
        _, entry, _ = fixture_layout(probe)
        if code != status:
            raise SystemExit(f"adv-run exited {code}, expected {status}")
        check_report(Path(report), IMAGE_BASE + entry, status, jit_counts=jit_counts)
        return
    output = args.output or Path("target") / f"win64_{calculation or 'integer_abi'}.exe"
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        parser.error("the native oracle requires x86-64 Linux")

    with tempfile.TemporaryDirectory(prefix="hitode-abi-") as tmp:
        work = Path(tmp)

        def run(*command: str, timeout: int = 60) -> None:
            subprocess.run(command, cwd=work, check=True, timeout=timeout)

        if calculation:
            if jit_calculation:
                run("as", "--64", str(ORACLE.with_name(f"win64_{calculation}.S")), "-o", "probe.o")
            else:
                run(
                    "gcc", "-c", "-O2", "-ffreestanding", "-fno-asynchronous-unwind-tables",
                    "-fno-stack-protector", "-fno-ident",
                    str(ORACLE.with_name(f"win64_{calculation}.c")), "-o", "probe.o",
                )
            wide = ("-DWIN64_WIDE_RESULT=1",) if jit_calculation else ()
            run(
                "gcc", f"-DWIN64_EXPECTED={native_result}", *wide,
                str(CALCULATION_ORACLE), "probe.o", "-o", "oracle",
            )
            entry_symbol, sections = "entry", ("--only-section=.text",)
        else:
            define = ("--defsym", "ABI_RESULT_MISMATCH=1") if args.mismatch else ()
            run("as", "--64", *define, str(ASSEMBLY), "-o", "probe.o")
            run(
                "cc", "-O2", "-Wall", "-Wextra", "-Werror", f"-DABI_EXPECTED_STATUS={status}",
                str(ORACLE), "probe.o", "-o", "oracle",
            )
            entry_symbol, sections = "hitode_win64_abi_entry", ()
        run("./oracle", timeout=5)
        run("objcopy", "-O", "binary", "-j", ".text", "probe.o", "native.text")
        run("objcopy", *sections, "-O", "pe-x86-64", "probe.o", "probe.obj")
        layout = ()
        if jit_calculation:
            # GNU ld's default PE layout emits an empty import directory.
            # This authored fixture needs only its own executable section.
            (work / "index.ld").write_text(
                f"SECTIONS {{ .text {IMAGE_BASE + 0x1000:#x} : {{ *(.text) }} }}\n"
            )
            layout = ("-T", "index.ld")
        run(
            "ld", "-m", "i386pep", "--subsystem", "console", "--strip-all",
            "--no-insert-timestamp", "--image-base", hex(IMAGE_BASE),
            "--entry", entry_symbol, *layout, "probe.obj", "-o", "probe.exe",
        )
        run("objcopy", "-O", "binary", "-j", ".text", "probe.exe", "guest.text")
        code = (work / "native.text").read_bytes()
        if not code or not (work / "guest.text").read_bytes().startswith(code):
            raise SystemExit("PE code differs from the native oracle")

        probe = (work / "probe.exe").read_bytes()
        optional, entry, code_base = fixture_layout(probe)
        if (
            not code_base <= entry < code_base + len(code)
            or ((not calculation or jit_calculation) and entry != code_base)
            or (jit_calculation and any(probe[optional + 112:optional + 240]))
        ):
            raise SystemExit("expected an AMD64 PE32+ with entry in verified code")
        if calculation:
            result = f"{native_result:#x}" if jit_calculation else str(native_result)
            print(f"Native {calculation} returned {result}; PE SHA-256 {sha256(probe).hexdigest()}", flush=True)
        if args.adv_run is not None:
            verify_guest(args.adv_run, work, IMAGE_BASE + entry, status, jit_counts=jit_counts)

    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_bytes(probe)
    print(f"Wrote {output}: {len(code)} verified bytes, expected guest exit {status}")


if __name__ == "__main__":
    main()
