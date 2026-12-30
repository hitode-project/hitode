#!/usr/bin/env python3
"""Run behavior scenarios and judge a head build by a base build.

  run.py run          --adv-run BIN --wine DIST [--tree DIR] [--out FILE] [--profile PROFILE] [NAME ...]
  run.py gate         --base-tree DIR --base-bin BIN --head-tree DIR --head-bin BIN --wine DIST [--profile PROFILE]
  run.py verify-amd64 --adv-run BIN --wine DIST --exe PE64 [--profiles PROFILE ...] [--seconds N] [--expect-exit N] [--out FILE]
  run.py verify-amd64 --cargo [--package PKG] [--filter TEST] [--profiles PROFILE ...] [--out FILE]

A scenario is a directory `tests/scenarios/NAME/` holding `scenario.json` and
the guest C sources it builds (`Build:` lines, as in tools/wine/probes.py). The
guest judges its own result: exit status 0 means it holds. Files it writes and
named report counters are its observable outputs.

`gate` applies docs/spec/README.md#scenarios: the base tree's scenarios run on
both builds; they must still pass on head, and any output that differs must be
claimed by a scenario of the same spec ID that fails on base and passes on head.
Steady-state counter rates and level counters never rise. CI runs the base tree's copy of this
file, so a change cannot loosen the gate that judges it.
"""
from __future__ import annotations

import argparse
from collections.abc import Mapping, Sequence
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
import threading
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "wine"))
import probes  # noqa: E402
from work import measure  # noqa: E402

SCENARIOS = Path("tests/scenarios")
# Per-iteration growth a steady counter may gain on head over base: the
# larger of an absolute floor and a share of the base rate.
STEADY_SLACK = (0.01, 0.05)
COUNTER = re.compile(r"\b(\w+): (\d+)\b")
EXIT_COUNTS = re.compile(r"\bexit_counts: \{([^}]*)\}")

# Cross-generation ARM64 verification profiles (env variables match docs/configuration.md).
AMD64_COMPILER = "x86_64-w64-mingw32-gcc"
ARMV8_BASELINE_FEATURES = "-afp,-flagm2,-flagm,-lse,-lse2,-rcpc"
DEFAULT_PROFILE = "native"
PROFILE_ENV_KEYS = ("ADV_HOST_FEATURES", "ADV_A64_COMPACT_WINDOW")
PROFILES: dict[str, dict[str, str]] = {
    "native": {},
    "armv8-baseline": {
        "ADV_HOST_FEATURES": ARMV8_BASELINE_FEATURES,
    },
    "armv8-compact": {
        "ADV_HOST_FEATURES": ARMV8_BASELINE_FEATURES,
        "ADV_A64_COMPACT_WINDOW": "1",
    },
}
DEFAULT_AMD64_PROFILES: tuple[str, ...] = tuple(PROFILES)


def resolve_profile(name: str) -> str:
    """Validate a named ARM64 verification profile."""
    if name not in PROFILES:
        valid = ", ".join(PROFILES)
        raise ValueError(f"unknown profile {name!r}; expected one of: {valid}")
    return name


def resolve_profiles(names: Sequence[str] | None = None) -> list[str]:
    """Validate and deduplicate ARM64 verification profiles, preserving order."""
    if names is None:
        return list(DEFAULT_AMD64_PROFILES)
    if not names:
        raise ValueError("at least one ARM64 verification profile is required")
    resolved: list[str] = []
    for name in names:
        profile = resolve_profile(name)
        if profile not in resolved:
            resolved.append(profile)
    return resolved


def amd64_profile_env(
    base_env: Mapping[str, str] | None = None,
    *,
    profile: str = DEFAULT_PROFILE,
) -> dict[str, str]:
    """Construct the subprocess environment for an AMD64 cross-generation ARM64 check."""
    env = build_env(base_env, profile=profile)
    env["ADV_HOST_FEATURES_REPORT"] = "1"
    return env


