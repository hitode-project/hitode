"""The scenario gate's judgment, on recorded results."""
import io
import json
import sys
import tempfile
import types
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run  # noqa: E402
import work  # noqa: E402


def scenario(spec, digest="d", min_counters=None, steady_min=None):
    data = {"spec": spec, "digest": digest}
    if min_counters is not None:
        data["min"] = min_counters
    if steady_min is not None:
        data["steady"] = {"min": steady_min}
    return data


def result(passed=True, outputs=None, steady=None, levels=None, min_counters=None, steady_min=None):
    return {"passed": passed, "exit": 0 if passed else 64, "stop": "guest_exit",
            "outputs": outputs or {"out.bin": "a"}, "steady": steady or {}, "levels": levels or {},
            "min": min_counters or {}, "steady_min": steady_min or {}}


def judge(base, head, base_on_base, base_on_head, changed_on_base=None, changed_on_head=None, again=None):
    changed_on_head = changed_on_head or {}
    return run.judge(base, head, {
        "base_on_base": base_on_base,
        "base_on_head": base_on_head,
        "changed_on_base": changed_on_base or {},
        "changed_on_head": changed_on_head,
        "changed_again": again if again is not None else changed_on_head,
    })


class Judge(unittest.TestCase):
    def test_unchanged_behavior_passes(self):
        base = {"s": scenario(["GFX-1"])}
        self.assertEqual(judge(base, base, {"s": result()}, {"s": result()}), [])

    def test_a_base_scenario_failing_on_head_fails(self):
        base = {"s": scenario(["GFX-1"])}
        failures = judge(base, base, {"s": result()}, {"s": result(False)})
        self.assertIn("passed on base, fails on head", failures[0])

    def test_an_unclaimed_output_change_fails(self):
        base = {"s": scenario(["GFX-1"])}
        failures = judge(base, base, {"s": result()}, {"s": result(outputs={"out.bin": "b"})})
        self.assertIn("no claiming scenario", failures[0])

    def test_a_new_scenario_failing_on_base_claims_its_spec(self):
        base = {"s": scenario(["GFX-1"])}
        head = {"s": base["s"], "t": scenario(["GFX-1"])}
        failures = judge(base, head, {"s": result()}, {"s": result(outputs={"out.bin": "b"})},
                         changed_on_base={"t": result(False)}, changed_on_head={"t": result()})
        self.assertEqual(failures, [])

    def test_a_claim_covers_only_its_own_spec(self):
        base = {"s": scenario(["MEDIA-1"])}
        head = {"s": base["s"], "t": scenario(["GFX-1"])}
        failures = judge(base, head, {"s": result()}, {"s": result(False)},
                         changed_on_base={"t": result(False)}, changed_on_head={"t": result()})
        self.assertIn("passed on base, fails on head", failures[0])

    def test_weakening_a_scenario_claims_nothing(self):
        # The edited scenario passes on both builds, so it is no flip and the
        # base version still judges head.
        base = {"s": scenario(["GFX-1"])}
        head = {"s": scenario(["GFX-1"], digest="weaker")}
        failures = judge(base, head, {"s": result()}, {"s": result(False)},
                         changed_on_base={"s": result()}, changed_on_head={"s": result()})
        self.assertIn("passed on base, fails on head", failures[0])

    def test_rewriting_a_scenario_for_new_semantics_claims_it(self):
        base = {"s": scenario(["GFX-1"])}
        head = {"s": scenario(["GFX-1"], digest="new rule")}
        failures = judge(base, head, {"s": result()}, {"s": result(False)},
                         changed_on_base={"s": result(False)}, changed_on_head={"s": result()})
        self.assertEqual(failures, [])

    def test_a_claim_takes_the_spec_from_the_base_version(self):
        base = {"s": scenario(["GFX-1"]), "u": scenario(["MEDIA-1"])}
        head = {"s": scenario(["GFX-1", "MEDIA-1"], digest="retagged"), "u": base["u"]}
        failures = judge(base, head, {"s": result(), "u": result()},
                         {"s": result(False), "u": result(False)},
                         changed_on_base={"s": result(False)}, changed_on_head={"s": result()})
        self.assertEqual(len(failures), 1)
        self.assertIn("u: passed on base", failures[0])

    def test_a_removed_scenario_still_judges_head(self):
        base = {"s": scenario(["GFX-1"])}
        failures = judge(base, {}, {"s": result()}, {"s": result(False)})
        self.assertIn("passed on base, fails on head", failures[0])

    def test_steady_rates_never_rise_even_when_claimed(self):
        base = {"s": scenario(["A64-1"])}
        head = {"s": base["s"], "t": scenario(["A64-1"])}
        failures = judge(base, head, {"s": result(steady={"accesses": 0.0})},
                         {"s": result(steady={"accesses": 3.0})},
                         changed_on_base={"t": result(False)}, changed_on_head={"t": result()})
        self.assertIn("steady accesses rose", failures[0])

    def test_steady_rates_may_fall(self):
        base = {"s": scenario(["A64-1"])}
        self.assertEqual(judge(base, base, {"s": result(steady={"accesses": 3.0})},
                               {"s": result(steady={"accesses": 0.0})}), [])

    def test_negative_steady_baseline_clamps_to_zero(self):
        base = {"s": scenario(["A64-1"])}
        self.assertEqual(judge(base, base, {"s": result(steady={"helper_exits": -0.125})},
                               {"s": result(steady={"helper_exits": 0.0})}), [])
        failures = judge(base, base, {"s": result(steady={"helper_exits": -0.125})},
                         {"s": result(steady={"helper_exits": 0.125})})
        self.assertIn("steady helper_exits rose", failures[0])

    def test_levels_never_rise_beyond_their_slack(self):
        base = {"s": scenario(["A64-1"])}
        mib = 1 << 20
        self.assertEqual(judge(base, base, {"s": result(levels={"peak_rss": 335 * mib})},
                               {"s": result(levels={"peak_rss": 340 * mib})}), [])
        failures = judge(base, base, {"s": result(levels={"peak_rss": 335 * mib})},
                         {"s": result(levels={"peak_rss": 565 * mib})})
        self.assertIn("levels peak_rss rose", failures[0])

    def test_a_nondeterministic_scenario_cannot_enter(self):
        head = {"t": scenario(["GFX-1"])}
        failures = judge({}, head, {}, {}, changed_on_base={"t": result(False)},
                         changed_on_head={"t": result()}, again={"t": result(outputs={"out.bin": "c"})})
        self.assertIn("differ between two head runs", failures[0])

    def test_unstable_steady_or_level_counters_cannot_enter_or_claim(self):
        base = {"s": scenario(["A64-1"])}
        head = {"s": base["s"], "t": scenario(["A64-1"])}
        failures = judge(
            base, head,
            {"s": result()}, {"s": result(False)},
            changed_on_base={"t": result(False)},
            changed_on_head={"t": result(steady={"owner_retired": 200.0})},
            again={"t": result(steady={"owner_retired": 260.0})},
        )
        self.assertEqual(len(failures), 2)
        self.assertIn("steady owner_retired differs between two head runs", failures[0])
        self.assertIn("s: passed on base", failures[1])

        failures = judge(
            {}, {"t": scenario(["A64-1"])}, {}, {},
            changed_on_base={"t": result(False)},
            changed_on_head={"t": result(levels={"peak_heap_bytes": 100.0})},
            again={"t": result(levels={"peak_heap_bytes": 120.0})},
        )
        self.assertIn("levels peak_heap_bytes differs between two head runs", failures[0])

    def test_a_new_scenario_must_pass_on_head(self):
        head = {"t": scenario(["GFX-1"])}
        failures = judge({}, head, {}, {}, changed_on_base={"t": result(False)},
                         changed_on_head={"t": result(False)})
        self.assertIn("fails on head", failures[0])

    def test_floor_invariants_must_hold_on_head(self):
        base = {"s": scenario(["A64-1"], min_counters={"split_proofs": 1}, steady_min={"splits": 0.5})}
        self.assertEqual(
            judge(
                base, base,
                {"s": result(min_counters={"split_proofs": 1}, steady_min={"splits": 1.0})},
                {"s": result(min_counters={"split_proofs": 1}, steady_min={"splits": 0.75})},
            ),
            [],
        )
        failures = judge(
            base, base,
            {"s": result(min_counters={"split_proofs": 1}, steady_min={"splits": 1.0})},
            {"s": result(min_counters={"split_proofs": 0}, steady_min={"splits": 0.25})},
        )
        self.assertEqual(len(failures), 2)
        self.assertIn("split_proofs fell below 1.000", failures[0])
        self.assertIn("steady splits fell below 0.500", failures[1])

    def test_new_scenario_floor_must_hold_on_both_head_runs(self):
        head = {"t": scenario(["A64-1"], steady_min={"splits": 0.5})}
        failures = judge(
            {}, head, {}, {},
            changed_on_base={"t": result(False)},
            changed_on_head={"t": result(steady_min={"splits": 1.0})},
            again={"t": result(steady_min={"splits": 0.0})},
        )
        self.assertIn("steady splits fell below 0.500", failures[0])
        self.assertIn("second head run", failures[0])

    def test_counters_parses_fp_diagnostics_fields(self):
        report = {
            "a64_diagnostics": (
                "Diagnostics { first_visits: 1, split: SplitCounts { splits: 2 }, "
                "fp: FpDiagnostics { fpcr_writes: 4, fpsr_reads: 7, fpsr_folds: 3, "
                "fpsr_isolations: 1, fp_speculation_failures: 5, fp_speculation_replays: 4, "
                "fp_replayed_instructions: 18, fp_validation_failures: 2, fp_versions: 6, "
                "fp_version_misses: 9, fp_version_joins: 1, fp_opt_spills: 3, "
                "fp_opt_vector_spills: 2, fp_opt_spill_cells: 4, fp_fast_completions: 12, "
                "fp_vector_strips: 10 } } "
                "tier1 versions region_speculation 0x00401000=[failures 5, replays 4, "
                "replayed_instructions 18, validation_failures 2]"
            ),
            "compilations": 3,
        }
        got = run.counters(report)
        expected = {
            "fpcr_writes": 4,
            "fpsr_reads": 7,
            "fpsr_folds": 3,
            "fpsr_isolations": 1,
            "fp_speculation_failures": 5,
            "fp_speculation_replays": 4,
            "fp_replayed_instructions": 18,
            "fp_validation_failures": 2,
            "fp_versions": 6,
            "fp_version_misses": 9,
            "fp_version_joins": 1,
            "fp_opt_spills": 3,
            "fp_opt_vector_spills": 2,
            "fp_opt_spill_cells": 4,
            "fp_fast_completions": 12,
            "fp_vector_strips": 10,
            "compilations": 3,
        }
        for key, value in expected.items():
            self.assertEqual(got.get(key), value, key)


