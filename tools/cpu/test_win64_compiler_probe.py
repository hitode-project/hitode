"""Checks for the paired AMD64 compiler probe runner."""
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
import unittest

import win64_compiler_probe as probe


TOOL = Path(__file__).with_name("win64_compiler_probe.py")


class Judgment(unittest.TestCase):
    def test_interpreter_must_match_expected(self):
        case = probe.CASE_BY_NAME["score_sum"]
        errors = probe.judge_row(
            case, {"outcome": "mismatch", "exit": 0}, {"outcome": "unsupported", "exit": None},
        )
        self.assertTrue(any("interpreter" in error for error in errors))

    def test_jit_baseline_and_improvement(self):
        rcx = probe.CASE_BY_NAME["adjust_rcx"]
        self.assertEqual(
            probe.judge_row(
                rcx, {"outcome": "pass", "exit": 1}, {"outcome": "pass", "exit": 1},
            ),
            [],
        )
        rsp = probe.CASE_BY_NAME["adjust_rsp56"]
        self.assertEqual(
            probe.judge_row(
                rsp, {"outcome": "pass", "exit": 56}, {"outcome": "pass", "exit": 56},
            ),
            [],
        )
        score = probe.CASE_BY_NAME["score_sum"]
        self.assertEqual(
            probe.judge_row(
                score, {"outcome": "pass", "exit": 76}, {"outcome": "pass", "exit": 76},
            ),
            [],
        )
        remaining = probe.Case(
            "later_simd", score.source, "entry", 76, "c", jit_baseline="unsupported",
        )
        self.assertEqual(
            probe.judge_row(
                remaining, {"outcome": "pass", "exit": 76},
                {"outcome": "unsupported", "exit": None},
            ),
            [],
        )
        improved = probe.judge_row(
            remaining, {"outcome": "pass", "exit": 76}, {"outcome": "pass", "exit": 76},
        )
        self.assertTrue(any("update the recorded baseline" in error for error in improved))

    def test_host_without_jit_keeps_interpreter_check(self):
        case = probe.CASE_BY_NAME["sse2_abi"]
        self.assertEqual(
            probe.judge_row(
                case, {"outcome": "pass", "exit": 0},
                {"outcome": "host_unsupported", "exit": None},
            ),
            [],
        )


class Classification(unittest.TestCase):
    def test_unsupported_baseline_uses_the_stop_reason(self):
        matched = probe.interpret_run(
            {"stop_reason": "unsupported_instruction", "guest_exit_code": None},
            1, "unrelated diagnostic", 76,
        )
        self.assertEqual(matched["outcome"], "unsupported")
        missing = probe.interpret_run({}, 1, "AMD64 unsupported instruction", 76)
        self.assertEqual(missing["outcome"], "failed")
        other = probe.interpret_run(
            {"stop_reason": "memory_fault", "guest_exit_code": None},
            1, "AMD64 unsupported instruction", 76,
        )
        self.assertEqual(other["outcome"], "memory_fault")
        host = probe.interpret_run(
            {}, 1, "AMD64 JIT requires a supported AArch64 host", 76,
        )
        self.assertEqual(host["outcome"], "host_unsupported")

    def test_pass_requires_the_low_eight_bit_host_exit(self):
        passed = probe.interpret_run(
            {"stop_reason": "guest_exit", "guest_exit_code": 5741548},
            236, "", 5741548,
        )
        self.assertEqual(passed["outcome"], "pass")
        disagreed = probe.interpret_run(
            {"stop_reason": "guest_exit", "guest_exit_code": 76},
            1, "", 76,
        )
        self.assertEqual(disagreed["outcome"], "host_mismatch")
        case = probe.CASE_BY_NAME["score_sum"]
        errors = probe.judge_row(
            case, disagreed, {"outcome": "pass", "exit": 76},
        )
        self.assertTrue(any("interpreter" in error for error in errors))


class Cli(unittest.TestCase):
    def test_require_jit_without_a_runner_is_rejected(self):
        result = subprocess.run(
            [sys.executable, str(TOOL), "--require-jit"],
            text=True, capture_output=True, timeout=10,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--require-jit needs --adv-run", result.stderr)


class Build(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if (platform.system() != "Linux" or platform.machine() != "x86_64"
                or not all(shutil.which(tool) for tool in ("clang", "as", "ld", "objcopy"))):
            raise unittest.SkipTest("building the compiler probes requires x86-64 Linux tools")
        if "i386pep" not in subprocess.check_output(["ld", "-V"], text=True):
            raise unittest.SkipTest("linker lacks i386pep")

    def test_builds_each_import_free_fixture(self):
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp)
            result = subprocess.run(
                [sys.executable, str(TOOL), "--output-dir", str(output)],
                text=True, capture_output=True, timeout=60,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            for case in probe.CASES:
                pe = output / f"win64_{case.name}.exe"
                optional, entry = probe.fixture_layout(pe.read_bytes())
                self.assertEqual(entry, 0x1000)
                self.assertFalse(any(pe.read_bytes()[optional + 112:optional + 240]))
            self.assertIn("adjust_rcx", result.stdout)
            self.assertIn("not run", result.stdout)


if __name__ == "__main__":
    unittest.main()