def build_env(
    base_env: Mapping[str, str] | None = None,
    *,
    profile: str | None = None,
    jit_map_dir: Path | None = None,
) -> dict[str, str]:
    """Construct the subprocess environment for a scenario run.

    When `profile` is given, profile-managed environment keys are reset before
    applying the profile so inherited host overrides cannot leak across runs.
    When `profile` is None, inherited environment variables stay untouched for
    backward compatibility with manual environment overrides.
    """
    env = dict(os.environ if base_env is None else base_env)
    env["ADV_AUDIO_MUTE_DEVICE"] = "1"
    if jit_map_dir is not None:
        env["ADV_JIT_MAP_DIR"] = str(jit_map_dir)
    if profile is not None:
        resolved = resolve_profile(profile)
        for key in PROFILE_ENV_KEYS:
            env.pop(key, None)
        env.update(PROFILES[resolved])
    return env


def profile_report_tag(profile: str | None, env: Mapping[str, str]) -> dict[str, object]:
    """Return report metadata tagging the active profile and its env overrides."""
    active_env = {key: env[key] for key in PROFILE_ENV_KEYS if key in env}
    if profile is not None:
        name = resolve_profile(profile)
    elif active_env:
        name = "custom"
    else:
        name = DEFAULT_PROFILE
    return {"profile": name, "profile_env": active_env}


def load(tree: Path, gpu: bool = False) -> dict[str, dict]:
    """Scenarios of a tree. GPU scenarios load only on request: they pin
    behavior of the target GPUs, which hosted CI runners do not have."""
    found = {}
    for spec in sorted((tree / SCENARIOS).glob("*/scenario.json")):
        scenario = json.loads(spec.read_text())
        if scenario.get("gpu") and not gpu:
            print(f"skip  {spec.parent.name}: needs a target GPU (run with --gpu)")
            continue
        scenario["dir"] = spec.parent
        scenario["digest"] = digest(spec.parent)
        found[spec.parent.name] = scenario
    return found


def digest(directory: Path) -> str:
    h = hashlib.sha256()
    for path in sorted(directory.rglob("*")):
        if path.is_file():
            h.update(path.relative_to(directory).as_posix().encode() + b"\0" + path.read_bytes())
    return h.hexdigest()


def scenario_commands(
    source: Path,
    arch: str = "x86",
) -> tuple[list[tuple[str, list[str]]], list[str]]:
    """Extract guest compiler commands for a scenario source file."""
    if arch == "x86":
        return probes.commands(source)
    if arch != "amd64":
        raise ValueError(f"unknown scenario architecture {arch!r}; expected 'x86' or 'amd64'")
    text = source.read_text(errors="replace")
    end = text.find("*/")
    header = text[: end + 2] if text.startswith("/*") and end >= 0 else ""
    found: list[tuple[str, list[str]]] = []
    errors: list[str] = []
    for line in header.splitlines():
        match = probes.BUILD.match(line)
        if not match:
            continue
        words = shlex.split(match.group(1))
        name = probes.shown(source)
        if not words or words[0] != AMD64_COMPILER:
            errors.append(f"{name}: a Build line must start with {AMD64_COMPILER}")
        elif "-o" not in words[:-1] or source.name not in words:
            errors.append(f"{name}: a Build line must name -o OUTPUT and {source.name}")
        elif "/" in words[words.index("-o") + 1]:
            errors.append(f"{name}: a Build output is a file name, not a path")
        else:
            found.append((words[words.index("-o") + 1], words))
    if not found and not errors:
        errors.append(f"{probes.shown(source)}: no `Build: {AMD64_COMPILER} ...` line")
    return found, errors


def build(scenario: dict, into: Path) -> None:
    for data in sorted(scenario["dir"].iterdir()):
        if data.is_file() and data.suffix not in (".c", ".h") and data.name != "scenario.json":
            shutil.copy(data, into / data.name)
    arch = scenario.get("arch", "x86")
    sources = sorted(scenario["dir"].glob("*.c"))
    for source in sources:
        outputs, errors = scenario_commands(source, arch=arch)
        if errors:
            raise RuntimeError("\n".join(errors))
        for output, words in outputs:
            command = list(words)
            command[command.index("-o") + 1] = str(into / output)
            result = subprocess.run(command, cwd=source.parent, capture_output=True, text=True)
            if result.returncode != 0:
                raise RuntimeError(f"{source.name} -> {output}:\n{result.stderr}")


