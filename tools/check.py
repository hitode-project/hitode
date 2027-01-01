#!/usr/bin/env python3
"""Check staged files, changes on this branch or the full workspace.

  python tools/check.py                 # what is staged (the pre-commit hook runs this)
  python tools/check.py --all           # every workspace crate (cargo fmt --check)
  python tools/check.py --affected      # branch checks, including Clippy and tests for affected crates
  python tools/check.py --ci            # optional workspace checks, including cargo check and Clippy
  python tools/check.py --fix           # apply formatting and regenerate generated tables
  python tools/check.py --install-hook  # run the staged check before every commit

Formatting is checked on the staged content of each .rs file, not the working
copy, so partially staged files are judged by what will be committed. Generated
and third-party sources keep their own layout. The hook is shared by every
worktree of this repository and skips checkouts that predate this script.

When staged changes touch apps/adv-launcher (and always with --all), its
frontend is type-checked, tested and built through pnpm.
These run on the working copy and need `pnpm install --frozen-lockfile` in
apps/adv-launcher once.

--ci checks that every crate builds with default features (the launcher
needs media, so it is left out) and runs the workspace Clippy gate as CI
does. Cargo commands get FFMPEG_DIR and LIBCLANG_PATH from Homebrew ffmpeg@8 and the Xcode clang when they are unset.

Committing code on master prints a note: the default branch accepts code only
through pull requests, so its checks run (CONTRIBUTING.md).
"""
from __future__ import annotations

import argparse
import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "tools"))
import env as toolchain  # noqa: E402
import lint  # noqa: E402
# Generated (tools/abi) or third-party sources: never reformatted.
UNFORMATTED = ("data/abi/", "vendor/", "crates/adv-cpu-core/softfloat/")
LAUNCHER = "apps/adv-launcher/"
DEFAULT_BRANCHES = ("master", "main")
# Paths whose changes CI builds or lints; anything else is documentation.
CODE = (".rs", ".toml", ".lock", ".py", ".c", ".h", ".ps1", ".sh", ".svelte", ".ts", ".js", ".json", ".yml")
HOOK = """#!/bin/sh
# Installed by tools/check.py --install-hook; shared by every worktree.
if [ -f tools/check.py ]; then
    if command -v python3 >/dev/null 2>&1 && python3 -c "" >/dev/null 2>&1; then
        exec python3 tools/check.py
    fi
    exec python tools/check.py
fi
"""


def git(*args: str, stdin: bytes | None = None) -> bytes:
    return subprocess.run(["git", "-C", str(ROOT), *args], input=stdin, check=True,
                          capture_output=True).stdout


def staged_names(*filters: str) -> list[str]:
    out = git("diff", "--cached", "--name-only", *filters, "-z").decode()
    return [n for n in out.split("\0") if n]


def staged_rust() -> list[str]:
    names = staged_names("--diff-filter=ACMR")
    return [n for n in names if n.endswith(".rs") and not n.startswith(UNFORMATTED)]


def touches_launcher(names: list[str]) -> bool:
    return any(n.startswith(LAUNCHER) for n in names)


def formatted(path: str) -> bool:
    """Whether the staged blob of `path` is rustfmt clean."""
    source = git("show", f":{path}")
    result = subprocess.run(["rustfmt", "--edition", "2024", "--emit", "stdout", "--quiet"],
                            input=source, capture_output=True)
    if result.returncode != 0:
        sys.stderr.write(result.stderr.decode(errors="replace"))
        return False
    # rustfmt keeps the input's line endings; compare in the repository's LF form.
    return result.stdout.replace(b"\r\n", b"\n") == source.replace(b"\r\n", b"\n")


def code_paths(names: list[str]) -> list[str]:
    return [n for n in names if n.endswith(CODE) or n.startswith(".github/")]


def branch() -> str:
    """The checked-out branch, or "" when HEAD is detached."""
    result = subprocess.run(["git", "-C", str(ROOT), "symbolic-ref", "--short", "-q", "HEAD"],
                            capture_output=True, text=True)
    return result.stdout.strip()


def output(command: list[str]) -> str:
    try:
        return subprocess.run(command, capture_output=True, text=True, check=True).stdout.strip()
    except (OSError, subprocess.CalledProcessError):
        return ""


