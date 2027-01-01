"""Test export metadata projection using authored PE and API-set byte layouts."""
import io
from pathlib import Path
import struct
import tempfile
import unittest
from unittest import mock
from contextlib import redirect_stderr
import os
from system_exports import DEFAULT_X86_OUTPUT_DIR, PE, main, targets_directory


def fixture(machine=0x014C):
    data = bytearray(0x5000)
    data[:2] = b"MZ"
    word = lambda at, value: struct.pack_into("<I", data, at, value)
    short = lambda at, value: struct.pack_into("<H", data, at, value)
    word(0x3C, 0x80)
    data[0x80:0x84] = b"PE\0\0"
    short(0x84, machine)
    short(0x86, 4)
    short(0x94, 224)
    short(0x98, 0x10B)
    word(0x98 + 96, 0x2000)
    word(0x98 + 100, 0x200)
    for index, (name, rva, flags) in enumerate([
            (b".edata", 0x2000, 0x40000000), (b".text", 0x3000, 0x60000000),
            (b".data", 0x4000, 0xC0000000), (b".apiset", 0x1000, 0x40000000)]):
        at = 0x178 + index * 40
        data[at:at + len(name)] = name
        for offset, value in [(8, 4096), (12, rva), (16, 4096), (20, rva), (36, flags)]:
            word(at + offset, value)
    for offset, value in [(16, 7), (20, 3), (24, 3), (28, 0x2040), (32, 0x2050), (36, 0x2060)]:
        word(0x2000 + offset, value)
    for index, (name, target) in enumerate([(b"Code", 0x3000), (b"Data", 0x4000), (b"Forward", 0x2100)]):
        at = 0x2080 + index * 16
        data[at:at + len(name) + 1] = name + b"\0"
        word(0x2040 + index * 4, target)
        word(0x2050 + index * 4, at)
        short(0x2060 + index * 2, index)
    data[0x2100:0x2100 + 13] = b"OTHER.Target\0"
    return data


def pe64_fixture(machine=0x8664):
    data = fixture(machine=machine)
    struct.pack_into("<H", data, 0x94, 240)
    struct.pack_into("<H", data, 0x98, 0x20B)
    struct.pack_into("<II", data, 0x98 + 96, 0, 0)
    struct.pack_into("<II", data, 0x98 + 112, 0x2000, 0x200)
    # Shift section headers by 16 bytes for the larger PE32+ optional header.
    sections = bytes(data[0x178:0x178 + 4 * 40])
    data[0x188:0x188 + 4 * 40] = sections
    return data