def counters(report: dict) -> dict[str, int]:
    diagnostics = report.get("a64_diagnostics") or ""
    found = {k: int(v) for k, v in COUNTER.findall(diagnostics)}
    if exits := EXIT_COUNTS.search(diagnostics):
        found["native_exits"] = sum(int(n) for n in re.findall(r": (\d+)", exits[1]))
    for key in ("compilations", "host_calls", "native_entries", "interpreter_instructions",
                "peak_rss", "live_heap_bytes", "peak_heap_bytes"):
        if isinstance(report.get(key), int):
            found[key] = report[key]
    return found


def execute(
    scenario: dict,
    binary: Path,
    wine: Path,
    work: Path,
    profile: str | None = None,
) -> dict:
    game = work / "game"
    game.mkdir(parents=True)
    build(scenario, game)
    steady = scenario.get("steady")
    if steady:
        low, high = steady["iterations"]
        (game / "scenario-input.txt").write_text(f"{high} 0 {low}\n")
    report = work / "report.json"
    command = [
        str(binary), "--headless", "--seconds", str(scenario.get("seconds", 60)),
        "--data-dir", str(work / "data"), "--wine", str(wine), "--report", str(report),
        *scenario.get("args", []), "--exe", str(game / scenario["exe"]),
    ]
    env = build_env(
        os.environ,
        profile=profile,
        jit_map_dir=(work / "jit") if steady else None,
    )
    tag = profile_report_tag(profile, env)
    log = work / "log.txt"
    start = time.monotonic()
    with log.open("w") as sink:
        process = subprocess.Popen(command, stdout=sink, stderr=subprocess.STDOUT, env=env)
        # A hung build ignores its own time limit; the scenario's is final.
        timer = threading.Timer(scenario.get("seconds", 60) + 60, process.kill)
        timer.start()
        _, _, usage = os.wait4(process.pid, 0)
        timer.cancel()
        process.returncode = 0
    seconds = time.monotonic() - start
    data = json.loads(report.read_text()) if report.exists() else {}
    data["peak_rss"] = usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)
    outputs = {}
    for name in scenario.get("outputs", []):
        path = game / name
        outputs[name] = hashlib.sha256(path.read_bytes()).hexdigest() if path.exists() else None
    if scenario.get("frame"):
        outputs["frame"] = data.get("frame_fnv1a64")
    exit_code = data.get("guest_exit_code")
    return {
        "passed": data.get("stop_reason") == "guest_exit" and exit_code == 0,
        "exit": exit_code,
        "stop": data.get("stop_reason"),
        "seconds": seconds,
        "outputs": outputs,
        "counters": counters(data),
        "log": log.read_text(errors="replace")[-2000:],
        **tag,
    }


def run_one(
    scenario: dict,
    binary: Path,
    wine: Path,
    profile: str | None = None,
) -> dict:
    if profile is not None:
        resolve_profile(profile)
    with tempfile.TemporaryDirectory(prefix="adv-scenario-") as scratch:
        directory = Path(scratch)
        steady = scenario.get("steady")
        try:
            result = execute(scenario, binary, wine, directory, profile=profile)
            if result["passed"] and steady:
                counts, decisions = measure(directory / "jit", directory / "game" / scenario["exe"],
                                            probes.COMPILER, steady)
                low, high = steady["iterations"]
                result["steady"] = {name: counts[name] / (high - low)
                                    for name in steady.get("counters", [])}
                result["steady_min"] = {name: counts[name] / (high - low)
                                        for name in steady.get("min", {})}
                if decisions:
                    result["split_policy"] = decisions
        except RuntimeError as error:
            tag = profile_report_tag(profile, build_env(os.environ, profile=profile))
            return {"passed": False, "exit": None, "stop": "error", "outputs": {},
                    "counters": {}, "log": str(error), **tag}
        result["levels"] = {n: result["counters"].get(n, 0) for n in scenario.get("levels", [])}
        result["min"] = {n: result["counters"].get(n, 0) for n in scenario.get("min", {})}
        return result


