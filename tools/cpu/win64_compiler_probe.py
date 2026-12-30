#!/usr/bin/env python3
"""Build Clang-generated AMD64 console probes and compare interpreter with JIT."""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from hashlib import sha256
import json
from pathlib import Path
import platform
import shutil
import struct
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[2]
TOOL_DIR = Path(__file__).resolve().parent
CALCULATION_ORACLE = TOOL_DIR / "win64_calculation_native.c"
IMAGE_BASE = 0x140000000
CLANG_COMMON = (
    "-ffreestanding",
    "-fno-stack-protector",
    "-fno-asynchronous-unwind-tables",
    "-fno-inline",
    "-Wno-unknown-attributes",
)
CALC_FLAGS = ("-O2", "-fno-ident", *CLANG_COMMON)
FRAME_FLAGS = ("-O1", "-fno-omit-frame-pointer", *CLANG_COMMON)


@dataclass(frozen=True)
class Case:
    name: str
    source: Path
    entry: str
    expected: int
    kind: str
    flags: tuple[str, ...] = ()
    oracle: str = "calculation"
    jit_baseline: str = "unsupported"


CASES = (
    Case(
        "score_sum", TOOL_DIR / "win64_score_sum.c", "entry", 76, "c", CALC_FLAGS,
        jit_baseline="pass",
    ),
    Case(
        "weighted_score", TOOL_DIR / "win64_weighted_score.c", "entry", 18, "c", CALC_FLAGS,
        jit_baseline="pass",
    ),
    Case(
        "clip_coordinates", TOOL_DIR / "win64_clip_coordinates.c", "entry", 13, "c", CALC_FLAGS,
        jit_baseline="pass",
    ),
    Case(
        "stack_frame", TOOL_DIR / "win64_stack_frame.c", "hitode_win64_stack_frame",
        5741548, "c", FRAME_FLAGS, "stack", jit_baseline="pass",
    ),
    Case(
        "sse2_abi", TOOL_DIR / "win64_sse2_abi.c", "hitode_win64_sse2",
        0, "c", FRAME_FLAGS, "sse2", jit_baseline="pass",
    ),
    Case("adjust_rcx", TOOL_DIR / "win64_adjust_rcx.S", "entry", 1, "asm", jit_baseline="pass"),
    Case("adjust_rsp56", TOOL_DIR / "win64_adjust_rsp56.S", "entry", 56, "asm", jit_baseline="pass"),
    Case(
        "adjust_rsp136", TOOL_DIR / "win64_adjust_rsp136.S", "entry", 136, "asm",
        jit_baseline="pass",
    ),
)
CASE_BY_NAME = {case.name: case for case in CASES}


def fixture_layout(probe: bytes) -> tuple[int, int]:
    try:
        pe, = struct.unpack_from("<I", probe, 0x3C)
        optional = pe + 24
        entry, = struct.unpack_from("<I", probe, optional + 16)
        magic, = struct.unpack_from("<H", probe, optional)
        image_base, = struct.unpack_from("<Q", probe, optional + 24)
    except struct.error:
        raise SystemExit("truncated AMD64 fixture") from None
    if (not probe.startswith(b"MZ") or probe[pe:pe + 6] != b"PE\0\0\x64\x86"
            or magic != 0x20B or image_base != IMAGE_BASE):
        raise SystemExit("expected an AMD64 PE32+ fixture at the expected image base")
    return optional, entry


def require_tools() -> None:
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        raise SystemExit("building the compiler probes requires x86-64 Linux")
    missing = [name for name in ("clang", "as", "ld", "objcopy") if not shutil.which(name)]
    if missing:
        raise SystemExit("missing tools: " + ", ".join(missing))
    if "i386pep" not in subprocess.check_output(["ld", "-V"], text=True):
        raise SystemExit("linker lacks i386pep")


def run(command: list[str], work: Path, timeout: int = 60) -> None:
    subprocess.run(command, cwd=work, check=True, timeout=timeout)


def link_pe(work: Path, obj: Path, entry: str) -> bytes:
    (work / "layout.ld").write_text(
        f"SECTIONS {{ .text {IMAGE_BASE + 0x1000:#x} : {{ *(.text) }} }}\n"
    )
    run(["objcopy", "--only-section=.text", "-O", "pe-x86-64", str(obj), "probe.obj"], work)
    run(
        [
            "ld", "-m", "i386pep", "--subsystem", "console", "--strip-all",
            "--no-insert-timestamp", "--image-base", hex(IMAGE_BASE),
            "--entry", entry, "-T", "layout.ld", "probe.obj", "-o", "probe.exe",
        ],
        work,
    )
    probe = (work / "probe.exe").read_bytes()
    optional, entry_rva = fixture_layout(probe)
    if entry_rva != 0x1000 or any(probe[optional + 112:optional + 240]):
        raise SystemExit("expected an import-free AMD64 PE32+ with entry at the code base")
    return probe