class SystemExportTests(unittest.TestCase):
    def test_names_ordinals_kinds_and_forwarders_only(self):
        self.assertEqual(PE(fixture()).exports(), [
            (7, "Code", "code", ""), (8, "Data", "data", ""),
            (9, "Forward", "forwarder", "OTHER.Target")])

    def test_api_set_hash_prefix_and_importer_override(self):
        data = fixture()
        section = bytearray(4096)
        word = lambda at, value: struct.pack_into("<I", section, at, value)
        for at, value in [(0, 6), (4, 4096), (12, 1), (16, 32), (32 + 4, 256),
                          (32 + 8, 0), (32 + 12, 0), (32 + 16, 64), (32 + 20, 2)]:
            word(at, value)
        cursor = 256
        def text(at, length_at, value):
            nonlocal cursor
            encoded = value.encode("utf-16-le")
            word(at, cursor)
            word(length_at, len(encoded))
            section[cursor:cursor + len(encoded)] = encoded
            cursor += len(encoded)
        text(36, 40, "api-ms-test-l1-1-8")
        word(44, len("api-ms-test-l1-1".encode("utf-16-le")))
        text(64 + 12, 64 + 16, "kernel32.dll")
        text(84 + 4, 84 + 8, "kernel32.dll")
        text(84 + 12, 84 + 16, "kernelbase.dll")
        data[0x1000:0x2000] = section
        self.assertEqual(PE(data).api_sets(), {"api-ms-test-l1-1": {
            "": "kernel32.dll", "kernel32.dll": "kernelbase.dll"}})

    def test_malformed_and_pe64_exports_are_rejected(self):
        data = fixture()
        struct.pack_into("<H", data, 0x98, 0x20B)
        with self.assertRaises(ValueError):
            PE(data).exports()
        with self.assertRaises(ValueError):
            PE(fixture(machine=0x8664)).exports()
        with self.assertRaises(ValueError):
            PE(b"invalid")

    def test_pe64_exports_decode_when_amd64_is_requested(self):
        self.assertEqual(PE(pe64_fixture()).exports(arch="amd64"), [
            (7, "Code", "code", ""), (8, "Data", "data", ""),
            (9, "Forward", "forwarder", "OTHER.Target")])
        with self.assertRaises(ValueError):
            PE(fixture()).exports(arch="amd64")
        # ARM64 PE32+ (0xAA64) must be rejected under amd64.
        with self.assertRaises(ValueError):
            PE(pe64_fixture(machine=0xAA64)).exports(arch="amd64")

    def test_amd64_cli_requires_isolated_output_dir(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            with mock.patch("system_exports.project") as mock_project:
                stderr = io.StringIO()
                with redirect_stderr(stderr), self.assertRaises(SystemExit) as missing:
                    main(["--system-dir", str(root), "--api-set-schema", str(root / "apiset.dll"),
                          "--arch", "amd64"])
                self.assertNotEqual(missing.exception.code, 0)
                self.assertIn("--output-dir is required for --arch amd64", stderr.getvalue())
                mock_project.assert_not_called()

                stderr = io.StringIO()
                with redirect_stderr(stderr), self.assertRaises(SystemExit) as x86_dir:
                    main(["--system-dir", str(root), "--api-set-schema", str(root / "apiset.dll"),
                          "--arch", "amd64", "--output-dir", str(DEFAULT_X86_OUTPUT_DIR)])
                self.assertNotEqual(x86_dir.exception.code, 0)
                self.assertIn("refusing to target pinned x86 directory data/abi", stderr.getvalue())
                mock_project.assert_not_called()

                # Subdirectory, symlinked ancestor, case-insensitive alias, and individually
                # symlinked output file inside an external directory are all rejected.
                symlink_dir = root / "abi-link"
                symlink_dir.symlink_to(DEFAULT_X86_OUTPUT_DIR)
                ext_with_file_link = root / "ext-file-link"
                ext_with_file_link.mkdir()
                (ext_with_file_link / "system-exports.tsv").symlink_to(
                    DEFAULT_X86_OUTPUT_DIR / "system-exports.tsv"
                )
                ext_with_dangling_link = root / "ext-dangling-link"
                ext_with_dangling_link.mkdir()
                (ext_with_dangling_link / "system-exports-source.json").symlink_to(
                    DEFAULT_X86_OUTPUT_DIR / "nonexistent-amd64.json"
                )
                blocked_dirs = [
                    DEFAULT_X86_OUTPUT_DIR / "nested",
                    symlink_dir,
                    symlink_dir / "nested",
                    ext_with_file_link,
                    ext_with_dangling_link,
                ]
                # Uppercase alias (e.g. DATA/ABI on macOS APFS / Windows NTFS) must be blocked by filesystem identity.
                upper_alias = DEFAULT_X86_OUTPUT_DIR.parents[1] / "DATA" / "ABI"
                if upper_alias.exists() and os.path.samefile(upper_alias, DEFAULT_X86_OUTPUT_DIR):
                    self.assertTrue(targets_directory(upper_alias, DEFAULT_X86_OUTPUT_DIR))
                    self.assertTrue(targets_directory(upper_alias / "nonexistent-sub", DEFAULT_X86_OUTPUT_DIR))
                    blocked_dirs.append(upper_alias)
                    blocked_dirs.append(upper_alias / "nonexistent-sub")
                for blocked in blocked_dirs:
                    stderr = io.StringIO()
                    with redirect_stderr(stderr), self.assertRaises(SystemExit) as blocked_err:
                        main(["--system-dir", str(root), "--api-set-schema", str(root / "apiset.dll"),
                              "--arch", "amd64", "--output-dir", str(blocked)])
                    self.assertNotEqual(blocked_err.exception.code, 0)
                    self.assertIn("refusing to target pinned x86 directory data/abi", stderr.getvalue())
                    mock_project.assert_not_called()


if __name__ == "__main__":
    unittest.main()