def run_all(
    scenarios: dict[str, dict],
    binary: Path,
    wine: Path,
    profile: str | None = None,
) -> dict[str, dict]:
    return run_sets({"run": (scenarios, binary)}, wine, profile=profile)["run"]


def is_measured(scenario: dict) -> bool:
    return bool(scenario.get("steady") or scenario.get("levels") or scenario.get("min"))


def run_sets(
    sets: dict[str, tuple[dict[str, dict], Path]],
    wine: Path,
    profile: str | None = None,
) -> dict[str, dict[str, dict]]:
    """Run unmeasured scenarios concurrently and measured scenarios one at a time.

    Scenarios that gate steady rates or resource levels run serially so host CPU
    and memory contention between processes cannot perturb their counters.
    """
    if profile is not None:
        resolve_profile(profile)
    results: dict[str, dict[str, dict]] = {key: {} for key in sets}
    with ThreadPoolExecutor(os.cpu_count()) as pool:
        futures = {
            key: {
                name: pool.submit(run_one, scenario, binary, wine, profile)
                for name, scenario in scenarios.items()
                if not is_measured(scenario)
            }
            for key, (scenarios, binary) in sets.items()
        }
    for key, runs in futures.items():
        for name, future in runs.items():
            results[key][name] = future.result()

    # Interleave measured scenarios by name so base and head runs execute back to back.
    measured_names = sorted({
        name
        for scenarios, _ in sets.values()
        for name, scenario in scenarios.items()
        if is_measured(scenario)
    })
    for name in measured_names:
        for key, (scenarios, binary) in sets.items():
            if name in scenarios and is_measured(scenarios[name]):
                results[key][name] = run_one(scenarios[name], binary, wine, profile)
    return results


def exceeds(before: float, value: float) -> bool:
    baseline = max(0.0, before)
    return value > baseline + max(STEADY_SLACK[0], STEADY_SLACK[1] * baseline)


def check_floors(name: str, scenario: dict, res: dict, suffix: str = "") -> list[str]:
    errors = [
        f"{name}: priced split chose {row['choice']}, expected {row['expected']}{suffix}"
        for row in res.get("split_policy", []) if row["choice"] != row["expected"]
    ]
    for kind, spec_floors, unit in (
        ("min", scenario.get("min", {}), ""),
        ("steady_min", scenario.get("steady", {}).get("min", {}), " per iteration"),
    ):
        values = res.get(kind, {})
        for counter, floor in spec_floors.items():
            value = values.get(counter, 0)
            if value < floor:
                label = "steady " if kind == "steady_min" else ""
                errors.append(
                    f"{name}: {label}{counter} fell below {floor:.3f} "
                    f"(got {value:.3f}{unit}){suffix}"
                )
    return errors


def judge(
    base: dict[str, dict],
    head: dict[str, dict],
    results: dict,
    profile: str | None = None,
) -> list[str]:
    """Return the gate's failures. `results` holds five runs keyed
    base_on_base, base_on_head, changed_on_base, changed_on_head, changed_again."""
    prefix = f"[{resolve_profile(profile)}] " if profile is not None else ""
    failures = []
    changed = {n: s for n, s in head.items() if n not in base or base[n]["digest"] != s["digest"]}
    claimed: set[str] = set()
    for name, scenario in changed.items():
        now, again, before = (results[k][name] for k in ("changed_on_head", "changed_again", "changed_on_base"))
        if not now["passed"]:
            failures.append(f"{prefix}{name}: fails on head (exit {now['exit']}, {now['stop']})")
            continue
        if now["outputs"] != again["outputs"]:
            failures.append(f"{prefix}{name}: outputs differ between two head runs")
            continue
        problems = []
        problems.extend(f"{prefix}{err}" for err in check_floors(name, scenario, now))
        problems.extend(f"{prefix}{err}" for err in check_floors(name, scenario, again, " on second head run"))
        for kind, unit in (("steady", " per iteration"), ("levels", "")):
            for counter, first in now.get(kind, {}).items():
                second = again.get(kind, {}).get(counter, 0)
                if exceeds(first, second) or exceeds(second, first):
                    problems.append(
                        f"{prefix}{name}: {kind} {counter} differs between two head runs "
                        f"({first:.3f} vs {second:.3f}{unit})"
                    )
        if problems:
            failures.extend(problems)
        elif not before["passed"]:
            claimed.update(base.get(name, scenario)["spec"])
    for name, scenario in base.items():
        old, new = results["base_on_base"][name], results["base_on_head"][name]
        mine = set(scenario["spec"]) & claimed
        if not old["passed"]:
            failures.append(f"{prefix}{name}: fails on base; fix the base before judging changes")
            continue
        if not new["passed"] and not mine:
            failures.append(f"{prefix}{name}: passed on base, fails on head (exit {new['exit']}, {new['stop']})")
        elif new["outputs"] != old["outputs"] and not mine:
            keys = sorted(k for k in old["outputs"] if old["outputs"][k] != new["outputs"].get(k))
            failures.append(f"{prefix}{name}: outputs {keys} changed with no claiming scenario for {sorted(scenario['spec'])}")
        failures.extend(f"{prefix}{err}" for err in check_floors(name, scenario, new))
        for kind, unit in (("steady", " per iteration"), ("levels", "")):
            for counter, value in new.get(kind, {}).items():
                before = old.get(kind, {}).get(counter, 0)
                if exceeds(before, value):
                    failures.append(f"{prefix}{name}: {kind} {counter} rose {before:.3f} -> {value:.3f}{unit}")
    return failures


