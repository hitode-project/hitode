"""Build the Worker validator without embedding local toolchain paths."""
import os
from pathlib import Path
import subprocess
import sys

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
TARGET = "wasm32-unknown-unknown"


def main() -> None:
    sys.path.insert(0, str(ROOT / "tools"))
    from privacy.scan import scan_artifacts

    prefixes = [
        (Path.home(), "/home"),
        (Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")).resolve(), "/cargo"),
        (Path(os.environ.get("RUSTUP_HOME", Path.home() / ".rustup")).resolve(), "/rustup"),
        (ROOT, "/hitode"),
    ]
    flags = [f"--remap-path-prefix={source}={dest}" for source, dest in prefixes]
    subprocess.run(
        ["cargo", "build", "--locked", "--release", "--target", TARGET, "--target-dir", "target",
         "-p", "adv-report", "--example", "report_validator"],
        cwd=HERE, check=True,
        env={**os.environ, "CARGO_ENCODED_RUSTFLAGS": "\x1f".join(flags), "CARGO_PROFILE_RELEASE_STRIP": "true"},
    )
    wasm = HERE / "target" / TARGET / "release" / "examples" / "report_validator.wasm"
    problems = scan_artifacts([wasm], ROOT)
    if problems:
        raise SystemExit("\n".join(problems))


if __name__ == "__main__":
    main()
