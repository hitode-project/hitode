"""Exercise the local acceptance wrapper without compiling or using a remote."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


TOOLS = Path(__file__).resolve().parent


@unittest.skipUnless(os.name == "posix" and shutil.which("bash"), "requires Bash on Unix")
class Arm64CheckTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        cpu = self.root / "tools/cpu"
        cpu.mkdir(parents=True)
        for name in ("arm64-check.sh", "acceptance.py", "strict_baseline.txt"):
            shutil.copyfile(TOOLS / name, cpu / name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.stub("uname", 'printf "%s\\n" "$TEST_HOST"')
        self.stub("rustc", 'printf "rustc fixture\\n"')
        self.stub(
            "git",
            '''printf '%s\\n' "$*" >> git.log
case "$*" in
  'rev-parse --show-toplevel') pwd ;;
  'fetch -q origin'|'checkout -q --detach HEAD') ;;
  'rev-parse -q --verify origin/HEAD^{commit}') exit 1 ;;
  'rev-parse HEAD') printf 'test-commit\\n' ;;
  *) exit 99 ;;
esac''',
        )
        self.stub(
            "cargo",
            '''printf 'test result: ok. 2 passed; 0 failed; 0 ignored\\n'
if [ "$TEST_CARGO_STATUS" -ne 0 ]; then
  echo "error: could not execute another test binary" >&2
fi
exit "$TEST_CARGO_STATUS"''',
        )

    def stub(self, name, body):
        path = self.bin / name
        path.write_text(f"#!/bin/sh\n{body}\n", encoding="utf-8")
        path.chmod(0o755)

    def run_check(self, host, cargo_status=0):
        env = dict(
            os.environ,
            PATH=f"{self.bin}{os.pathsep}{os.environ['PATH']}",
            TEST_HOST=host,
            TEST_CARGO_STATUS=str(cargo_status),
            TMPDIR=str(self.root),
        )
        env.pop("ARM64_CHECK_TOOLS", None)
        return subprocess.run(
            ["bash", "tools/cpu/arm64-check.sh", "HEAD", "logs"],
            cwd=self.root, env=env, capture_output=True, text=True, timeout=10,
        )

    def test_unsupported_host_does_not_touch_checkout(self):
        result = self.run_check("Linux x86_64")
        self.assertEqual(result.returncode, 2, result)
        self.assertIn("Linux x86_64", result.stderr)
        self.assertFalse((self.root / "git.log").exists())
        self.assertFalse((self.root / "logs").exists())

    def test_cargo_failure_rejects_even_when_judges_accept_partial_log(self):
        result = self.run_check("Linux aarch64", cargo_status=101)
        self.assertNotEqual(result.returncode, 0, result)
        self.assertIn("exit 101", result.stderr)
        for name in ("plain", "strict"):
            summary = (self.root / f"logs/{name}.summary").read_text(encoding="utf-8")
            self.assertTrue(summary.endswith("\naccepted\n"), summary)
        overall = (self.root / "logs/overall.summary").read_text(encoding="utf-8")
        self.assertEqual(overall, "cargo exit: 101\nNOT accepted\n")

    def test_native_host_checks_accept_a_complete_run(self):
        for host in ("Linux aarch64", "Darwin arm64"):
            with self.subTest(host=host):
                result = self.run_check(host)
                self.assertEqual(result.returncode, 0, result)
                environment = (self.root / "logs/environment.txt").read_text(encoding="utf-8")
                self.assertIn(host, environment)
                overall = (self.root / "logs/overall.summary").read_text(encoding="utf-8")
                self.assertEqual(overall, "cargo exit: 0\naccepted\n")


if __name__ == "__main__":
    unittest.main()
