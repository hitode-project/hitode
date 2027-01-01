"""Tests for dual-arch ABI layout verification and metadata generator contracts."""
from contextlib import redirect_stderr, redirect_stdout
import io
from pathlib import Path
import tempfile
import unittest

import check_gfx_layout


ABI_DIR = Path(__file__).resolve().parent


class GfxLayoutAndMetadataArchTests(unittest.TestCase):
    def test_amd64_layout_check_rejects_default_and_mismatched_x86_inputs(self):
        # Calling --arch amd64 without explicit inputs must fail rather than checking x86 files.
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as missing:
            check_gfx_layout.main(["--arch", "amd64"])
        self.assertNotEqual(missing.exception.code, 0)

        # Passing pinned x86 inputs under --arch amd64 must fail on header mismatch.
        with self.assertRaises(SystemExit):
            check_gfx_layout.check(
                check_gfx_layout.DATA / "gfx-layout.tsv",
                structs_path=check_gfx_layout.DATA / "structs.rs",
                arch="amd64",
            )

    def test_amd64_layout_check_verifies_matching_amd64_records(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            structs = root / "structs.rs"
            structs.write_text(
                "// Generated from pinned Windows.Win32.winmd, amd64 (LLP64).\n"
                "// Graphics records.\n"
                "const _: () = assert!(core::mem::size_of::<SAMPLE_DESC>() == 16);\n"
                "const _: () = assert!(core::mem::align_of::<SAMPLE_DESC>() == 8);\n"
                "const _: () = assert!(core::mem::offset_of!(SAMPLE_DESC, ptr) == 0);\n"
                "const _: () = assert!(core::mem::offset_of!(SAMPLE_DESC, flags) == 8);\n",
                encoding="utf-8",
            )
            layout = root / "gfx-layout-amd64.tsv"
            layout.write_text(
                "# amd64 Windows records from the SDK/MinGW sizeof, alignof and offsetof probe.\n"
                "SAMPLE_DESC\tsize\t16\n"
                "SAMPLE_DESC\talign\t8\n"
                "SAMPLE_DESC\tptr\t0\n"
                "SAMPLE_DESC\tflags\t8\n",
                encoding="utf-8",
            )
            stdout = io.StringIO()
            with redirect_stdout(stdout):
                check_gfx_layout.main(["--arch", "amd64", "--structs", str(structs), str(layout)])
            self.assertIn("Verified 1 amd64 records", stdout.getvalue())

            # `# arch: amd64` header format is also accepted when records are non-empty.
            alt_layout = root / "gfx-layout-amd64-alt.tsv"
            alt_layout.write_text(
                "# arch: amd64\n"
                "SAMPLE_DESC\tsize\t16\n"
                "SAMPLE_DESC\talign\t8\n"
                "SAMPLE_DESC\tptr\t0\n"
                "SAMPLE_DESC\tflags\t8\n",
                encoding="utf-8",
            )
            stdout = io.StringIO()
            with redirect_stdout(stdout):
                check_gfx_layout.main(["--arch", "amd64", "--structs", str(structs), str(alt_layout)])
            self.assertIn("Verified 1 amd64 records", stdout.getvalue())

            # Empty (0-record) comparison must fail even when headers match.
            empty_structs = root / "empty-structs.rs"
            empty_structs.write_text(
                "// Generated from pinned Windows.Win32.winmd, amd64 (LLP64).\n"
                "// Graphics records.\n",
                encoding="utf-8",
            )
            empty_layout = root / "empty-layout.tsv"
            empty_layout.write_text(
                "# amd64 Windows records from the SDK/MinGW sizeof, alignof and offsetof probe.\n",
                encoding="utf-8",
            )
            with self.assertRaises(SystemExit):
                check_gfx_layout.check(empty_layout, structs_path=empty_structs, arch="amd64")

            # Mismatched results header (x86 results against amd64 structs) must fail.
            x86_layout = root / "gfx-layout-x86.tsv"
            x86_layout.write_text(
                "# x86 Windows records from the SDK/MinGW sizeof, alignof and offsetof probe.\n"
                "SAMPLE_DESC\tsize\t16\n"
                "SAMPLE_DESC\talign\t8\n"
                "SAMPLE_DESC\tptr\t0\n"
                "SAMPLE_DESC\tflags\t8\n",
                encoding="utf-8",
            )
            with self.assertRaises(SystemExit):
                check_gfx_layout.check(x86_layout, structs_path=structs, arch="amd64")

    def test_metadata_cs_omits_x86_guest_arg_for_amd64_and_preserves_llp64_contract(self):
        source = (ABI_DIR / "Metadata.cs").read_text(encoding="utf-8")
        self.assertIn("EmitsX86GuestArg => Arch == TargetArch.X86", source)
        self.assertIn("if (!arch.EmitsX86GuestArg) return;", source)
        self.assertNotIn("AggregateWords(", source)
        self.assertIn("PassesAggregateIndirectly", source)
        self.assertIn('TargetArch.Amd64, "amd64", 2, 8, 8, 8, "u64", "i64", "u64", "i64", 16', source)
        # Generated layout probe emits the target architecture header so stdout passes check_gfx_layout.py directly.
        self.assertIn('puts(\\"# " + arch.Name + " Windows records', source)

    def test_generate_ps1_guards_non_x86_check_and_output_isolation(self):
        script = (ABI_DIR / "generate.ps1").read_text(encoding="utf-8")
        self.assertIn("function Resolve-CanonicalPath([string]$Path, [int]$SymlinkHops = 0)", script)
        # Ordinary parent traversal preserves $SymlinkHops; only symlink hops increment it.
        self.assertIn("Resolve-CanonicalPath $parent $SymlinkHops", script)
        self.assertIn("($SymlinkHops + 1)", script)
        self.assertIn("ResolveLinkTarget($true)", script)
        self.assertIn("function Test-SameOrUnderDir", script)
        self.assertIn("function Assert-ProbeOutsideReference", script)
        self.assertIn("Refusing to write -LayoutProbe into pinned x86 directory", script)
        self.assertIn("Refusing to write -LayoutProbe into check reference directory", script)
        self.assertIn("Refusing to write -LayoutProbe over symlinked check reference file", script)
        self.assertIn("-Check with -Arch $Arch requires -OutputDir", script)
        self.assertIn("Refusing to compare -Arch $Arch output against x86 directory", script)
        self.assertIn("Refusing to write -Arch $Arch output into x86 directory", script)
        self.assertIn("Refusing to write -Arch $Arch file $name into pinned x86 directory", script)
        # -Check generates into a fresh temporary directory rather than overwriting -OutputDir.
        self.assertIn("[IO.Path]::GetTempPath()", script)
        self.assertIn("[Guid]::NewGuid()", script)


if __name__ == "__main__":
    unittest.main()