def cargo_env() -> dict[str, str]:
    """The environment for Cargo, with the media build variables filled in on a Mac."""
    try:
        return toolchain.cargo("mac")
    except toolchain.Missing as missing:
        sys.exit("\n".join(f"FAIL  {problem}" for problem in missing.problems))


def run(name: str, command: list[str], env: dict[str, str] | None = None) -> bool:
    result = subprocess.run(command, cwd=ROOT, capture_output=True, text=True,
                            encoding="utf-8", errors="replace", env=env)
    if result.returncode == 0:
        print(f"ok    {name}")
        return True
    print(f"FAIL  {name}")
    sys.stdout.write(result.stdout + result.stderr)
    return False


def branch_names(target: str, *, include_new: bool = False) -> list[str]:
    """Compare with the branch point, including both owners of moves for local checks."""
    base = git("merge-base", "HEAD", target).decode().strip()
    options = ["--no-renames"] if include_new else []
    paths = git("diff", "--name-only", "-z", *options, base, "--")
    if include_new:
        paths += git("ls-files", "--others", "--exclude-standard", "-z")
    return sorted(set(os.fsdecode(paths).split("\0")) - {""})


def launcher(everything: bool, ci: bool = False) -> bool:
    """Type-check, test and build the launcher frontend when it changed."""
    if not everything and not touches_launcher(staged_names()):
        return True
    installed = (ROOT / LAUNCHER / "node_modules").is_dir()
    if ci and not installed:
        try:
            names = branch_names("origin/master")
        except subprocess.CalledProcessError:
            names = []
        if not touches_launcher(names):
            print("skip  launcher: unchanged on this branch and not installed here")
            return True
    pnpm = shutil.which("pnpm")
    if pnpm is None:
        print("FAIL  launcher: pnpm not found; install it (see apps/adv-launcher/package.json)")
        return False
    if not installed:
        print(f"FAIL  launcher: run `pnpm --dir {LAUNCHER} install --frozen-lockfile` first")
        return False
    ok = run("svelte-check (adv-launcher)", [pnpm, "--dir", LAUNCHER, "run", "check"])
    ok &= run("node tests (adv-launcher)", [pnpm, "--dir", LAUNCHER, "run", "test"])
    return run("vite build (adv-launcher)", [pnpm, "--dir", LAUNCHER, "run", "build"]) and ok


def master_note() -> None:
    """Point at a pull request when code is committed straight to the default branch."""
    if branch() in DEFAULT_BRANCHES and code_paths(staged_names()):
        print(f"note  committing code on {branch()}: CI runs only on pull requests; "
              "consider `git switch -c <type>/<topic>`")


def clippy() -> bool:
    """The workspace Clippy gate of the core-system job in .github/workflows/core-performance.yml."""
    return lint.lint("host")


def default_features() -> bool:
    """Every crate builds without the optional features CI's lint gates turn on."""
    return run("cargo check (default features)",
               ["cargo", "check", "--workspace", "--exclude", "adv-launcher", "--all-targets", "--locked"],
               cargo_env())


def fix() -> bool:
    """Apply rustfmt."""
    ok = run("cargo fmt", ["cargo", "fmt", "--all"])
    changed = git("status", "--short").decode().rstrip()
    if changed:
        print("changed:\n" + changed)
    return ok


def check_modules(everything: bool) -> bool:
    checker = "tools/layering/check_modules.py"
    name = "a64 module dependencies"
    if everything:
        return run(name, [sys.executable, checker])
    args = ["--base", "HEAD"]
    if not any(path.startswith("crates/adv-cpu-a64/src/") or path == checker
               for path in staged_names()):
        return run(name, [sys.executable, checker, *args])
    # A partially staged rule change must be judged with the same index as
    # its source files. The checker locates the repository two directories up.
    args.append("--staged")
    if not git("diff", "--name-only", "--", checker):
        return run(name, [sys.executable, checker, *args])
    with tempfile.TemporaryDirectory(dir=ROOT / "tools") as folder:
        staged = Path(folder) / "check_modules.py"
        staged.write_bytes(git("show", f":{checker}"))
        return run(name, [sys.executable, str(staged), *args])


