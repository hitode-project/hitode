#!/usr/bin/env python3
"""Run the native display path's GPU test suites on this machine or a phone.

  python3 tools/gpu_test.py host [FILTER ...]      # macOS Metal, or Linux with VK_ICD_FILENAMES
  python3 tools/gpu_test.py android [FILTER ...]   # the adb device (ANDROID_SERIAL picks one)

Every suite is built with its features and run with ADV_GPU_REQUIRE_BACKEND=1,
so a missing GPU fails instead of skipping. FILTERs go to every test binary, and
so does what follows `--`, such as `-- --skip d3d11 --nocapture`.
--suite PACKAGE:TARGET runs one binary of any workspace package and repeats;
adv-cpu-a64:adv_cpu_a64 is the CPU suite. Each binary's output is kept in
target/gpu-test/<suite>.log; the console shows its failures.
Android needs ANDROID_NDK_HOME; CARGO_TARGET_DIR is honored as usual.
"""
import argparse
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys

from env import android_api, ndk_toolchain

# (package, features, test targets): the GPU suites of the native display path.
SUITES = [
    ("adv-gpu", [], ["--lib", "--test", "conformance"]),
    ("adv-display", [], ["--lib", "--test", "upscale", "--test", "video"]),
    ("adv-device", ["gpu", "test-support"], ["--lib", "--test", "surfaces", "--test", "software_ingest"]),
    ("adv-dx", ["gpu"], ["--test", "shader_gpu"]),
]
TIMEOUT = 900
LOGS = Path("target/gpu-test")
REMOTE = "/data/local/tmp/gpu-test"


def cmake_toolchain(ndk):
    """The NDK's CMake toolchain for arm64, which the test-only Unicorn needs."""
    path = (LOGS / "android.toolchain.cmake").resolve()
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(f'set(ANDROID_ABI arm64-v8a)\nset(ANDROID_PLATFORM android-{android_api()})\n'
                    f'include("{(ndk / "build/cmake/android.toolchain.cmake").as_posix()}")\n')
    return path


def android_env(env, ndk):
    """Plain cargo with the NDK toolchain, since cargo-ndk drops the JSON messages."""
    tools = ndk_toolchain(ndk) / "bin"
    compiler = f"aarch64-linux-android{android_api()}-clang"
    suffix = ".cmd" if sys.platform == "win32" else ""
    clang = tools / (compiler + suffix)
    return dict(env, CC_aarch64_linux_android=str(clang),
                CXX_aarch64_linux_android=str(tools / (compiler + "++" + suffix)),
                AR_aarch64_linux_android=str(tools / ("llvm-ar.exe" if sys.platform == "win32" else "llvm-ar")),
                CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=str(clang),
                BINDGEN_EXTRA_CLANG_ARGS_aarch64_linux_android=
                f'--sysroot="{(tools.parent / "sysroot").as_posix()}"',
                CMAKE_TOOLCHAIN_FILE_aarch64_linux_android=str(cmake_toolchain(ndk)))


def tests(root, env, target=None, suite=None):
    """Build every suite and return (name, executable) for each test binary."""
    found = []
    suites = SUITES
    if suite and suite.split(":", 1)[0] not in [package for package, _, _ in SUITES]:
        suites = [(suite.split(":", 1)[0], [], [])]
    for package, features, targets in suites:
        if suite:
            selected_package, selected_target = suite.split(":", 1)
            if package != selected_package:
                continue
            targets = (["--lib"] if selected_target == package.replace("-", "_")
                       else ["--test", selected_target])
        command = ["cargo", "test", "--no-run", "--message-format=json-render-diagnostics", "-p", package, *targets]
        if target:
            command += ["--target", target]
        if features:
            command += ["--features", ",".join(features)]
        output = subprocess.run(command, cwd=root, env=env, check=True,
                                stdout=subprocess.PIPE, text=True).stdout
        for line in output.splitlines():
            message = json.loads(line)
            if message.get("reason") == "compiler-artifact" and message.get("executable"):
                name = f"{package}:{message['target']['name']}"
                if suite is None or name == suite:
                    found.append((name, Path(message["executable"])))
    return found


