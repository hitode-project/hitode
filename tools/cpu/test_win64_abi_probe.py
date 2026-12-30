"""Record-check CLI for the project's authored score_sum fixture."""
import json
from hashlib import sha256
from pathlib import Path
import platform
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest


TOOL = Path(__file__).with_name("win64_abi_probe.py")


class RecordedResult(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if (platform.system() != "Linux" or platform.machine() != "x86_64"
                or not all(shutil.which(tool) for tool in ("gcc", "objcopy", "ld"))):
            raise unittest.SkipTest("building the reference requires x86-64 Linux and GNU binutils")
        if "i386pep" not in subprocess.check_output(["ld", "-V"], text=True):
            raise unittest.SkipTest("linker lacks i386pep")
        cls.build_dir = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.build_dir.cleanup)
        cls.pe = Path(cls.build_dir.name) / "score_sum.exe"
        subprocess.run([sys.executable, str(TOOL), "--calculation", "score_sum",
                        "--output", str(cls.pe)], check=True, capture_output=True)
        data = cls.pe.read_bytes()
        cls.digest = sha256(data).hexdigest()
        pe_offset, = struct.unpack_from("<I", data, 0x3c)
        cls.entry = 0x140000000 + struct.unpack_from("<I", data, pe_offset + 40)[0]

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.report = Path(directory.name) / "result.json"
        self.result = dict(backend="interpreter", guest_arch="amd64", guest_exit_code=76,
                           guest_entry=self.entry, instructions=10, stop_reason="guest_exit")
        self.report.write_text(json.dumps(self.result))

    def check(self, digest=None, status=76):
        # No tools on PATH: this path reads evidence and never invokes the guest or compiler.
        return subprocess.run([sys.executable, str(TOOL), "--calculation", "score_sum",
                               "--check-result", str(self.pe), digest or self.digest,
                               str(self.report), str(status)], env={"PATH": ""},
                              text=True, capture_output=True)

    def test_valid_report_and_hash(self):
        self.assertEqual(self.check(digest=self.digest.upper()).returncode, 0)

    def test_wrong_fixture_or_host_exit(self):
        self.assertIn("SHA-256 differs", self.check(digest="0" * 64).stderr)
        self.assertIn("exited 0, expected 76", self.check(status=0).stderr)

    def test_missing_or_mismatched_report(self):
        self.report.unlink()
        self.assertIn("cannot read adv-run report", self.check().stderr)
        for key, bad in (("guest_entry", self.entry + 1), ("guest_exit_code", 0),
                         ("stop_reason", "time_limit"), ("backend", "jit"), ("instructions", 0)):
            with self.subTest(key=key):
                self.report.write_text(json.dumps({**self.result, key: bad}))
                self.assertNotEqual(self.check().returncode, 0)


if __name__ == "__main__":
    unittest.main()