def native_oracle(case: Case, work: Path) -> None:
    obj = work / "native.o"
    if case.kind == "asm":
        run(["as", "--64", str(case.source), "-o", str(obj)], work)
        run(
            [
                "clang", f"-DWIN64_EXPECTED={case.expected}",
                str(CALCULATION_ORACLE), str(obj), "-o", "oracle",
            ],
            work,
        )
    elif case.oracle == "calculation":
        run(["clang", "-c", *case.flags, str(case.source), "-o", str(obj)], work)
        run(
            [
                "clang", f"-DWIN64_EXPECTED={case.expected}",
                str(CALCULATION_ORACLE), str(obj), "-o", "oracle",
            ],
            work,
        )
    else:
        run(["clang", "-c", *case.flags, str(case.source), "-o", str(obj)], work)
        run(
            ["clang", "-DHITODE_NATIVE_ORACLE", str(case.source), str(obj), "-o", "oracle"],
            work,
        )
    run(["./oracle"], work, timeout=5)


def build_case(case: Case, work: Path, output_dir: Path) -> tuple[bytes, str]:
    native_oracle(case, work)
    obj = work / "guest.o"
    if case.kind == "asm":
        run(["as", "--64", str(case.source), "-o", str(obj)], work)
    else:
        run(
            ["clang", "--target=x86_64-pc-windows-msvc", "-c", *case.flags,
             str(case.source), "-o", str(obj)],
            work,
        )
    probe = link_pe(work, obj, case.entry)
    digest = sha256(probe).hexdigest()
    destination = output_dir / f"win64_{case.name}.exe"
    destination.write_bytes(probe)
    return probe, digest


def elf_machine(path: Path) -> int | None:
    try:
        data = path.read_bytes()[:20]
    except OSError:
        return None
    if data[:4] != b"\x7fELF" or len(data) < 20:
        return None
    return struct.unpack_from("<H", data, 18)[0]


def runner_command(runner: Path) -> list[str]:
    machine = elf_machine(runner)
    host = platform.machine()
    if machine == 183 and host != "aarch64":
        qemu = shutil.which("qemu-aarch64-static") or shutil.which("qemu-aarch64")
        if qemu is None:
            raise SystemExit("AArch64 runner needs qemu-aarch64 on this host")
        command = [qemu]
        sysroot = Path("/usr/aarch64-linux-gnu")
        if sysroot.is_dir():
            command.extend(["-L", str(sysroot)])
        command.append(str(runner.resolve(strict=True)))
        return command
    return [str(runner.resolve(strict=True))]


def host_exit_code(guest_exit: int) -> int:
    return guest_exit & 0xFF


def interpret_run(
    report: dict[str, object], host_exit: int, diagnostic: str, expected: int,
) -> dict[str, object]:
    status = report.get("guest_exit_code")
    stop = report.get("stop_reason")
    result = {
        "exit": status if type(status) is int else None,
        "host_exit": host_exit,
        "stop_reason": stop,
    }
    # The host status is the low eight bits of the guest code.
    if stop == "guest_exit" and type(status) is int:
        if host_exit != host_exit_code(status):
            result["outcome"] = "host_mismatch"
        elif status == expected:
            result["outcome"] = "pass"
        else:
            result["outcome"] = "mismatch"
        return result
    if stop == "unsupported_instruction":
        result["outcome"] = "unsupported"
        result["stderr"] = diagnostic.strip()
        return result
    if "requires a supported aarch64 host" in diagnostic.lower():
        result["outcome"] = "host_unsupported"
        result["stderr"] = diagnostic.strip()
        return result
    if isinstance(stop, str) and stop:
        result["outcome"] = stop
        result["stderr"] = diagnostic.strip()
        return result
    result["outcome"] = "failed"
    result["stderr"] = diagnostic.strip()
    return result


def run_guest(
    runner: list[str], work: Path, backend: str, expected: int,
) -> dict[str, object]:
    report_path = work / f"{backend}-report.json"
    process = subprocess.run(
        [
            *runner, "--headless", "--backend", backend,
            "--exe", str(work / "probe.exe"), "--seconds", "3", "--report", str(report_path),
        ],
        cwd=work,
        capture_output=True,
        text=True,
        timeout=15,
    )
    report: dict[str, object] = {}
    if report_path.exists():
        try:
            loaded = json.loads(report_path.read_text(encoding="utf-8"))
        except (OSError, UnicodeError, ValueError):
            loaded = {}
        if isinstance(loaded, dict):
            report = loaded
    diagnostic = (process.stderr or "") + (process.stdout or "")
    return interpret_run(report, process.returncode, diagnostic, expected)


