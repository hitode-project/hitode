"""Checks for the frozen native Windows AMD64 exit oracle."""
from contextlib import redirect_stdout
import io
import json
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import win64_import_probe as imports
import win64_windows_oracle as oracle


TOOL = Path(__file__).with_name("win64_windows_oracle.py")


class FrozenTable(unittest.TestCase):
    def test_import_pair_and_windows_exits_are_frozen(self):
        imports = oracle.FIXTURE_BY_PATH["imports/win64_imports.exe"]
        dll = oracle.FIXTURE_BY_PATH["imports/hitodelink.dll"]
        self.assertEqual(imports.windows_exit, 47)
        self.assertEqual(
            imports.sha256,
            "d060ff0415890618e3345b5c800086e3b62ffad3dc14fc71e6469723e20bfc15",
        )
        self.assertEqual(imports.companion, "imports/hitodelink.dll")
        self.assertIsNone(dll.windows_exit)
        self.assertEqual(
            dll.sha256,
            "bec51281740cbb2699c754bc379fb0f702ff2782e3899f276949875e39edc1db",
        )
        self.assertEqual(
            oracle.FIXTURE_BY_PATH["compiler/win64_stack_frame.exe"].windows_exit, 5741548,
        )
        self.assertEqual(len(oracle.FIXTURES), 19)
        flags = oracle.FIXTURE_BY_PATH["isa/win64_isa_flags.exe"]
        self.assertEqual(flags.windows_exit, 1073749888)
        self.assertEqual(
            flags.sha256,
            "5f351044aaf1c1a2927b06bab26f0e955b2fce991d1d7c1124ad505921ef214e",
        )
        self.assertTrue(flags.interpreter)
        self.assertTrue(flags.jit)

    def test_import_bearing_images_run_on_the_interpreter_and_jit(self):
        expected = {
            "abi/win64_integer_abi.exe": 0,
            "abi/win64_integer_abi-mismatch.exe": 73,
            "abi/win64_score_sum.exe": 76,
            "abi/win64_weighted_score.exe": 18,
            "abi/win64_clip_coordinates.exe": 13,
            "imports/win64_imports.exe": 47,
        }
        for path, windows_exit in expected.items():
            image = oracle.FIXTURE_BY_PATH[path]
            self.assertEqual(image.windows_exit, windows_exit)
            self.assertTrue(image.interpreter)
            self.assertTrue(image.jit)
        clang = oracle.FIXTURE_BY_PATH["compiler/win64_score_sum.exe"]
        self.assertTrue(clang.interpreter)
        self.assertTrue(clang.jit)


class Judgment(unittest.TestCase):
    def test_guest_exit_must_equal_the_frozen_windows_exit(self):
        errors = oracle.judge_backend(
            "imports/win64_imports.exe",
            "interpreter",
            {"stop_reason": "guest_exit", "guest_exit_code": 0},
            0,
            47,
        )
        self.assertTrue(any("frozen Windows exit 47" in error for error in errors))

    def test_matching_interpreter_and_jit_is_not_a_windows_match(self):
        report = {"stop_reason": "guest_exit", "guest_exit_code": 76}
        errors = oracle.judge_pair(
            "compiler/win64_score_sum.exe", report, 76, report, 76, 13,
        )
        self.assertTrue(any("not the frozen Windows exit 13" in error for error in errors))
        matched = oracle.judge_pair(
            "compiler/win64_score_sum.exe",
            {"stop_reason": "guest_exit", "guest_exit_code": 76},
            76,
            {"stop_reason": "guest_exit", "guest_exit_code": 76},
            76,
            76,
        )
        self.assertEqual(matched, [])

    def test_required_jit_rejects_missing_or_inconsistent_evidence(self):
        interp = {"backend": "interpreter", "stop_reason": "guest_exit", "guest_exit_code": 0}
        for backend, native, total in (
            ("interpreter", 1, 2), ("jit", 0, 2), ("jit", -1, 2), ("jit", 3, 2),
            ("jit", True, 2), ("jit", 1, True), ("jit", "1", 2), ("jit", 1, None),
        ):
            report = dict(interp, backend=backend, native_instructions=native, instructions=total)
            with self.subTest(report=report):
                self.assertTrue(oracle.judge_pair("probe", interp, 0, report, 0, 0, require_jit=True))
        self.assertTrue(oracle.judge_pair("probe", interp, 0, None, None, 0, require_jit=True))

    def test_stack_frame_compares_the_full_windows_process_exit(self):
        errors = oracle.judge_backend(
            "compiler/win64_stack_frame.exe",
            "interpreter",
            {"stop_reason": "guest_exit", "guest_exit_code": 5741548},
            236,
            5741548,
        )
        self.assertEqual(errors, [])
        truncated = oracle.judge_backend(
            "compiler/win64_stack_frame.exe",
            "interpreter",
            {"stop_reason": "guest_exit", "guest_exit_code": 236},
            236,
            5741548,
        )
        self.assertTrue(truncated)

    def test_isa_flags_compares_the_full_windows_process_exit(self):
        errors = oracle.judge_backend(
            "isa/win64_isa_flags.exe",
            "interpreter",
            {"stop_reason": "guest_exit", "guest_exit_code": 1073749888},
            128,
            1073749888,
        )
        self.assertEqual(errors, [])
        truncated = oracle.judge_backend(
            "isa/win64_isa_flags.exe",
            "interpreter",
            {"stop_reason": "guest_exit", "guest_exit_code": 128},
            128,
            1073749888,
        )
        self.assertTrue(truncated)

    def test_table_verdict_uses_the_same_judgment_as_the_command(self):
        report = {"stop_reason": "guest_exit", "guest_exit_code": 47}
        self.assertEqual(oracle.format_cell(report, 47, 47), "47 match")
        self.assertEqual(oracle.format_cell(report, 1, 47), "47 mismatch")
        self.assertTrue(oracle.judge_backend("imports/win64_imports.exe", "jit", report, 1, 47))