def unknown_specs(tree: Path, scenarios: dict[str, dict]) -> list[str]:
    known = set()
    for spec in (tree / "docs/spec").glob("*.md"):
        known.update(re.findall(r"^### ([A-Z0-9]+(?:-[A-Z0-9]+)*-\d+) ", spec.read_text(), re.M))
    return [f"{name}: unknown spec {rule}" for name, scenario in scenarios.items()
            for rule in scenario.get("spec", []) if rule not in known] + [
        f"{name}: names no spec" for name, scenario in scenarios.items() if not scenario.get("spec")]


def gate(args: argparse.Namespace) -> int:
    profile = getattr(args, "profile", None)
    if profile is not None:
        resolve_profile(profile)
    base, head = load(args.base_tree, args.gpu), load(args.head_tree, args.gpu)
    if errors := unknown_specs(args.head_tree, head):
        for error in errors:
            print(f"FAIL  {error}")
        return 1
    changed = {n: s for n, s in head.items() if n not in base or base[n]["digest"] != s["digest"]}
    results = run_sets({
        "base_on_base": (base, args.base_bin),
        "base_on_head": (base, args.head_bin),
        "changed_on_head": (changed, args.head_bin),
        "changed_again": (changed, args.head_bin),
        "changed_on_base": (changed, args.base_bin),
    }, args.wine, profile=profile)
    if args.out:
        args.out.write_text(json.dumps(results, indent=1, default=str))
    failures = judge(base, head, results, profile=profile)
    suffix = f" [{profile}]" if profile is not None else ""
    print(f"scenarios{suffix}: {len(base)} base, {len(changed)} new or changed")
    for failure in failures:
        print(f"FAIL  {failure}")
    if not failures:
        print(f"ok    every base scenario holds on head{suffix}")
    return 1 if failures else 0