def check(everything: bool, ci: bool = False, changes: list[str] | None = None) -> bool:
    ok = True
    if not everything:
        master_note()
    if everything:
        ok &= run("rustfmt (workspace)", ["cargo", "fmt", "--all", "--check"])
    else:
        bad = [path for path in staged_rust() if not formatted(path)]
        if bad:
            print("FAIL  rustfmt: run `python3 tools/check.py --fix` (or `rustfmt --edition 2024 <file>`) and restage")
            for path in bad:
                print(f"        {path}")
            ok = False
        else:
            print("ok    rustfmt (staged)")
        ok &= run("whitespace and conflict markers", ["git", "diff", "--cached", "--check"])
    ok &= run("privacy", [sys.executable, "tools/privacy/scan.py"])
    ok &= run("layering", [sys.executable, "tools/layering/check_layers.py"])
    ok &= check_modules(everything)
    ok &= run("vfs namespace", [sys.executable, "tools/vfs/check_namespace.py"])
    ok &= run("android tls roots", [sys.executable, "tools/android/check_tls.py"])
    ok &= run("specs", [sys.executable, "tools/spec/check_spec.py"])
    ok &= run("ui control tokens", [sys.executable, "tools/ui/check_control_tokens.py"])
    ok &= run("wine protocol", [sys.executable, "tools/wine/protocol.py", "--check"])
    ok &= run("wine syscalls", [sys.executable, "tools/wine/syscalls.py", "--check"])
    ok &= run("wine probes", [sys.executable, "tools/wine/probes.py", "--check"])
    ok &= run("docs", [sys.executable, "tools/docs/check_docs.py"])
    if changes is None or touches_launcher(changes):
        ok &= launcher(everything, ci)
    return ok


def affected_crates(names: list[str], packages: list[dict], extra: list[str]) -> set[str]:
    """Follow production changes through local dependencies. Tests end the chain."""
    roots = {Path(p["manifest_path"]).parent.relative_to(ROOT): p["name"] for p in packages}
    selected = set(extra)
    unknown = selected.difference(roots.values())
    if unknown:
        raise ValueError(f"Unknown workspace packages: {', '.join(sorted(unknown))}")
    changed = set()
    for name in names:
        path = Path(name)
        if path.suffix == ".md":
            continue
        root = next((parent for parent in path.parents if parent in roots), None)
        if root is None:
            continue
        crate = roots[root]
        selected.add(crate)
        if path.relative_to(root).parts[0] not in ("tests", "benches", "examples"):
            changed.add(crate)

    # A dev-dependency can change a consumer's tests but not its library.
    consumers = {}
    for package in packages:
        for dep in package["dependencies"]:
            if dep.get("path"):
                consumers.setdefault(dep["name"], []).append((package["name"], dep["kind"]))
    pending = list(changed)
    while pending:
        for name, kind in consumers.get(pending.pop(), []):
            selected.add(name)
            if kind != "dev" and name not in changed:
                changed.add(name)
                pending.append(name)
    return selected


def cargo_checks(crates: set[str], packages: list[dict]) -> list[list[str]]:
    """Keep default builds, lint features and test features separate as in CI."""
    if not crates:
        return []

    def args(names: set[str], features: set[str]) -> list[str]:
        flags = ["--locked"]
        for name in sorted(names):
            flags.extend(["-p", name])
        enabled = sorted(f"{p['name']}/{f}" for p in packages if p["name"] in names
                         for f in features.intersection(p["features"]))
        if enabled:
            flags.extend(["--features", ",".join(enabled)])
        return flags

    commands = []
    default = crates - {"adv-launcher"}
    if default:
        commands.append(["cargo", "check", "--all-targets", *args(default, set())])
    features = {"gpu", "media", "device"}
    commands.append(["cargo", "clippy", "--all-targets", "--no-deps",
                     *args(crates, features | {"slow-tests"}), "--", "-D", "warnings"])
    commands.append(["cargo", "test", "--tests", "--no-fail-fast", *args(crates, features)])
    # The workspace feature union otherwise excludes the software-only tests.
    software = crates.intersection({"adv-device", "adv-dx"})
    if software:
        commands.append(["cargo", "test", "--tests", "--no-fail-fast",
                         *args(software, {"device", "media"})])
    return commands


