from contextlib import redirect_stdout
from io import StringIO
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from win64_startup import CASES, PASS, run, verdict


class StartupContract(unittest.TestCase):
    def test_wine64_results_require_the_exact_guest_exit_and_matching_host_status(self):
        good = dict(personality="wine64", stop_reason="guest_exit", guest_exit_code=PASS)
        self.assertIsNone(verdict(good, PASS & 255))
        for field, value in (("personality", "console"), ("stop_reason", "time_limit"),
                             ("guest_exit_code", PASS & 255), ("guest_exit_code", True)):
            with self.subTest(field=field, value=value):
                self.assertIsNotNone(verdict({**good, field: value}, PASS & 255))
        self.assertIsNotNone(verdict(good, 0))
        self.assertIsNotNone(verdict(None, 0))

    def test_one_timed_out_probe_does_not_mask_later_results(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for case in CASES:
                (root / f"{case}.exe").write_bytes(b"synthetic test placeholder")
            attempts, workdirs = [], set()
            log = StringIO()

            def fixture_runner(argv, cwd, timeout):
                case = Path(argv[argv.index("--exe") + 1]).stem
                attempts.append(case)
                self.assertNotIn(cwd, workdirs)
                workdirs.add(cwd)
                self.assertEqual(Path(argv[argv.index("--wine-prefix") + 1]), cwd / "prefix")
                self.assertEqual(Path(argv[argv.index("--wine") + 1]), root / "wine")
                if case == CASES[0]:
                    raise subprocess.TimeoutExpired(argv, timeout)
                report = Path(argv[argv.index("--report") + 1])
                report.write_text(json.dumps(dict(personality="wine64", stop_reason="guest_exit",
                                                  guest_exit_code=PASS)))
                return subprocess.CompletedProcess(argv, PASS & 255)

            with redirect_stdout(log), patch("win64_startup.subprocess.run", fixture_runner):
                self.assertEqual(run(root, root / "runner", root / "wine"), 1)
            self.assertEqual(attempts, list(CASES))
            self.assertIn("host timeout", log.getvalue())
            self.assertEqual(log.getvalue().count(": pass"), len(CASES) - 1)