class Work(unittest.TestCase):
    def test_site_counts_exclude_addresses_outside_the_kernel(self):
        counts = work.site_counts(
            " access 0x00401000=3 access 0x7b080000=6"
            " interpreter 0x00401004 HostFault=1 interpreter 0x00401008 OperandFault=2",
            [(0x401000, 0x401010)],
        )
        self.assertEqual(counts, {"accesses": 3, "faults": 3})

    def test_split_choice_uses_pace_and_helper_availability(self):
        self.assertEqual(work.split_choice(10000, 25, 100.0, 20000, 0, 0, 0, 2000000, 2),
                         (0, 0))
        self.assertEqual(work.split_choice(10000, 25, 100.0, 20000, 0, 0, 0, 900000, 2),
                         (1, 1250))
        self.assertEqual(work.split_choice(10000, 25, 100.0, 20000, 0, 0, 0, 100000, 2),
                         (2, 834))
        self.assertEqual(work.split_choice(10000, 25, 100.0, 20000, 0, 0, 0, 100000, 0),
                         (0, 0))

    def test_resident_trips_falls_back_to_backedge_without_tier1_counts(self):
        self.assertEqual(work.resident_trips(1440, 2, 1375, None), 1375)
        self.assertEqual(work.resident_trips(1440, 2, 0, None), 0)

    def test_resident_trips_prices_backedge_entries(self):
        # 65 warmup calls ran both rows in Tier-1 (130), 1375 calls ran Row 0 in Tier-1.
        self.assertEqual(work.resident_trips(1440, 2, 1375, 1505), 1375)

    def test_resident_trips_prices_direct_entries(self):
        # 65 warmup calls ran both rows in Tier-1 (128), 1375 calls entered resident directly.
        self.assertEqual(work.resident_trips(1440, 2, 1375, 128), 2750)
        # Steady delta across 8 iterations (1440 -> 2880 calls) credits all 2880 rows.
        low = work.resident_trips(1440, 2, 1375, 128)
        high = work.resident_trips(2880, 2, 2815, 128)
        self.assertEqual(high - low, 2880)

    def test_resident_trips_prices_mixed_direct_and_backedge_entries(self):
        # 65 warmup calls (130) + 375 backedge calls (375) + 1000 direct calls (0).
        self.assertEqual(work.resident_trips(1440, 2, 1375, 505), 1000 * 2 + 375)


