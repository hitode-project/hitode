import io
import os
import struct
import unittest
from unittest import mock
import tempfile
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from import_ordinals import DATA_ABI_DIR, DEFAULT_X86_OUTPUT, generate, imports, is_within, main


def archive(flags=0, ordinal=17, symbol=b"_Example@12", machine=0x14c):
    payload = symbol + b"\0EXAMPLE.dll\0"
    body = struct.pack("<HHHHIIHH", 0, 0xffff, 0, machine, 0, len(payload), ordinal, flags) + payload
    header = b"example/        " + b"0           " + b"0     " + b"0     " + b"0       "
    header += f"{len(body):<10}".encode() + b"`\n"
    return b"!<arch>\n" + header + body + (b"\n" if len(body) & 1 else b"")


class ImportTests(unittest.TestCase):
    def test_ordinal_not_name_hint(self):
        self.assertEqual(list(imports(archive())), [("example.dll", 17, "Example")])
        self.assertEqual(list(imports(archive(flags=4))), [])
        self.assertEqual(list(imports(archive(flags=1))), [])

    def test_c_symbol_underscore_is_removed_once(self):
        self.assertEqual(list(imports(archive(symbol=b"__stricmp")))[0][2], "_stricmp")

    def test_truncated_member_is_rejected(self):
        with self.assertRaises(ValueError):
            list(imports(archive()[:-4]))

    def test_xinput_uses_official_library_name_and_records_provenance(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            modules = root / "modules.txt"
            modules.write_text("# no stem-named libraries\n", encoding="utf-8")
            (root / "xinput.lib").write_bytes(archive(ordinal=2, symbol=b"_XInputGetState@8"))
            output = generate(root, modules)
            self.assertIn("# xinput.lib SHA256 ", output)
            self.assertIn("example.dll\t2\tXInputGetState\n", output)

    def test_amd64_short_imports_match_machine_and_keep_undecorated_names(self):
        amd64 = archive(ordinal=5, symbol=b"_stricmp", machine=0x8664)
        self.assertEqual(list(imports(amd64, arch="x86")), [])
        self.assertEqual(list(imports(amd64, arch="amd64")), [("example.dll", 5, "_stricmp")])
        self.assertEqual(list(imports(archive(), arch="amd64")), [])

    def test_amd64_cli_requires_isolated_output_path(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            modules = root / "modules.txt"
            modules.write_text("# empty\n", encoding="utf-8")
            (root / "xinput.lib").write_bytes(archive(ordinal=2, symbol=b"XInputGetState", machine=0x8664))
            with mock.patch("import_ordinals.generate") as mock_generate:
                stderr = io.StringIO()
                with redirect_stderr(stderr), self.assertRaises(SystemExit) as missing:
                    main(["--sdk-dir", str(root), "--modules", str(modules), "--arch", "amd64"])
                self.assertNotEqual(missing.exception.code, 0)
                self.assertIn("--output is required for --arch amd64", stderr.getvalue())
                mock_generate.assert_not_called()

                symlink_dir = root / "abi-link"
                symlink_dir.symlink_to(DATA_ABI_DIR)
                ext_file_link = root / "ordinals-link.tsv"
                ext_file_link.symlink_to(DEFAULT_X86_OUTPUT)
                ext_dangling_link = root / "dangling-ordinals-link.tsv"
                ext_dangling_link.symlink_to(DATA_ABI_DIR / "nonexistent-amd64.tsv")
                all_blocked = [
                    DEFAULT_X86_OUTPUT,
                    DATA_ABI_DIR / "amd64-ordinals.tsv",
                    DATA_ABI_DIR / ".." / "abi" / "import-ordinals.tsv",
                    DATA_ABI_DIR / "sub" / "nested.tsv",
                    symlink_dir / "amd64-ordinals.tsv",
                    symlink_dir / "nested" / "amd64-ordinals.tsv",
                    ext_file_link,
                    ext_dangling_link,
                ]
                # Uppercase alias (DATA/ABI on case-insensitive APFS/NTFS) must be caught via samefile.
                upper_alias = DATA_ABI_DIR.parents[1] / "DATA" / "ABI"
                if upper_alias.exists() and os.path.samefile(upper_alias, DATA_ABI_DIR):
                    self.assertTrue(is_within(upper_alias / "import-ordinals.tsv", DATA_ABI_DIR))
                    self.assertTrue(is_within(upper_alias / "new-sub" / "amd64.tsv", DATA_ABI_DIR))
                    all_blocked.append(upper_alias / "import-ordinals.tsv")
                    all_blocked.append(upper_alias / "new-sub" / "amd64.tsv")
                for blocked in all_blocked:
                    stderr = io.StringIO()
                    with redirect_stderr(stderr), self.assertRaises(SystemExit) as err:
                        main(["--sdk-dir", str(root), "--modules", str(modules), "--arch", "amd64",
                              "--output", str(blocked)])
                    self.assertNotEqual(err.exception.code, 0)
                    self.assertIn("refusing to target pinned x86 directory data/abi", stderr.getvalue())
                    mock_generate.assert_not_called()
            out_path = root / "amd64-ordinals.tsv"
            with redirect_stdout(io.StringIO()):
                main(["--sdk-dir", str(root), "--modules", str(modules), "--arch", "amd64",
                      "--output", str(out_path)])
            self.assertIn("example.dll\t2\tXInputGetState\n", out_path.read_text(encoding="utf-8"))

    def test_arm64_only_or_empty_sdk_input_is_rejected_under_amd64(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            modules = root / "modules.txt"
            modules.write_text("# empty\n", encoding="utf-8")
            # Empty SDK directory (zero matching ordinals) fails.
            with self.assertRaises(ValueError):
                generate(root, modules, arch="amd64")
            # ARM64-only (0xAA64) import library under --arch amd64 must fail rather than emit header-only output.
            (root / "xinput.lib").write_bytes(archive(ordinal=2, symbol=b"XInputGetState", machine=0xAA64))
            with self.assertRaisesRegex(ValueError, "0xaa64"):
                generate(root, modules, arch="amd64")


if __name__ == "__main__":
    unittest.main()