def write_results(path: Path, cases: list[dict[str, object]], complete: bool) -> None:
    path.write_text(json.dumps({"complete": complete, "cases": cases}, indent=2) + "\n")


def judge_row(case: Case, interpreter: dict[str, object], jit: dict[str, object] | None) -> list[str]:
    errors = []
    if interpreter["outcome"] != "pass" or interpreter["exit"] != case.expected:
        errors.append(
            f"{case.name}: interpreter was {interpreter['outcome']} "
            f"exit {interpreter['exit']!r}, expected {case.expected}"
        )
    if jit is None:
        return errors
    if jit["outcome"] == "host_unsupported":
        return errors
    if case.jit_baseline == "pass":
        if jit["outcome"] != "pass" or jit["exit"] != case.expected:
            errors.append(
                f"{case.name}: JIT was {jit['outcome']} exit {jit['exit']!r}, "
                f"expected {case.expected}"
            )
        elif interpreter.get("exit") != jit.get("exit"):
            errors.append(f"{case.name}: interpreter and JIT exits differ")
    elif jit["outcome"] == "pass":
        if jit["exit"] != interpreter.get("exit"):
            errors.append(
                f"{case.name}: JIT passed with exit {jit['exit']!r}, "
                f"interpreter {interpreter.get('exit')!r}"
            )
        else:
            errors.append(
                f"{case.name}: JIT now matches the interpreter; update the recorded baseline"
            )
    elif jit["outcome"] != "unsupported":
        errors.append(
            f"{case.name}: JIT was {jit['outcome']}, expected unsupported baseline"
        )
    return errors


def format_cell(result: dict[str, object] | None, expected: int) -> str:
    if result is None:
        return "not run"
    if result["outcome"] == "pass":
        return f"{result['exit']} pass"
    if result["outcome"] == "mismatch":
        return f"{result['exit']} mismatch"
    return str(result["outcome"])


def print_table(rows: list[tuple[Case, dict[str, object], dict[str, object] | None]]) -> None:
    print(f"{'case':<18} {'expected':>8} {'interpreter':<16} {'jit':<16}")
    for case, interpreter, jit in rows:
        print(
            f"{case.name:<18} {case.expected:>8} "
            f"{format_cell(interpreter, case.expected):<16} "
            f"{format_cell(jit, case.expected):<16}"
        )


def selected_cases(name: str | None) -> tuple[Case, ...]:
    if name is None:
        return CASES
    try:
        return (CASE_BY_NAME[name],)
    except KeyError:
        raise SystemExit(f"unknown case {name}") from None


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--case", choices=CASE_BY_NAME, help="build and run one probe")
    parser.add_argument("--adv-run", type=Path, help="compare interpreter and JIT with this runner")
    parser.add_argument(
        "--require-jit", action="store_true",
        help="fail when the runner cannot execute the AMD64 JIT console",
    )
    parser.add_argument(
        "--output-dir", type=Path, default=Path("target/win64-compiler-probes"),
        help="directory for generated PE files and the result table",
    )
    args = parser.parse_args()
    if args.require_jit and args.adv_run is None:
        parser.error("--require-jit needs --adv-run")
    require_tools()
    output_dir = args.output_dir
    output_dir.mkdir(parents=True, exist_ok=True)
    results_path = output_dir / "results.json"
    write_results(results_path, [], False)
    runner = runner_command(args.adv_run) if args.adv_run is not None else None
    rows = []
    errors: list[str] = []
    recorded: list[dict[str, object]] = []
    try:
        for case in selected_cases(args.case):
            with tempfile.TemporaryDirectory(prefix="hitode-compiler-") as tmp:
                work = Path(tmp)
                probe, digest = build_case(case, work, output_dir)
                (work / "probe.exe").write_bytes(probe)
                print(
                    f"Native {case.name} returned {case.expected}; PE SHA-256 {digest}",
                    flush=True,
                )
                interpreter: dict[str, object] = {"outcome": "not_run", "exit": None}
                jit = None
                if runner is not None:
                    interpreter = run_guest(runner, work, "interpreter", case.expected)
                    jit = run_guest(runner, work, "jit", case.expected)
                    if args.require_jit and jit["outcome"] == "host_unsupported":
                        errors.append(f"{case.name}: JIT host is unsupported")
                    errors.extend(judge_row(case, interpreter, jit))
                rows.append((case, interpreter, jit))
                recorded.append({
                    "case": case.name,
                    "expected": case.expected,
                    "sha256": digest,
                    "interpreter": interpreter,
                    "jit": jit,
                })
                write_results(results_path, recorded, False)
    except subprocess.TimeoutExpired as error:
        write_results(results_path, recorded, False)
        raise SystemExit(f"compiler probe timed out: {error}") from None
    print_table(rows)
    write_results(results_path, recorded, True)
    if errors:
        raise SystemExit("\n".join(errors))


if __name__ == "__main__":
    main()