def verify_amd64_exe(
    binary: Path,
    wine: Path,
    exe: Path,
    *,
    profiles: Sequence[str] | None = None,
    seconds: int = 60,
    expect_exit: int = 0,
    args: Sequence[str] = (),
    base_env: Mapping[str, str] | None = None,
) -> dict[str, dict]:
    """Run one PE32+ executable through `adv-run` across ARM64 verification profiles."""
    selected = resolve_profiles(profiles)
    results: dict[str, dict] = {}
    for profile in selected:
        with tempfile.TemporaryDirectory(prefix=f"adv-amd64-{profile}-") as scratch:
            work = Path(scratch)
            report = work / "report.json"
            command = [
                str(binary), "--headless", "--seconds", str(seconds),
                "--data-dir", str(work / "data"), "--wine", str(wine),
                "--report", str(report), *args, "--exe", str(exe),
            ]
            env = amd64_profile_env(base_env, profile=profile)
            tag = profile_report_tag(profile, env)
            log = work / "log.txt"
            start = time.monotonic()
            with log.open("w") as sink:
                process = subprocess.Popen(command, stdout=sink, stderr=subprocess.STDOUT, env=env)
                timer = threading.Timer(seconds + 60, process.kill)
                timer.start()
                _, _, usage = os.wait4(process.pid, 0)
                timer.cancel()
            elapsed = time.monotonic() - start
            data = json.loads(report.read_text()) if report.exists() else {}
            data["peak_rss"] = usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)
            exit_code = data.get("guest_exit_code")
            stop = data.get("stop_reason")
            guest_arch = data.get("guest_arch")
            passed = (
                stop == "guest_exit"
                and exit_code == expect_exit
                and guest_arch in (None, "amd64")
            )
            results[profile] = {
                "passed": passed,
                "exit": exit_code,
                "stop": stop,
                "guest_arch": guest_arch,
                "arch": "amd64",
                "seconds": elapsed,
                "counters": counters(data),
                "host_features": data.get("host_features"),
                "log": log.read_text(errors="replace")[-2000:],
                **tag,
            }
    return results


def verify_amd64_cargo(
    *,
    profiles: Sequence[str] | None = None,
    package: str = "adv-cpu-a64",
    filter_name: str = "amd64",
    extra_args: Sequence[str] = (),
    base_env: Mapping[str, str] | None = None,
    cwd: Path | None = None,
) -> dict[str, dict]:
    """Run AMD64 JIT unit tests under Cargo across ARM64 verification profiles."""
    selected = resolve_profiles(profiles)
    results: dict[str, dict] = {}
    for profile in selected:
        command = ["cargo", "test", "-p", package, "--lib", "--locked", *extra_args]
        if filter_name:
            command.append(filter_name)
        env = amd64_profile_env(base_env, profile=profile)
        tag = profile_report_tag(profile, env)
        start = time.monotonic()
        completed = subprocess.run(
            command,
            cwd=cwd,
            env=env,
            capture_output=True,
            text=True,
        )
        elapsed = time.monotonic() - start
        combined = ((completed.stdout or "") + (completed.stderr or ""))[-2000:]
        results[profile] = {
            "passed": completed.returncode == 0,
            "returncode": completed.returncode,
            "arch": "amd64",
            "seconds": elapsed,
            "command": command,
            "log": combined,
            **tag,
        }
    return results


def judge_amd64_profiles(
    results: Mapping[str, Mapping[str, object]],
    *,
    expect_exit: int | None = 0,
) -> list[str]:
    """Check that every verified ARM64 profile passed and agreed on AMD64 outcomes."""
    if not results:
        return ["no ARM64 verification profiles were run"]
    failures: list[str] = []
    baseline_profile: str | None = None
    baseline_outcome: tuple[object, object] | None = None
    for profile, res in results.items():
        resolve_profile(profile)
        if not res.get("passed"):
            if "returncode" in res:
                failures.append(f"[{profile}] cargo verification failed (returncode {res['returncode']})")
            else:
                failures.append(
                    f"[{profile}] AMD64 run failed (exit {res.get('exit')}, {res.get('stop')})"
                )
            continue
        if "guest_arch" in res and res["guest_arch"] not in (None, "amd64"):
            failures.append(f"[{profile}] expected guest_arch 'amd64', got {res['guest_arch']!r}")
        if "exit" in res:
            if expect_exit is not None and res.get("exit") != expect_exit:
                failures.append(
                    f"[{profile}] expected exit {expect_exit}, got {res.get('exit')}"
                )
            outcome = (res.get("exit"), res.get("stop"))
            if baseline_outcome is None:
                baseline_profile = profile
                baseline_outcome = outcome
            elif outcome != baseline_outcome:
                failures.append(
                    f"[{profile}] outcome {outcome} diverged from [{baseline_profile}] {baseline_outcome}"
                )
    return failures