class Profiles(unittest.TestCase):
    def test_profile_env_construction_for_cross_gen_arm64_profiles(self):
        base = {
            "PATH": "/usr/bin",
            "ADV_HOST_FEATURES": "-afp",
            "ADV_A64_COMPACT_WINDOW": "tight",
        }

        native_env = run.build_env(base, profile="native")
        self.assertEqual(native_env["PATH"], "/usr/bin")
        self.assertEqual(native_env["ADV_AUDIO_MUTE_DEVICE"], "1")
        self.assertNotIn("ADV_HOST_FEATURES", native_env)
        self.assertNotIn("ADV_A64_COMPACT_WINDOW", native_env)

        baseline_env = run.build_env(base, profile="armv8-baseline", jit_map_dir=Path("jit-out"))
        self.assertEqual(
            baseline_env["ADV_HOST_FEATURES"],
            "-afp,-flagm2,-flagm,-lse,-lse2,-rcpc",
        )
        self.assertNotIn("ADV_A64_COMPACT_WINDOW", baseline_env)
        self.assertEqual(baseline_env["ADV_AUDIO_MUTE_DEVICE"], "1")
        self.assertEqual(baseline_env["ADV_JIT_MAP_DIR"], "jit-out")

        compact_env = run.build_env(base, profile="armv8-compact")
        self.assertEqual(
            compact_env["ADV_HOST_FEATURES"],
            "-afp,-flagm2,-flagm,-lse,-lse2,-rcpc",
        )
        self.assertEqual(compact_env["ADV_A64_COMPACT_WINDOW"], "1")
        self.assertEqual(compact_env["ADV_AUDIO_MUTE_DEVICE"], "1")

    def test_report_tagging_for_profiles_and_legacy_custom_env(self):
        self.assertEqual(
            run.profile_report_tag("native", run.build_env({}, profile="native")),
            {"profile": "native", "profile_env": {}},
        )
        self.assertEqual(
            run.profile_report_tag("armv8-baseline", run.build_env({}, profile="armv8-baseline")),
            {
                "profile": "armv8-baseline",
                "profile_env": {"ADV_HOST_FEATURES": "-afp,-flagm2,-flagm,-lse,-lse2,-rcpc"},
            },
        )
        self.assertEqual(
            run.profile_report_tag("armv8-compact", run.build_env({}, profile="armv8-compact")),
            {
                "profile": "armv8-compact",
                "profile_env": {
                    "ADV_HOST_FEATURES": "-afp,-flagm2,-flagm,-lse,-lse2,-rcpc",
                    "ADV_A64_COMPACT_WINDOW": "1",
                },
            },
        )
        # No --profile and clean host env tags as native with no overrides.
        self.assertEqual(
            run.profile_report_tag(None, run.build_env({}, profile=None)),
            {"profile": "native", "profile_env": {}},
        )
        # Legacy manual env override without --profile stays preserved and tagged as custom.
        legacy_env = run.build_env({"ADV_HOST_FEATURES": "-afp"}, profile=None)
        self.assertEqual(legacy_env["ADV_HOST_FEATURES"], "-afp")
        self.assertEqual(
            run.profile_report_tag(None, legacy_env),
            {"profile": "custom", "profile_env": {"ADV_HOST_FEATURES": "-afp"}},
        )

    def test_execute_and_run_one_pass_profile_env_and_tag_results(self):
        seen_envs = []

        class FakeProcess:
            pid = 4242
            returncode = 0

            def kill(self):
                pass

        def fake_popen(command, stdout, stderr, env):
            seen_envs.append(dict(env))
            report_path = Path(command[command.index("--report") + 1])
            report_path.write_text(json.dumps({
                "stop_reason": "guest_exit",
                "guest_exit_code": 0,
                "compilations": 4,
            }))
            return FakeProcess()

        usage = types.SimpleNamespace(ru_maxrss=1024)
        sample_scenario = {"spec": ["A64-ISA-4"], "exe": "demo.exe", "seconds": 5}
        clean_env = {k: v for k, v in run.os.environ.items() if k not in run.PROFILE_ENV_KEYS}

        # Isolate caller env (including ADV_HOST_FEATURES and ADV_A64_COMPACT_WINDOW)
        # so native/profile assertions hold regardless of shell overrides.
        with (
            mock.patch.object(run, "build"),
            mock.patch.object(run.subprocess, "Popen", side_effect=fake_popen),
            mock.patch.object(run.os, "wait4", return_value=(4242, 0, usage)),
            mock.patch.dict(run.os.environ, clean_env, clear=True),
        ):
            res_clean_default = run.run_one(sample_scenario, Path("adv-run"), Path("wine"))
            res_compact = run.run_one(sample_scenario, Path("adv-run"), Path("wine"), profile="armv8-compact")

        # Also verify explicit --profile native clears polluted caller overrides,
        # while profile=None preserves caller-supplied legacy overrides.
        polluted_env = {
            **clean_env,
            "ADV_HOST_FEATURES": "-afp",
            "ADV_A64_COMPACT_WINDOW": "tight",
        }
        with (
            mock.patch.object(run, "build"),
            mock.patch.object(run.subprocess, "Popen", side_effect=fake_popen),
            mock.patch.object(run.os, "wait4", return_value=(4242, 0, usage)),
            mock.patch.dict(run.os.environ, polluted_env, clear=True),
        ):
            res_native = run.run_one(sample_scenario, Path("adv-run"), Path("wine"), profile="native")
            # Backward-compatible 3-argument invocation without profile.
            res_legacy = run.run_one(sample_scenario, Path("adv-run"), Path("wine"))

        self.assertTrue(res_clean_default["passed"])
        self.assertEqual(res_clean_default["profile"], "native")
        self.assertEqual(res_clean_default["profile_env"], {})
        self.assertNotIn("ADV_HOST_FEATURES", seen_envs[0])
        self.assertNotIn("ADV_A64_COMPACT_WINDOW", seen_envs[0])

        self.assertTrue(res_compact["passed"])
        self.assertEqual(res_compact["profile"], "armv8-compact")
        self.assertEqual(
            res_compact["profile_env"],
            {
                "ADV_HOST_FEATURES": "-afp,-flagm2,-flagm,-lse,-lse2,-rcpc",
                "ADV_A64_COMPACT_WINDOW": "1",
            },
        )
        self.assertEqual(seen_envs[1]["ADV_HOST_FEATURES"], "-afp,-flagm2,-flagm,-lse,-lse2,-rcpc")
        self.assertEqual(seen_envs[1]["ADV_A64_COMPACT_WINDOW"], "1")

        self.assertTrue(res_native["passed"])
        self.assertEqual(res_native["profile"], "native")
        self.assertEqual(res_native["profile_env"], {})
        self.assertNotIn("ADV_HOST_FEATURES", seen_envs[2])
        self.assertNotIn("ADV_A64_COMPACT_WINDOW", seen_envs[2])

        self.assertTrue(res_legacy["passed"])
        self.assertEqual(res_legacy["profile"], "custom")
        self.assertEqual(
            res_legacy["profile_env"],
            {"ADV_HOST_FEATURES": "-afp", "ADV_A64_COMPACT_WINDOW": "tight"},
        )
        self.assertEqual(seen_envs[3]["ADV_HOST_FEATURES"], "-afp")
        self.assertEqual(seen_envs[3]["ADV_A64_COMPACT_WINDOW"], "tight")

        # Build failures still carry profile metadata cleanly under isolated env.
        with (
            mock.patch.object(run, "build", side_effect=RuntimeError("compile failed")),
            mock.patch.dict(run.os.environ, polluted_env, clear=True),
        ):
            err_res = run.run_one(sample_scenario, Path("adv-run"), Path("wine"), profile="armv8-baseline")
        self.assertFalse(err_res["passed"])
        self.assertEqual(err_res["stop"], "error")
        self.assertEqual(err_res["profile"], "armv8-baseline")
        self.assertEqual(
            err_res["profile_env"],
            {"ADV_HOST_FEATURES": "-afp,-flagm2,-flagm,-lse,-lse2,-rcpc"},
        )

    def test_invalid_profile_is_rejected_in_api_and_cli(self):
        for bad in ("", "armv9", "armv8", "NATIVE", "armv8-unknown"):
            with self.assertRaises(ValueError) as ctx:
                run.resolve_profile(bad)
            self.assertIn("armv8-baseline", str(ctx.exception))
            self.assertIn("armv8-compact", str(ctx.exception))
            self.assertIn("native", str(ctx.exception))

        with self.assertRaises(ValueError):
            run.build_env({}, profile="bogus")
        with self.assertRaises(ValueError):
            run.run_one({"exe": "a.exe"}, Path("adv-run"), Path("wine"), profile="bogus")
        with self.assertRaises(ValueError):
            run.run_sets({}, Path("wine"), profile="bogus")
        with self.assertRaises(ValueError):
            run.judge({}, {}, {}, profile="bogus")

        parser = run.build_parser()
        for argv in (
            ["run", "--adv-run", "bin", "--wine", "dist", "--profile", "bogus"],
            [
                "gate",
                "--base-tree", "b", "--base-bin", "bb",
                "--head-tree", "h", "--head-bin", "hb",
                "--wine", "dist", "--profile", "bogus",
            ],
        ):
            stderr = io.StringIO()
            with redirect_stderr(stderr), self.assertRaises(SystemExit) as exit_ctx:
                parser.parse_args(argv)
            self.assertEqual(exit_ctx.exception.code, 2)
            self.assertIn("invalid choice: 'bogus'", stderr.getvalue())

    def test_cli_backward_compatibility_and_profile_judge_tagging(self):
        parser = run.build_parser()
        legacy_run = parser.parse_args([
            "run", "--adv-run", "bin", "--wine", "dist", "--tree", "t", "--out", "o.json", "--gpu", "s1", "s2",
        ])
        self.assertEqual(legacy_run.command, "run")
        self.assertIsNone(legacy_run.profile)
        self.assertTrue(legacy_run.gpu)
        self.assertEqual(legacy_run.names, ["s1", "s2"])

        profiled_run = parser.parse_args([
            "run", "--adv-run", "bin", "--wine", "dist", "--profile", "armv8-baseline",
        ])
        self.assertEqual(profiled_run.profile, "armv8-baseline")

        legacy_gate = parser.parse_args([
            "gate",
            "--base-tree", "b", "--base-bin", "bb",
            "--head-tree", "h", "--head-bin", "hb",
            "--wine", "dist",
        ])
        self.assertEqual(legacy_gate.command, "gate")
        self.assertIsNone(legacy_gate.profile)

        profiled_gate = parser.parse_args([
            "gate",
            "--base-tree", "b", "--base-bin", "bb",
            "--head-tree", "h", "--head-bin", "hb",
            "--wine", "dist", "--profile", "armv8-compact",
        ])
        self.assertEqual(profiled_gate.profile, "armv8-compact")

        # Profiled judge prefixes failures cleanly while default judge preserves exact messages.
        base = {"s": scenario(["A64-ISA-4"])}
        untagged = run.judge(base, base, {
            "base_on_base": {"s": result()},
            "base_on_head": {"s": result(False)},
            "changed_on_base": {},
            "changed_on_head": {},
            "changed_again": {},
        })
        self.assertTrue(untagged[0].startswith("s: passed on base"))
        tagged = run.judge(base, base, {
            "base_on_base": {"s": result()},
            "base_on_head": {"s": result(False)},
            "changed_on_base": {},
            "changed_on_head": {},
            "changed_again": {},
        }, profile="armv8-compact")
        self.assertTrue(tagged[0].startswith("[armv8-compact] s: passed on base"))

        # End-to-end main("run", ... --out ...) writes tagged JSON cleanly.
        with tempfile.TemporaryDirectory(prefix="adv-scenario-test-") as tmp:
            out_path = Path(tmp) / "out.json"
            fake_scenarios = {"s1": {"spec": ["A64-ISA-4"], "exe": "s1.exe"}}
            fake_results = {
                "s1": {
                    "passed": True, "exit": 0, "stop": "guest_exit",
                    "outputs": {}, "counters": {}, "levels": {}, "min": {},
                    "profile": "armv8-baseline",
                    "profile_env": {"ADV_HOST_FEATURES": "-afp,-flagm2,-flagm,-lse,-lse2,-rcpc"},
                },
            }
            stdout = io.StringIO()
            with (
                redirect_stdout(stdout),
                mock.patch.object(run.shutil, "which", return_value="/usr/bin/gcc"),
                mock.patch.object(run, "load", return_value=fake_scenarios),
                mock.patch.object(run, "run_all", return_value=fake_results) as mock_run_all,
            ):
                rc = run.main([
                    "run", "--adv-run", "bin", "--wine", "dist",
                    "--profile", "armv8-baseline", "--out", str(out_path),
                ])
            self.assertEqual(rc, 0)
            self.assertIn("s1 [armv8-baseline]", stdout.getvalue())
            mock_run_all.assert_called_once_with(
                fake_scenarios, Path("bin"), Path("dist"), profile="armv8-baseline",
            )
            saved = json.loads(out_path.read_text())
            self.assertEqual(saved["s1"]["profile"], "armv8-baseline")
            self.assertEqual(
                saved["s1"]["profile_env"],
                {"ADV_HOST_FEATURES": "-afp,-flagm2,-flagm,-lse,-lse2,-rcpc"},
            )

            # End-to-end gate(...) threads profile through run_sets, output JSON, and summary.
            gate_out = Path(tmp) / "gate.json"
            base_s = {"s1": scenario(["A64-ISA-4"])}
            gate_runs = {
                "base_on_base": {"s1": {**result(), "profile": "armv8-compact", "profile_env": run.PROFILES["armv8-compact"]}},
                "base_on_head": {"s1": {**result(), "profile": "armv8-compact", "profile_env": run.PROFILES["armv8-compact"]}},
                "changed_on_head": {},
                "changed_again": {},
                "changed_on_base": {},
            }
            gate_args = parser.parse_args([
                "gate",
                "--base-tree", tmp, "--base-bin", "bb",
                "--head-tree", tmp, "--head-bin", "hb",
                "--wine", "dist", "--profile", "armv8-compact", "--out", str(gate_out),
            ])
            gate_stdout = io.StringIO()
            with (
                redirect_stdout(gate_stdout),
                mock.patch.object(run, "load", return_value=base_s),
                mock.patch.object(run, "unknown_specs", return_value=[]),
                mock.patch.object(run, "run_sets", return_value=gate_runs) as mock_run_sets,
            ):
                gate_rc = run.gate(gate_args)
            self.assertEqual(gate_rc, 0)
            self.assertIn("scenarios [armv8-compact]", gate_stdout.getvalue())
            self.assertIn("ok    every base scenario holds on head [armv8-compact]", gate_stdout.getvalue())
            self.assertEqual(mock_run_sets.call_args.kwargs["profile"], "armv8-compact")
            saved_gate = json.loads(gate_out.read_text())
            self.assertEqual(saved_gate["base_on_head"]["s1"]["profile"], "armv8-compact")