def failures(output):
    """The failed tests with their panic messages, and how the run ended."""
    lines = output.splitlines()
    shown = []
    for i, line in enumerate(lines):
        if " panicked at " in line:
            shown += [text[:300] for text in lines[i:i + 4] if text and not text.startswith("note:")]
        elif line.startswith("test ") and line.endswith("FAILED"):
            shown.append(line)
    # A crash or a harness error leaves no summary; its last lines name the cause.
    if not any(line.startswith("test result") for line in lines):
        shown += ["the run ended without a summary:", *lines[-5:]]
    return shown


def run(name, command):
    log = LOGS / (name.replace(":", "-") + ".log")
    log.parent.mkdir(parents=True, exist_ok=True)
    timed_out = False
    with log.open("wb") as file:
        try:
            code = subprocess.run(command, stdout=file, stderr=subprocess.STDOUT,
                                  timeout=TIMEOUT).returncode
        except subprocess.TimeoutExpired:
            code, timed_out = 1, True
    output = log.read_text(encoding="utf-8", errors="replace")
    summary = [line for line in output.splitlines() if line.startswith("test result")]
    if code != 0:
        print("\n".join(failures(output)))
        print(f"TIMEOUT {name} after {TIMEOUT} s" if timed_out else f"FAILED {name}: "
              + (summary[-1].removeprefix("test result: FAILED. ") if summary else f"exit {code}"))
        print(f"       {log}", flush=True)
        return False
    print(f"ok     {name}: {summary[-1][len('test result: ok. '):] if summary else 'no tests'}", flush=True)
    return True


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("where", choices=["host", "android"])
    parser.add_argument("filters", nargs="*")
    parser.add_argument("--suite", metavar="PACKAGE:TARGET", action="append",
                        help="run one test binary; repeat for more")
    argv = sys.argv[1:]
    split = argv.index("--") if "--" in argv else len(argv)
    args = parser.parse_intermixed_args(argv[:split])
    options = [*args.filters, *argv[split + 1:]]
    if any(":" not in suite for suite in args.suite or []):
        parser.error("--suite requires PACKAGE:TARGET")
    root = Path(__file__).resolve().parents[1]
    env = dict(os.environ, ADV_GPU_REQUIRE_BACKEND="1")
    os.chdir(root)

    def build(target=None):
        try:
            return [binary for suite in args.suite or [None] for binary in tests(root, env, target, suite)]
        except subprocess.CalledProcessError as error:
            sys.exit(error.returncode)  # Cargo has printed the reason.

    if args.where == "host":
        results = [run(name, [str(path), *options]) for name, path in build()]
    else:
        env = android_env(env, Path(os.environ["ANDROID_NDK_HOME"]))
        binaries = build("aarch64-linux-android")
        subprocess.run(["adb", "shell", "mkdir", "-p", REMOTE], check=True)
        results = []
        for name, path in binaries:
            remote = f"{REMOTE}/{path.name}"
            subprocess.run(["adb", "push", "-q", str(path), remote], check=True)
            # Windows hosts have no executable bit for adb to carry over.
            subprocess.run(["adb", "shell", "chmod", "755", remote], check=True)
            # The device has no source tree for the tests that read fixture files.
            fixtures = root / "crates" / name.split(":", 1)[0] / "tests" / "fixtures"
            subprocess.run(["adb", "shell", f"rm -rf {REMOTE}/fixtures && mkdir {REMOTE}/fixtures"], check=True)
            if fixtures.is_dir():
                subprocess.run(["adb", "push", "-q", f"{fixtures}/.", f"{REMOTE}/fixtures/"], check=True)
            # Trace fixtures need a writable target on the device, independent
            # of the build host's embedded Cargo manifest directory.
            results.append(run(name, ["adb", "shell", f"cd {REMOTE} && CARGO_TARGET_DIR={REMOTE}/target "
                                      "ADV_GPU_REQUIRE_BACKEND=1 "
                                      f"ADV_TEST_FIXTURES={REMOTE}/fixtures "
                                      f"./{path.name} {shlex.join(options)}"]))
    if not results:
        parser.error("no matching GPU test binary")
    failed = results.count(False)
    print(f"{len(results) - failed} of {len(results)} test binaries passed")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