class Build(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if (platform.system() != "Linux" or platform.machine() != "x86_64"
                or not all(shutil.which(tool) for tool in (
                    "gcc", "clang", "as", "ld", "objcopy",
                    "x86_64-w64-mingw32-as", "x86_64-w64-mingw32-ld",
                ))
                or not imports.mingw_kernel32_available()):
            raise unittest.SkipTest(
                "rebuilding the frozen fixtures requires x86-64 Linux tools "
                "and the MinGW-w64 kernel32 import library"
            )
        if "i386pep" not in subprocess.check_output(["ld", "-V"], text=True):
            raise unittest.SkipTest("linker lacks i386pep")

    def test_rebuild_matches_the_frozen_hashes(self):
        with tempfile.TemporaryDirectory() as tmp:
            result = subprocess.run(
                [sys.executable, str(TOOL), "--build", "--output-dir", tmp],
                text=True, capture_output=True, timeout=90,
            )
            self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
            self.assertIn("Verified 19 fixture hashes", result.stdout)
            oracle.verify_hashes(Path(tmp))

    def test_relative_output_dir_is_resolved_from_the_caller(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            result = subprocess.run(
                [sys.executable, str(TOOL), "--build", "--output-dir", "out"],
                cwd=work, text=True, capture_output=True, timeout=90,
            )
            self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
            oracle.verify_hashes(work / "out")
            self.assertFalse((oracle.ROOT / "out").exists())


class Cli(unittest.TestCase):
    def test_require_jit_separates_exit_agreement_from_native_work(self):
        # Exercise argument parsing, hash checks, runner invocation and table/exit judgment.
        # This synthetic runner reports evidence; it does not execute a guest.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner = root / "report-runner"
            runner.write_text(
                f"#!{sys.executable}\n"
                "import json, pathlib, sys\n"
                "def arg(name): return sys.argv[sys.argv.index(name) + 1]\n"
                "report = json.loads(pathlib.Path(arg('--exe')).read_text())\n"
                "if arg('--backend') == 'interpreter': report['backend'] = 'interpreter'\n"
                "pathlib.Path(arg('--report')).write_text(json.dumps(report))\n"
                "sys.exit(report['guest_exit_code'])\n"
            )
            runner.chmod(0o700)
            probe = root / "sample.json"
            for backend, native, require, success in (
                ("interpreter", 0, False, True), ("interpreter", 0, True, False),
                ("jit", 0, True, False), ("jit", 1, True, True),
            ):
                with self.subTest(backend=backend, native=native, require=require):
                    probe.write_text(json.dumps({
                        "backend": backend, "native_instructions": native, "instructions": 12,
                        "stop_reason": "guest_exit", "guest_exit_code": 7,
                    }))
                    fixture = oracle.Fixture(probe.name, oracle.digest(probe), 7, True, True)
                    argv = [str(TOOL), "--fixtures", str(root), "--adv-run", str(runner)]
                    if require:
                        argv.append("--require-jit")
                    out = io.StringIO()
                    with patch.object(oracle, "FIXTURES", (fixture,)), patch.object(sys, "argv", argv), redirect_stdout(out):
                        if success:
                            oracle.main()
                        else:
                            with self.assertRaisesRegex(SystemExit, "native JIT execution not observed"):
                                oracle.main()
                    evidence = "native observed" if native else "no native evidence"
                    self.assertIn(f"7 match ({evidence})", out.getvalue())

    def test_require_jit_without_a_runner_is_rejected(self):
        result = subprocess.run(
            [sys.executable, str(TOOL), "--require-jit"],
            text=True, capture_output=True, timeout=10,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--require-jit needs --adv-run", result.stderr)


if __name__ == "__main__":
    unittest.main()
