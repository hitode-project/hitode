#!/usr/bin/env python3
"""Build and run independent Win64 startup contracts through the Wine64 CLI."""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile

CASES = ("system_tick", "multimedia_tick", "mutex", "semaphore", "timer", "atom",
         "thread", "virtual_commit")
PASS = 0x143
SOURCE = Path(__file__).with_suffix(".c")


def build(directory, cc):
    directory.mkdir(exist_ok=True, parents=True)
    for case in CASES:
        target = directory / f"{case}.exe"
        command = [cc, "-std=c11", "-Os", "-Wall", "-Wextra", "-Werror",
                   "-nostdlib", "-Wl,--entry,probe_entry", "-Wl,--no-insert-timestamp",
                   f"-DCHECK_{case.upper()}", str(SOURCE), "-o", str(target),
                   "-lkernel32"]
        if case == "multimedia_tick":
            command.append("-lwinmm")
        subprocess.run(command, check=True)
        print(f"{case} sha256={hashlib.sha256(target.read_bytes()).hexdigest()}")


def verdict(report, status):
    if not isinstance(report, dict):
        return "missing report"
    reason, code = report.get("stop_reason"), report.get("guest_exit_code")
    if reason != "guest_exit" or type(code) is not int or code != PASS:
        return f"stop={reason!r} guest_exit={code!r}"
    if report.get("personality") != "wine64":
        return "not a Wine64 session"
    if status != (PASS & 255):
        return f"unexpected host status {status}"
    return None


def run(directory, runner, wine):
    failures = 0
    for case in CASES:
        exe = directory / f"{case}.exe"
        if not exe.is_file():
            print(f"{case}: missing fixture {exe}")
            failures += 1
            continue
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            report = work / "report.json"
            command = [str(runner), "--headless", "--wine", str(wine), "--exe", str(exe),
                       "--seconds", "15", "--data-dir", str(work / "data"),
                       "--wine-prefix", str(work / "prefix"), "--report", str(report)]
            try:
                p = subprocess.run(command, cwd=work, timeout=25)
                error = verdict(json.loads(report.read_text()), p.returncode)
            except subprocess.TimeoutExpired:
                error = "host timeout; no guest success"
            except (OSError, ValueError) as e:
                error = str(e)
            print(f"{case} sha256={hashlib.sha256(exe.read_bytes()).hexdigest()}: "
                  f"{error or 'pass'}", flush=True)
            failures += error is not None
    return int(bool(failures))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    builder = commands.add_parser("build")
    builder.add_argument("directory", type=Path)
    builder.add_argument("--cc", default="x86_64-w64-mingw32-gcc")
    checker = commands.add_parser("run")
    checker.add_argument("directory", type=Path)
    checker.add_argument("--adv-run", required=True, type=Path)
    checker.add_argument("--wine", required=True, type=Path)
    args = parser.parse_args()
    if args.command == "build":
        build(args.directory.resolve(), args.cc)
        return 0
    return run(args.directory.resolve(), args.adv_run.resolve(), args.wine.resolve())


if __name__ == "__main__":
    raise SystemExit(main())
