#!/usr/bin/env python3
"""Compare Hitode AMD64 console exits with frozen native Windows process exits.

Native Windows sampled the authored PE fixtures once. Those SHA-256 values and
process exits are the oracle. Hitode on a supported host compares guest exits
with that frozen table. Matching interpreter and JIT results are not a Windows
match unless each equals the frozen native exit. This check does not require
Hitode to run on Windows.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from hashlib import sha256
import json
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from win64_compiler_probe import runner_command
from win64_import_probe import mingw_kernel32_available


ROOT = Path(__file__).resolve().parents[2]
TOOL_DIR = Path(__file__).resolve().parent
WINDOWS_BUILD = "Windows Server 2022 Datacenter build 20348"


@dataclass(frozen=True)
class Fixture:
    path: str
    sha256: str
    windows_exit: int | None
    interpreter: bool
    jit: bool
    companion: str | None = None


# Frozen from one native Windows x64 sample of the hashed Linux-built PEs.
# Process exits are the Windows values, including stack_frame 5741548.
FIXTURES = (
    Fixture(
        "abi/win64_integer_abi.exe",
        "e502a037105cb7cb6f2a78fa442324a2aab22b5e39568d994f85abc8b0e65489",
        0, True, True,
    ),
    Fixture(
        "abi/win64_integer_abi-mismatch.exe",
        "299b7817b83092dbfa427ca11622ff516c8df8ac60b961c43815a24b307e52ca",
        73, True, True,
    ),
    Fixture(
        "abi/win64_score_sum.exe",
        "2afea563fca8dcc19804798d766bbed4d107ce0a62a6c43ca0097c1e3245ad49",
        76, True, True,
    ),
    Fixture(
        "abi/win64_weighted_score.exe",
        "49368a6768f3e154f0ed57760fdaf33f1544a5afdcb4e1ca6269cdd91e25ed6f",
        18, True, True,
    ),
    Fixture(
        "abi/win64_clip_coordinates.exe",
        "5d3b05f1beafb0d7d8c796bed980294f3126b3611e3fde5b8f887017329b5c8e",
        13, True, True,
    ),
    Fixture(
        "abi/win64_jit_index.exe",
        "6bfdc859eda7886bd4b534ddc28a6ce97ebe0166b4d26b3b03ca8cae05bb3aa8",
        78, True, True,
    ),
    Fixture(
        "abi/win64_jit_add.exe",
        "415895033bb6637e61a2b1882baab30cecf92868c233b9974d70fbde7b8e758e",
        27, True, True,
    ),
    Fixture(
        "abi/win64_jit_packed.exe",
        "9dec02182669a6a74b73d0b54986bf20b146e5ca43a70db0c9f5ea283b522406",
        88, True, True,
    ),
    Fixture(
        "isa/win64_isa_flags.exe",
        "5f351044aaf1c1a2927b06bab26f0e955b2fce991d1d7c1124ad505921ef214e",
        1073749888, True, True,
    ),
    Fixture(
        "compiler/win64_score_sum.exe",
        "49d2ba04656887194793020d1533869a95ada2eb52fdb4c689e3630ab2cfa841",
        76, True, True,
    ),
    Fixture(
        "compiler/win64_weighted_score.exe",
        "53f6eda8009d85bf69ca3d62ade29e975c0474b81a16cfce6d2256698feacbf6",
        18, True, True,
    ),
    Fixture(
        "compiler/win64_clip_coordinates.exe",
        "231051289103fec4e1d80dedadc5f548a29c523ccc1ed3c0d38a0d82199785ed",
        13, True, True,
    ),
    Fixture(
        "compiler/win64_stack_frame.exe",
        "5664bda585de0c6c3c5881464a6999a8f14508c7266eb85f3a7c3a70566e87fd",
        5741548, True, True,
    ),
    Fixture(
        "compiler/win64_sse2_abi.exe",
        "526267522a7544b5e5aa0df30d544b709285ef411e6b2ff9c9eba78c239d6971",
        0, True, True,
    ),
    Fixture(
        "compiler/win64_adjust_rcx.exe",
        "829340fc4814cc0a1ad998fe1c5f8dbdaec3c515572e6d9e8e0821beb7db63f4",
        1, True, True,
    ),
    Fixture(
        "compiler/win64_adjust_rsp56.exe",
        "c341dd361718c951d3781383bc548404e1f6c2069a378cb404f640f9fa9e0468",
        56, True, True,
    ),
    Fixture(
        "compiler/win64_adjust_rsp136.exe",
        "b108ce8018008278318ed39fc5614cabb515dedb616df20e7e2154c13d91445c",
        136, True, True,
    ),
    Fixture(
        "imports/win64_imports.exe",
        "d060ff0415890618e3345b5c800086e3b62ffad3dc14fc71e6469723e20bfc15",
        47, True, True, companion="imports/hitodelink.dll",
    ),
    Fixture(
        "imports/hitodelink.dll",
        "bec51281740cbb2699c754bc379fb0f702ff2782e3899f276949875e39edc1db",
        None, False, False,
    ),
)
FIXTURE_BY_PATH = {item.path: item for item in FIXTURES}


def host_exit_code(windows_exit: int) -> int:
    return windows_exit & 0xFF


def digest(path: Path) -> str:
    return sha256(path.read_bytes()).hexdigest()


def verify_hashes(root: Path) -> None:
    missing = [item.path for item in FIXTURES if not (root / item.path).is_file()]
    if missing:
        raise SystemExit("missing fixtures: " + ", ".join(missing))
    for item in FIXTURES:
        observed = digest(root / item.path)
        if observed != item.sha256:
            raise SystemExit(
                f"{item.path} SHA-256 {observed} differs from the frozen fixture {item.sha256}"
            )


def windows_match(guest_exit: object, windows_exit: int) -> bool:
    return type(guest_exit) is int and guest_exit == windows_exit


def backend_ok(report: dict[str, object], host_exit: int, windows_exit: int) -> bool:
    return (
        report.get("stop_reason") == "guest_exit"
        and windows_match(report.get("guest_exit_code"), windows_exit)
        and host_exit == host_exit_code(windows_exit)
    )


def format_cell(report: dict[str, object], host_exit: int, windows_exit: int) -> str:
    verdict = "match" if backend_ok(report, host_exit, windows_exit) else "mismatch"
    return f"{report.get('guest_exit_code')} {verdict}"


def jit_observed(report: dict[str, object]) -> bool:
    """Evidence of some native work, not evidence of a fallback-free run."""
    native = report.get("native_instructions")
    total = report.get("instructions")
    return (report.get("backend") == "jit" and type(native) is int
            and type(total) is int and 0 < native <= total)


def judge_backend(
    name: str, backend: str, report: dict[str, object], host_exit: int, windows_exit: int,
) -> list[str]:
    errors = []
    stop = report.get("stop_reason")
    guest = report.get("guest_exit_code")
    if stop != "guest_exit" or not windows_match(guest, windows_exit):
        errors.append(
            f"{name}: {backend} guest exit {guest!r} stop {stop!r}, "
            f"expected frozen Windows exit {windows_exit}"
        )
    elif host_exit != host_exit_code(windows_exit):
        errors.append(
            f"{name}: {backend} host status {host_exit}, "
            f"expected {host_exit_code(windows_exit)} from Windows exit {windows_exit}"
        )
    return errors


def judge_pair(
    name: str,
    interpreter: dict[str, object],
    interpreter_host: int,
    jit: dict[str, object] | None,
    jit_host: int | None,
    windows_exit: int,
    *, require_jit: bool = False,
) -> list[str]:
    errors = judge_backend(name, "interpreter", interpreter, interpreter_host, windows_exit)
    if require_jit and (jit is None or not jit_observed(jit)):
        errors.append(f"{name}: native JIT execution not observed "
                      "(expected backend=jit and 0 < native_instructions <= instructions)")
    if jit is None:
        return errors
    errors.extend(judge_backend(name, "jit", jit, jit_host if jit_host is not None else -1, windows_exit))
    interp_exit = interpreter.get("guest_exit_code")
    jit_exit = jit.get("guest_exit_code")
    if (
        type(interp_exit) is int
        and interp_exit == jit_exit
        and not windows_match(interp_exit, windows_exit)
    ):
        errors.append(
            f"{name}: interpreter and JIT both exited {interp_exit}, "
            f"which is not the frozen Windows exit {windows_exit}"
        )
    return errors


def run_backend(
    runner: list[str], work: Path, exe: Path, backend: str,
) -> tuple[dict[str, object], int, str]:
    report_path = work / f"{backend}-report.json"
    process = subprocess.run(
        [
            *runner, "--headless", "--backend", backend,
            "--exe", str(exe), "--seconds", "5", "--report", str(report_path),
        ],
        cwd=work,
        capture_output=True,
        text=True,
        timeout=20,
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
    return report, process.returncode, diagnostic


def resolved(path: Path) -> Path:
    return path.expanduser().resolve()


def build_fixtures(output: Path) -> None:
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        raise SystemExit("rebuilding the frozen fixtures requires x86-64 Linux")
    if not mingw_kernel32_available():
        raise SystemExit("rebuilding the import fixture requires the MinGW-w64 kernel32 import library")
    output = resolved(output)
    output.mkdir(parents=True, exist_ok=True)
    abi = output / "abi"
    compiler = output / "compiler"
    imports = output / "imports"
    isa = output / "isa"
    for directory in (abi, compiler, imports, isa):
        directory.mkdir(parents=True, exist_ok=True)

    def run_tool(*command: str) -> None:
        subprocess.run(command, cwd=ROOT, check=True, timeout=60)

    python = sys.executable
    run_tool(python, str(TOOL_DIR / "win64_abi_probe.py"), "--output", str(abi / "win64_integer_abi.exe"))
    run_tool(
        python, str(TOOL_DIR / "win64_abi_probe.py"), "--mismatch",
        "--output", str(abi / "win64_integer_abi-mismatch.exe"),
    )
    for name in (
        "score_sum", "weighted_score", "clip_coordinates", "jit_index", "jit_add", "jit_packed",
    ):
        run_tool(
            python, str(TOOL_DIR / "win64_abi_probe.py"), "--calculation", name,
            "--output", str(abi / f"win64_{name}.exe"),
        )
    run_tool(python, str(TOOL_DIR / "win64_compiler_probe.py"), "--output-dir", str(compiler))
    run_tool(python, str(TOOL_DIR / "win64_import_probe.py"), "--output", str(imports))
    build_isa_flags(isa / "win64_isa_flags.exe")


def assemble_isa_flags(source: Path, work: Path) -> bytes:
    """Assemble one import-free ISA probe with the JIT fixture layout."""
    image_base = 0x140000000

    def run_tool(*command: str) -> None:
        subprocess.run(command, cwd=work, check=True, timeout=60)

    run_tool("as", "--64", str(source), "-o", "probe.o")
    run_tool("objcopy", "--only-section=.text", "-O", "pe-x86-64", "probe.o", "probe.obj")
    # GNU ld's default PE layout emits an empty import directory.
    (work / "index.ld").write_text(
        f"SECTIONS {{ .text {image_base + 0x1000:#x} : {{ *(.text) }} }}\n"
    )
    run_tool(
        "ld", "-m", "i386pep", "--subsystem", "console", "--strip-all",
        "--no-insert-timestamp", "--image-base", hex(image_base),
        "--entry", "entry", "-T", "index.ld", "probe.obj", "-o", "probe.exe",
    )
    return (work / "probe.exe").read_bytes()


def build_isa_flags(output: Path) -> None:
    """Assemble the import-free flag/shift/SIMD probe with the JIT fixture layout."""
    with tempfile.TemporaryDirectory(prefix="hitode-isa-") as tmp:
        output.write_bytes(
            assemble_isa_flags(TOOL_DIR / "win64_isa_flags.S", Path(tmp))
        )


def copy_for_run(root: Path, item: Fixture, work: Path) -> Path:
    source = root / item.path
    destination = work / Path(item.path).name
    shutil.copy2(source, destination)
    if item.companion is not None:
        companion = root / item.companion
        shutil.copy2(companion, work / Path(item.companion).name)
    return destination


def check_hitode(root: Path, runner: Path, require_jit: bool) -> list[str]:
    command = runner_command(runner)
    errors: list[str] = []
    print(
        f"{'fixture':<40} {'windows':>8} {'interpreter':<16} {'jit':<16}",
    )
    for item in FIXTURES:
        if item.windows_exit is None:
            print(f"{item.path:<40} {'dll':>8} {'companion':<16} {'companion':<16}")
            continue
        if not item.interpreter:
            print(
                f"{item.path:<40} {item.windows_exit:>8} "
                f"{'not executed':<16} {'not executed':<16}"
            )
            continue
        with tempfile.TemporaryDirectory(prefix="hitode-win64-oracle-") as tmp:
            work = Path(tmp)
            exe = copy_for_run(root, item, work)
            interpreter, interpreter_host, _ = run_backend(command, work, exe, "interpreter")
            jit = None
            jit_host = None
            if item.jit:
                jit, jit_host, diagnostic = run_backend(command, work, exe, "jit")
                if require_jit and "requires a supported aarch64 host" in diagnostic.lower():
                    errors.append(f"{item.path}: JIT host is unsupported")
            errors.extend(
                judge_pair(
                    item.path, interpreter, interpreter_host, jit, jit_host, item.windows_exit,
                    require_jit=require_jit and item.jit,
                )
            )
            interp_cell = format_cell(interpreter, interpreter_host, item.windows_exit)
            if jit is None:
                jit_cell = "not run"
            else:
                jit_cell = format_cell(jit, jit_host if jit_host is not None else -1, item.windows_exit)
                jit_cell += " (native observed)" if jit_observed(jit) else " (no native evidence)"
            print(f"{item.path:<40} {item.windows_exit:>8} {interp_cell:<16} {jit_cell:<16}")
    return errors


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--fixtures", type=Path,
        help="directory of transferred PE fixtures; hashes must match the frozen table",
    )
    parser.add_argument(
        "--build", action="store_true",
        help="rebuild fixtures with the authored probe builders, then require frozen hashes",
    )
    parser.add_argument("--adv-run", type=Path, help="compare this runner with the frozen Windows exits")
    parser.add_argument(
        "--require-jit", action="store_true",
        help="require native execution evidence for each JIT-enabled fixture; "
             "mixed JIT/interpreter runs qualify, not necessarily fully native",
    )
    parser.add_argument(
        "--output-dir", type=Path, default=Path("target/win64-windows-oracle"),
        help="directory for rebuilt fixtures",
    )
    args = parser.parse_args()
    if args.require_jit and args.adv_run is None:
        parser.error("--require-jit needs --adv-run")
    if args.fixtures is not None and args.build:
        parser.error("use either --fixtures or --build")
    if args.fixtures is not None:
        root = resolved(args.fixtures)
    else:
        output_dir = resolved(args.output_dir)
        if not args.build and not (output_dir / FIXTURES[0].path).is_file():
            args.build = True
        if args.build:
            build_fixtures(output_dir)
        root = output_dir
    verify_hashes(root)
    print(f"Frozen native Windows oracle: {WINDOWS_BUILD}")
    print(f"Verified {len(FIXTURES)} fixture hashes under {root}")
    if args.adv_run is None:
        print("Hitode guest comparison was not run")
        return
    errors = check_hitode(root, args.adv_run, args.require_jit)
    if errors:
        raise SystemExit("\n".join(errors))
    print("Hitode guest exits match the frozen native Windows process exits")


if __name__ == "__main__":
    main()