class Amd64Profiles(unittest.TestCase):
    def test_resolve_profiles_and_amd64_profile_env(self):
        self.assertEqual(
            run.resolve_profiles(None),
            ["native", "armv8-baseline", "armv8-compact"],
        )
        self.assertEqual(
            run.resolve_profiles(["armv8-compact", "native", "armv8-compact"]),
            ["armv8-compact", "native"],
        )
        with self.assertRaises(ValueError):
            run.resolve_profiles([])
        with self.assertRaises(ValueError):
            run.resolve_profiles(["native", "bogus"])

        polluted = {
            "PATH": "/usr/bin",
            "ADV_HOST_FEATURES": "-afp",
            "ADV_A64_COMPACT_WINDOW": "tight",
        }
        native_env = run.amd64_profile_env(polluted, profile="native")
        self.assertNotIn("ADV_HOST_FEATURES", native_env)
        self.assertNotIn("ADV_A64_COMPACT_WINDOW", native_env)
        self.assertEqual(native_env["ADV_AUDIO_MUTE_DEVICE"], "1")
        self.assertEqual(native_env["ADV_HOST_FEATURES_REPORT"], "1")

        baseline_env = run.amd64_profile_env(polluted, profile="armv8-baseline")
        self.assertEqual(baseline_env["ADV_HOST_FEATURES"], run.ARMV8_BASELINE_FEATURES)
        self.assertNotIn("ADV_A64_COMPACT_WINDOW", baseline_env)
        self.assertEqual(baseline_env["ADV_HOST_FEATURES_REPORT"], "1")

        compact_env = run.amd64_profile_env(polluted, profile="armv8-compact")
        self.assertEqual(compact_env["ADV_HOST_FEATURES"], run.ARMV8_BASELINE_FEATURES)
        self.assertEqual(compact_env["ADV_A64_COMPACT_WINDOW"], "1")
        self.assertEqual(compact_env["ADV_HOST_FEATURES_REPORT"], "1")

    def test_scenario_commands_supports_amd64_compiler_and_validates_headers(self):
        with tempfile.TemporaryDirectory(prefix="adv-amd64-build-") as tmp:
            src = Path(tmp) / "guest64.c"
            src.write_text(
                "/* Build: x86_64-w64-mingw32-gcc -O2 -o guest64.exe guest64.c */\n"
                "int main(void) { return 0; }\n"
            )
            outputs, errors = run.scenario_commands(src, arch="amd64")
            self.assertEqual(errors, [])
            self.assertEqual(
                outputs,
                [("guest64.exe", ["x86_64-w64-mingw32-gcc", "-O2", "-o", "guest64.exe", "guest64.c"])],
            )

            wrong = Path(tmp) / "wrong.c"
            wrong.write_text(
                "/* Build: i686-w64-mingw32-gcc -O2 -o wrong.exe wrong.c */\n"
                "int main(void) { return 0; }\n"
            )
            _, wrong_errors = run.scenario_commands(wrong, arch="amd64")
            self.assertTrue(any("x86_64-w64-mingw32-gcc" in err for err in wrong_errors))

            with self.assertRaises(ValueError):
                run.scenario_commands(src, arch="arm64")

    def test_verify_amd64_exe_runs_all_profiles_and_judges_parity(self):
        seen_commands = []
        seen_envs = []

        class FakeProcess:
            pid = 9001

            def kill(self):
                pass

        def fake_popen(command, stdout, stderr, env):
            seen_commands.append(list(command))
            seen_envs.append(dict(env))
            report_path = Path(command[command.index("--report") + 1])
            report_path.write_text(json.dumps({
                "guest_arch": "amd64",
                "stop_reason": "guest_exit",
                "guest_exit_code": 0,
                "host_features": env.get("ADV_HOST_FEATURES", "native"),
            }))
            return FakeProcess()

        usage = types.SimpleNamespace(ru_maxrss=2048)
        polluted = {
            "PATH": "/usr/bin",
            "ADV_HOST_FEATURES": "-afp",
            "ADV_A64_COMPACT_WINDOW": "tight",
        }
        with (
            mock.patch.object(run.subprocess, "Popen", side_effect=fake_popen),
            mock.patch.object(run.os, "wait4", return_value=(9001, 0, usage)),
        ):
            results = run.verify_amd64_exe(
                Path("adv-run"),
                Path("wine-unified"),
                Path("guest64.exe"),
                seconds=15,
                base_env=polluted,
            )

        self.assertEqual(list(results.keys()), ["native", "armv8-baseline", "armv8-compact"])
        self.assertEqual(run.judge_amd64_profiles(results, expect_exit=0), [])
        self.assertEqual(len(seen_commands), 3)
        for cmd in seen_commands:
            self.assertIn("--headless", cmd)
            self.assertIn("--exe", cmd)
            self.assertEqual(cmd[cmd.index("--exe") + 1], "guest64.exe")

        self.assertNotIn("ADV_HOST_FEATURES", seen_envs[0])
        self.assertNotIn("ADV_A64_COMPACT_WINDOW", seen_envs[0])
        self.assertEqual(seen_envs[1]["ADV_HOST_FEATURES"], run.ARMV8_BASELINE_FEATURES)
        self.assertNotIn("ADV_A64_COMPACT_WINDOW", seen_envs[1])
        self.assertEqual(seen_envs[2]["ADV_HOST_FEATURES"], run.ARMV8_BASELINE_FEATURES)
        self.assertEqual(seen_envs[2]["ADV_A64_COMPACT_WINDOW"], "1")
        for env in seen_envs:
            self.assertEqual(env["ADV_HOST_FEATURES_REPORT"], "1")
            self.assertEqual(env["ADV_AUDIO_MUTE_DEVICE"], "1")

    def test_judge_amd64_profiles_catches_failures_wrong_arch_and_divergence(self):
        self.assertEqual(run.judge_amd64_profiles({}), ["no ARM64 verification profiles were run"])

        diverged = {
            "native": {"passed": True, "exit": 0, "stop": "guest_exit", "guest_arch": "amd64"},
            "armv8-baseline": {"passed": True, "exit": 7, "stop": "guest_exit", "guest_arch": "amd64"},
            "armv8-compact": {"passed": False, "exit": 1, "stop": "guest_failure", "guest_arch": "amd64"},
        }
        failures = run.judge_amd64_profiles(diverged, expect_exit=None)
        self.assertEqual(len(failures), 2)
        self.assertIn("[armv8-baseline] outcome (7, 'guest_exit') diverged from [native]", failures[0])
        self.assertIn("[armv8-compact] AMD64 run failed", failures[1])

        wrong_arch = {
            "native": {"passed": True, "exit": 0, "stop": "guest_exit", "guest_arch": "x86"},
        }
        arch_failures = run.judge_amd64_profiles(wrong_arch, expect_exit=0)
        self.assertEqual(len(arch_failures), 1)
        self.assertIn("expected guest_arch 'amd64'", arch_failures[0])

    def test_verify_amd64_cargo_and_cli_modes_work_without_mingw32(self):
        seen = []

        def fake_run(command, cwd, env, capture_output, text):
            seen.append((list(command), dict(env)))
            return types.SimpleNamespace(returncode=0, stdout="ok", stderr="")

        with mock.patch.object(run.subprocess, "run", side_effect=fake_run):
            results = run.verify_amd64_cargo(
                profiles=["native", "armv8-baseline", "armv8-compact"],
                package="adv-cpu-a64",
                filter_name="amd64",
                base_env={"PATH": "/usr/bin", "ADV_HOST_FEATURES": "-afp"},
            )
        self.assertEqual(run.judge_amd64_profiles(results, expect_exit=None), [])
        self.assertEqual(len(seen), 3)
        self.assertEqual(
            seen[0][0],
            ["cargo", "test", "-p", "adv-cpu-a64", "--lib", "--locked", "amd64"],
        )
        self.assertNotIn("ADV_HOST_FEATURES", seen[0][1])
        self.assertEqual(seen[1][1]["ADV_HOST_FEATURES"], run.ARMV8_BASELINE_FEATURES)
        self.assertEqual(seen[2][1]["ADV_A64_COMPACT_WINDOW"], "1")

        # CLI `verify-amd64 --cargo` and `--exe` do not require i686-w64-mingw32-gcc on PATH.
        with tempfile.TemporaryDirectory(prefix="adv-amd64-cli-") as tmp:
            out_path = Path(tmp) / "amd64.json"
            stdout = io.StringIO()
            with (
                redirect_stdout(stdout),
                mock.patch.object(run.shutil, "which", return_value=None),
                mock.patch.object(run, "verify_amd64_cargo", return_value=results) as mock_cargo,
            ):
                rc = run.main([
                    "verify-amd64", "--cargo",
                    "--profiles", "native", "armv8-baseline", "armv8-compact",
                    "--out", str(out_path),
                ])
            self.assertEqual(rc, 0)
            self.assertIn("amd64 [native]", stdout.getvalue())
            self.assertIn("amd64 [armv8-baseline]", stdout.getvalue())
            self.assertIn("amd64 [armv8-compact]", stdout.getvalue())
            mock_cargo.assert_called_once_with(
                profiles=["native", "armv8-baseline", "armv8-compact"],
                package="adv-cpu-a64",
                filter_name="amd64",
            )
            saved = json.loads(out_path.read_text())
            self.assertEqual(saved["armv8-compact"]["profile"], "armv8-compact")

            exe_results = {
                "native": {
                    "passed": True, "exit": 0, "stop": "guest_exit", "guest_arch": "amd64",
                    "profile": "native", "profile_env": {},
                },
                "armv8-baseline": {
                    "passed": True, "exit": 0, "stop": "guest_exit", "guest_arch": "amd64",
                    "profile": "armv8-baseline", "profile_env": run.PROFILES["armv8-baseline"],
                },
            }
            exe_stdout = io.StringIO()
            with (
                redirect_stdout(exe_stdout),
                mock.patch.object(run.shutil, "which", return_value=None),
                mock.patch.object(run, "verify_amd64_exe", return_value=exe_results) as mock_exe,
            ):
                rc = run.main([
                    "verify-amd64",
                    "--adv-run", "adv-run", "--wine", "wine-unified", "--exe", "guest64.exe",
                    "--profiles", "native", "armv8-baseline",
                ])
            self.assertEqual(rc, 0)
            mock_exe.assert_called_once_with(
                Path("adv-run"), Path("wine-unified"), Path("guest64.exe"),
                profiles=["native", "armv8-baseline"],
                seconds=60,
                expect_exit=0,
            )

            with self.assertRaises(SystemExit):
                run.main(["verify-amd64", "--cargo", "--exe", "guest64.exe"])
            with self.assertRaises(SystemExit):
                run.main(["verify-amd64", "--exe", "guest64.exe"])


if __name__ == "__main__":
    unittest.main()