def verify_amd64_command(args: argparse.Namespace) -> int:
    profiles = resolve_profiles(args.profiles)
    if args.cargo:
        if args.exe is not None:
            sys.exit("verify-amd64: --cargo cannot be combined with --exe")
        results = verify_amd64_cargo(
            profiles=profiles,
            package=args.package,
            filter_name=args.filter,
        )
        expect_exit = None
    else:
        if args.exe is None or args.adv_run is None or args.wine is None:
            sys.exit("verify-amd64: pass --cargo, or provide --adv-run, --wine, and --exe")
        results = verify_amd64_exe(
            args.adv_run,
            args.wine,
            args.exe,
            profiles=profiles,
            seconds=args.seconds,
            expect_exit=args.expect_exit,
        )
        expect_exit = args.expect_exit
    if args.out:
        args.out.write_text(json.dumps(results, indent=1, default=str))
    failures = judge_amd64_profiles(results, expect_exit=expect_exit)
    for profile, res in results.items():
        if "returncode" in res:
            detail = f"returncode {res['returncode']}"
        else:
            detail = f"exit {res.get('exit')}, {res.get('stop')}"
        print(f"{'ok  ' if res['passed'] else 'FAIL'}  amd64 [{profile}] ({detail})")
    for failure in failures:
        print(f"FAIL  {failure}")
    return 1 if failures else 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    profile_help = "ARM64 verification profile (overrides ADV_HOST_FEATURES / ADV_A64_COMPACT_WINDOW)"
    one = commands.add_parser("run")
    one.add_argument("--adv-run", type=Path, required=True)
    one.add_argument("--wine", type=Path, required=True)
    one.add_argument("--tree", type=Path, default=Path("."))
    one.add_argument("--out", type=Path)
    one.add_argument("--gpu", action="store_true", help="also run scenarios that need a target GPU")
    one.add_argument("--profile", choices=tuple(PROFILES), default=None, help=profile_help)
    one.add_argument("names", nargs="*")
    both = commands.add_parser("gate")
    for flag in ("--base-tree", "--base-bin", "--head-tree", "--head-bin", "--wine"):
        both.add_argument(flag, type=Path, required=True)
    both.add_argument("--out", type=Path)
    both.add_argument("--gpu", action="store_true", help="also judge scenarios that need a target GPU")
    both.add_argument("--profile", choices=tuple(PROFILES), default=None, help=profile_help)
    amd64 = commands.add_parser("verify-amd64")
    amd64.add_argument("--profiles", nargs="+", choices=tuple(PROFILES), default=None,
                       help="ARM64 profiles to verify (default: native armv8-baseline armv8-compact)")
    amd64.add_argument("--adv-run", type=Path)
    amd64.add_argument("--wine", type=Path)
    amd64.add_argument("--exe", type=Path)
    amd64.add_argument("--seconds", type=int, default=60)
    amd64.add_argument("--expect-exit", type=int, default=0)
    amd64.add_argument("--cargo", action="store_true",
                       help="run Cargo AMD64 JIT unit tests across the selected ARM64 profiles")
    amd64.add_argument("--package", default="adv-cpu-a64")
    amd64.add_argument("--filter", default="amd64")
    amd64.add_argument("--out", type=Path)
    return parser


def main(argv: list[str]) -> int:
    args = build_parser().parse_args(argv)
    if args.command == "verify-amd64":
        return verify_amd64_command(args)
    if shutil.which(probes.COMPILER) is None:
        sys.exit(f"{probes.COMPILER} is not on PATH (docs/building.md)")
    if args.command == "gate":
        return gate(args)
    scenarios = load(args.tree, args.gpu)
    if args.names:
        scenarios = {n: scenarios[n] for n in args.names}
    results = run_all(scenarios, args.adv_run, args.wine, profile=args.profile)
    if args.out:
        args.out.write_text(json.dumps(results, indent=1))
    ok = True
    suffix = f" [{args.profile}]" if args.profile is not None else ""
    for name, result in results.items():
        floor_errors = check_floors(name, scenarios[name], result) if result["passed"] else []
        passed = result["passed"] and not floor_errors
        ok = ok and passed
        print(f"{'ok  ' if passed else 'FAIL'}  {name}{suffix} (exit {result['exit']}, {result['stop']})")
        for error in floor_errors:
            print(f"FAIL  {error}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