def affected(target: str, extra: list[str], dry_run: bool) -> bool:
    names = branch_names(target, include_new=True)
    metadata = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT)
    packages = json.loads(metadata)["packages"]
    crates = affected_crates(names, packages, extra)
    print(f"Compared with {target}, including local edits: {len(names)} changed files")
    print("Rust packages:", ", ".join(sorted(crates)) or "none")
    if not crates and any(n.endswith((".rs", "Cargo.toml", "Cargo.lock")) for n in names):
        raise ValueError("No workspace owner for these Rust changes. Select affected crates with -p.")
    folders = {Path(n).parent for n in names if n.startswith("tools/") and n.endswith(".py")}
    if "tools/dev.py" in names:
        folders.add(Path("tools/debug"))
    commands = [[sys.executable, "-m", "unittest", "discover", "-s", str(folder)]
                for folder in sorted(folders) if any((ROOT / folder).glob("test*.py"))]
    commands.extend(cargo_checks(crates, packages))
    print("Workspace formatting and repository checks")
    if touches_launcher(names):
        print("Launcher frontend checks, tests and build")
    wine = toolchain.apple() and bool(crates & {"adv-nt", "adv-runtime", "adv-shell"})
    gpu = bool(crates & {"adv-gpu", "adv-display", "adv-device", "adv-dx"})
    if wine:
        print("Wine tests require ADV_WINE_DIST or the cached Wine installation")
    if gpu:
        print("GPU tests require a backend")
    if dry_run:
        for command in commands:
            print(shlex.join(command))
        return True

    media = crates & {"adv-device", "adv-dx", "adv-runtime", "adv-shell", "adv-launcher"}
    env = cargo_env() if media else os.environ.copy()
    if wine:
        dist = toolchain.wine_dist(env, download=False)
        if not dist.is_dir():
            raise ValueError("Set ADV_WINE_DIST to the pinned Wine installation to run the Wine tests.")
        env["ADV_WINE_DIST"] = str(dist)
    for key, value in (("CARGO_PROFILE_DEV_DEBUG", "0"), ("CARGO_PROFILE_TEST_DEBUG", "0"),
                       ("CARGO_PROFILE_TEST_OPT_LEVEL", "1"), ("CARGO_INCREMENTAL", "0")):
        env.setdefault(key, value)
    ok = check(True, changes=names)
    for command in commands:
        print(shlex.join(command), flush=True)
        ok &= subprocess.run(command, cwd=ROOT, env=env).returncode == 0
    return ok


def install_hook() -> None:
    common = Path(git("rev-parse", "--git-common-dir").decode().strip())
    if not common.is_absolute():
        common = ROOT / common
    hook = common / "hooks" / "pre-commit"
    if hook.exists() and hook.read_text(encoding="utf-8", errors="replace") != HOOK:
        sys.exit(f"{hook} exists with other content; merge it by hand")
    hook.parent.mkdir(parents=True, exist_ok=True)
    hook.write_text(HOOK, encoding="utf-8", newline="\n")
    os.chmod(hook, 0o755)
    print(f"installed {hook}")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--all", action="store_true", help="check every workspace crate")
    group.add_argument("--ci", action="store_true", help="run workspace checks, including cargo check and Clippy")
    group.add_argument("--fix", action="store_true", help="apply formatting and regenerate tables")
    group.add_argument("--install-hook", action="store_true", help="install the pre-commit hook")
    group.add_argument("--affected", action="store_true", help="check affected crates and tests on this host")
    scope = parser.add_argument_group("options for --affected")
    scope.add_argument("--base", help="target branch (default: origin/master)")
    scope.add_argument("-p", "--package", action="append", help="include an additional workspace package")
    scope.add_argument("--dry-run", action="store_true", help="show the plan without building or running checks")
    args = parser.parse_args(argv)
    if args.affected:
        try:
            return 0 if affected(args.base or "origin/master", args.package or [], args.dry_run) else 1
        except (ValueError, subprocess.CalledProcessError) as error:
            parser.error(str(error))
    if args.base or args.package or args.dry_run:
        parser.error("--base, --package and --dry-run require --affected")
    if args.install_hook:
        install_hook()
        return 0
    if args.fix:
        return 0 if fix() else 1
    ok = check(args.all or args.ci, args.ci)
    if args.ci:
        ok &= default_features()
        ok &= clippy()
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
