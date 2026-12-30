import hashlib
import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import unittest

from win64_dist import DATA, MANIFEST, MANIFEST_DIR, PINS, REQUIRED, SERVER, UNIX, WINDOWS


SCRIPT = Path(__file__).with_name("win64_dist.py")


def pe_header(machine=0x8664, magic=0x20B):
    # Format metadata only; no sections, program code or entry point.
    head = bytearray(90)
    head[:2] = b"MZ"
    struct.pack_into("<I", head, 60, 64)
    struct.pack_into("<4sH", head, 64, b"PE\0\0", machine)
    struct.pack_into("<H", head, 84, 2)
    struct.pack_into("<H", head, 88, magic)
    return head


def elf_header(kind=3, machine=62):
    head = bytearray(64)
    head[:7] = b"\x7fELF\x02\x01\x01"
    struct.pack_into("<HHI", head, 16, kind, machine, 1)
    struct.pack_into("<H", head, 52, 64)
    return head


# spec: EXEC-AMD64-71
class Win64Distribution(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name) / "wine64"
        for name in reversed(sorted(REQUIRED)):
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            if name.startswith(UNIX):
                path.write_bytes(elf_header())
            else:
                path.write_bytes(pe_header())
        self.data = self.root / DATA / "example" / "resource.txt"
        self.data.parent.mkdir(parents=True)
        self.data.write_text("synthetic packaging fixture\n", encoding="utf-8")
        self.manifest = self.root / MANIFEST_DIR / MANIFEST

    def run_cli(self, action):
        return subprocess.run(
            [sys.executable, str(SCRIPT), action, str(self.root)],
            capture_output=True,
            text=True,
            check=False,
        )

    def ok(self, action):
        result = self.run_cli(action)
        self.assertEqual(result.returncode, 0, result.stderr)

    def rejects(self, action, message):
        result = self.run_cli(action)
        self.assertEqual(result.returncode, 1, result)
        self.assertIn(message, result.stderr)

    def test_create_and_verify_cover_package_bytes_deterministically(self):
        self.ok("create")
        first = self.manifest.read_bytes()
        record = json.loads(first)
        pin = json.loads(PINS.read_text())["source"]
        self.assertEqual(record["artifact"], "hitode-wine64")
        self.assertEqual(record["wine"], pin["directory"].removeprefix("wine-"))
        self.assertEqual(record["source_archive_sha256"], pin["sha256"])
        self.assertEqual(record["guest_arch"], "x86_64")
        self.assertEqual(record["wineserver_host"], "in-process")
        files = record["files"]
        self.assertEqual(
            [item["path"] for item in files],
            sorted(REQUIRED | {self.data.relative_to(self.root).as_posix()}),
        )
        for item in files:
            contents = (self.root / item["path"]).read_bytes()
            self.assertEqual(item["bytes"], len(contents))
            self.assertEqual(item["sha256"], hashlib.sha256(contents).hexdigest())
        os.utime(self.data, (1, 1))
        self.ok("create")
        self.assertEqual(self.manifest.read_bytes(), first)
        self.ok("verify")

    def test_verify_rejects_tampering_including_data(self):
        self.ok("create")
        for path in (self.data, self.root / WINDOWS / "ntdll.dll"):
            with self.subTest(path=path.name):
                original = path.read_bytes()
                path.write_bytes(original + b"changed")
                self.rejects("verify", "inventory")
                path.write_bytes(original)
        extra = self.root / WINDOWS / "extra.dll"
        extra.write_bytes(pe_header())
        self.rejects("verify", "inventory")
        extra.unlink()
        self.ok("verify")

    def test_missing_module_and_modified_pin_fail_verification(self):
        self.ok("create")
        module = self.root / WINDOWS / "kernelbase.dll"
        contents = module.read_bytes()
        module.unlink()
        self.rejects("verify", "kernelbase.dll")
        module.write_bytes(contents)
        record = json.loads(self.manifest.read_bytes())
        record["wine"] = "99.0"
        self.manifest.write_text(json.dumps(record), encoding="utf-8")
        self.rejects("verify", "project pin")

    def test_wrong_architecture_and_truncated_headers_fail_before_manifest(self):
        for name, header, message in (
            (f"{WINDOWS}/ntdll.dll", pe_header(machine=0x14C), "AMD64 PE32+"),
            (f"{WINDOWS}/win32u.dll", pe_header(magic=0x10B), "AMD64 PE32+"),
            (f"{WINDOWS}/ntdll.dll", b"MZ", "AMD64 PE32+"),
            (f"{UNIX}/ntdll.so", elf_header(machine=183), "x86_64 ELF64"),
            (f"{UNIX}/win32u.so", elf_header(kind=2), "shared object"),
        ):
            with self.subTest(name=name, message=message):
                path = self.root / name
                original = path.read_bytes()
                path.write_bytes(header)
                self.rejects("create", message)
                self.assertFalse(self.manifest.exists())
                path.write_bytes(original)

    def test_external_server_when_present_is_checked(self):
        server = self.root / SERVER
        server.parent.mkdir(parents=True, exist_ok=True)
        server.write_bytes(elf_header(machine=183))
        self.rejects("create", "x86_64 ELF64")
        self.assertFalse(self.manifest.exists())
        server.write_bytes(elf_header(kind=2))
        server.chmod(0o755)
        self.ok("create")
        record = json.loads(self.manifest.read_text())
        self.assertEqual(record["wineserver_host"], "linux-x86_64")
        server.chmod(0o644)
        self.rejects("create", "missing executable bit")

    def test_symlinks_are_rejected_in_package_and_manifest_directories(self):
        outside = self.root.parent / "outside"
        outside.mkdir()
        payload = outside / "resource.txt"
        payload.write_text("stay untouched", encoding="utf-8")
        self.data.unlink()
        self.data.symlink_to(payload)
        self.rejects("create", "not a link")
        self.data.unlink()
        self.data.parent.rmdir()
        self.data.parent.symlink_to(outside, target_is_directory=True)
        self.rejects("create", "not a link")
        self.data.parent.unlink()
        (self.root / MANIFEST_DIR).symlink_to(outside, target_is_directory=True)
        self.rejects("create", "not a link")
        self.assertFalse((outside / MANIFEST).exists())
        self.assertEqual(payload.read_text(), "stay untouched")


if __name__ == "__main__":
    unittest.main()
