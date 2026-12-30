"""Synthetic linked PE32 fixtures for launcher packaging."""
from pathlib import Path
import struct
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import compact  # noqa: E402
import identity  # noqa: E402


def fixture():
    data = bytearray(1024)
    data[:2] = b"MZ"
    struct.pack_into("<I", data, 60, 64)
    struct.pack_into("<4sHHIIIHH", data, 64, b"PE\0\0", 332, 1, 0, 1024, 6, 224, 0x102)
    struct.pack_into("<H", data, 88, 0x10b)
    struct.pack_into("<I", data, 148, 512)
    struct.pack_into("<8sIIII12xI", data, 312, b"/4", 512, 4096, 512, 512, 32)
    data[512:1024] = bytes(range(256)) * 2
    data.extend(struct.pack("<8sIhHBB", b"first", 0, 1, 32, 2, 1))
    data.extend(struct.pack("<12xI2x", 4))
    data.extend(struct.pack("<8sIhHBB", b".text", 0, 1, 0, 3, 1) + bytes(18))
    data.extend(struct.pack("<IIIIH", 0, 14, 32, 0x200001, 3))
    data.extend(struct.pack("<8sIhHBB", b"public", 64, 1, 0, 2, 0))
    strings = b".eh_frame\0second_function\0"
    return bytes(data) + struct.pack("<I", len(strings) + 4) + strings


def fixture64():
    data = bytearray(1024)
    data[:2] = b"MZ"
    struct.pack_into("<I", data, 60, 64)
    struct.pack_into("<4sHHIIIHH", data, 64, b"PE\0\0", 0x8664, 1, 0, 1024, 6, 240, 0x2022)
    struct.pack_into("<H", data, 88, 0x20b)
    struct.pack_into("<Q", data, 88 + 24, 0x180000000)
    struct.pack_into("<I", data, 88 + 60, 512)
    struct.pack_into("<I", data, 88 + 108, 16)
    struct.pack_into("<8sIIII12xI", data, 328, b".text\0\0\0", 512, 4096, 512, 512, 0x20)
    data[512:1024] = bytes(range(256)) * 2
    data.extend(struct.pack("<8sIhHBB", b"first64", 0, 1, 32, 2, 1))
    data.extend(struct.pack("<12xI2x", 4))
    data.extend(struct.pack("<8sIhHBB", b".text", 0, 1, 0, 3, 1) + bytes(18))
    data.extend(struct.pack("<IIIIH", 0, 14, 32, 0x200001, 3))
    data.extend(struct.pack("<8sIhHBB", b"public64", 64, 1, 0, 2, 0))
    strings = b".eh_frame\0second_function\0"
    return bytes(data) + struct.pack("<I", len(strings) + 4) + strings


class CompactTests(unittest.TestCase):
    # spec: NAT-ID-1, HOST-PKG-7
    def test_export_fallback_preserves_inline_unwind_section_and_contents(self):
        source = fixture()
        packed = compact.compact(source)
        image = identity.Image(packed)
        self.assertEqual((image.symbols, image.symbol_count), (0, 0))
        self.assertEqual(len(packed), 1024)
        self.assertEqual(packed[512:], source[512:1024])
        self.assertEqual(packed[312:320], b".eh_fram")
        self.assertEqual(image.sections, identity.Image(source).sections)
        self.assertEqual(compact.compact(packed), packed)
        self.assertEqual(struct.unpack_from("<I", packed, 152)[0],
                         compact.checksum(packed[:152] + bytes(4) + packed[156:]))

    # spec: NAT-ID-1, HOST-PKG-7
    def test_direct_section_name_and_export_directory_stay_intact(self):
        source = bytearray(fixture())
        source[312:320] = b".edata\0\0"
        struct.pack_into("<II", source, 88 + 96, 4096, 512)
        packed = compact.compact(bytes(source))
        self.assertEqual(packed[184:192], source[184:192])
        self.assertEqual(packed[312:320], source[312:320])
        self.assertEqual(packed[512:], source[512:1024])

    # spec: HOST-PKG-7
    def test_unknown_references_and_trailing_data_keep_original(self):
        for pos in (88 + 96 + 32, 88 + 96 + 48, 312 + 24, 1024 + 18 * 6, 1024 + 18 * 6 + 4):
            data = bytearray(fixture())
            struct.pack_into("<I", data, pos, 2)
            self.assertEqual(compact.compact(bytes(data)), data)
        self.assertEqual(compact.compact(b"short"), b"short")
        other = fixture().replace(b"/4", b"/8", 1)
        self.assertEqual(compact.compact(other), other)
        overlay = fixture() + b"extra"
        self.assertEqual(compact.compact(overlay), overlay)

    # spec: NAT-ID-1, HOST-PKG-7
    def test_staging_updates_only_the_identity_header_and_preserves_input(self):
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "dist"
            image = Path(identity.MODULES) / "example.dll"
            table = Path(identity.OUTPUT) / "example.dll.tsv"
            for path in (image, table):
                (source / path).parent.mkdir(parents=True)
            data = fixture()
            (source / image).write_bytes(data)
            rows = b"\n1000\t20\t12345678\tfirst\n"
            (source / table).write_bytes(b"%016x" % identity.fnv1a64(data[:512]) + rows)
            target = compact.stage(source, Path(tmp) / "cache")
            header = identity.fnv1a64((target / image).read_bytes()[:512])
            self.assertEqual((target / table).read_bytes(), b"%016x" % header + rows)
            self.assertEqual((source / image).read_bytes(), data)
            (source / table).write_bytes(b"0" + rows)
            with self.assertRaisesRegex(ValueError, "mismatched Wine identity"):
                compact.stage(source, Path(tmp) / "cache")

    # spec: NAT-ID-1, HOST-PKG-7
    def test_pe64_compaction_and_unified_staging_update_both_arches(self):
        source64 = fixture64()
        packed64 = compact.compact(source64)
        image64 = identity.Image(packed64)
        self.assertEqual((image64.symbols, image64.symbol_count), (0, 0))
        self.assertEqual(len(packed64), 1024)
        self.assertEqual(packed64[512:], source64[512:1024])
        self.assertEqual(image64.sections, identity.Image(source64).sections)
        self.assertEqual(compact.compact(packed64), packed64)
        self.assertEqual(struct.unpack_from("<I", packed64, 152)[0],
                         compact.checksum(packed64[:152] + bytes(4) + packed64[156:]))
        # Security / debug directory entries or overlays keep PE32+ untouched.
        for pos in (88 + 112 + 32, 88 + 112 + 48):
            guarded = bytearray(source64)
            struct.pack_into("<I", guarded, pos, 2)
            self.assertEqual(compact.compact(bytes(guarded)), guarded)
        overlay = source64 + b"extra"
        self.assertEqual(compact.compact(overlay), overlay)

        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "dist"
            image32 = Path(identity.MODULES) / "example32.dll"
            table32 = Path(identity.OUTPUT) / "example32.dll.tsv"
            image64_path = Path(identity.MODULES64) / "example64.dll"
            table64_path = Path(identity.OUTPUT64) / "example64.dll.tsv"
            for path in (image32, table32, image64_path, table64_path):
                (source / path).parent.mkdir(parents=True, exist_ok=True)
            data32 = fixture()
            (source / image32).write_bytes(data32)
            rows32 = b"\n1000\t20\t12345678\tfirst\n"
            (source / table32).write_bytes(b"%016x" % identity.fnv1a64(data32[:512]) + rows32)
            (source / image64_path).write_bytes(source64)
            rows64 = b"\n1000\t20\t87654321\tfirst64\n"
            (source / table64_path).write_bytes(b"%016x" % identity.fnv1a64(source64[:512]) + rows64)

            target = compact.stage(source, Path(tmp) / "cache")
            header32 = identity.fnv1a64((target / image32).read_bytes()[:512])
            header64 = identity.fnv1a64((target / image64_path).read_bytes()[:512])
            self.assertEqual((target / table32).read_bytes(), b"%016x" % header32 + rows32)
            self.assertEqual((target / table64_path).read_bytes(), b"%016x" % header64 + rows64)
            self.assertEqual((source / image32).read_bytes(), data32)
            self.assertEqual((source / image64_path).read_bytes(), source64)

    # spec: NAT-ID-1
    def test_identity_masks_dir64_relocations_in_pe64_images(self):
        raw = bytearray(fixture64())
        # Base relocation table sits at RVA 0x1080 (file offset 0x280), masking 8 bytes at RVA 0x1010.
        struct.pack_into("<II", raw, 88 + 112 + 5 * 8, 0x1080, 12)
        struct.pack_into("<IIHH", raw, 512 + 0x80, 0x1000, 12, (identity.IMAGE_REL_BASED_DIR64 << 12) | 0x10, 0)
        image = identity.Image(bytes(raw))
        masked = image.masked(0x100E, 12)
        self.assertEqual(masked[:2], bytes([0x0E, 0x0F]))
        self.assertEqual(masked[2:10], bytes(8))
        self.assertEqual(masked[10:], bytes([0x18, 0x19]))

    # spec: NAT-ID-1
    def test_identity_validates_machine_magic_and_clamps_relocation_blocks(self):
        # Mismatched machine/magic pairs must be rejected.
        bad_pair = bytearray(fixture64())
        struct.pack_into("<H", bad_pair, 68, identity.IMAGE_FILE_MACHINE_I386)
        with self.assertRaises(ValueError):
            identity.Image(bytes(bad_pair))

        bad_pair32 = bytearray(fixture())
        struct.pack_into("<H", bad_pair32, 68, identity.IMAGE_FILE_MACHINE_AMD64)
        with self.assertRaises(ValueError):
            identity.Image(bytes(bad_pair32))

        # An 8-byte BASERELOC directory whose block header claims 12 bytes must not read
        # past the directory extent or mask any bytes.
        clamped = bytearray(fixture64())
        struct.pack_into("<II", clamped, 88 + 112 + 5 * 8, 0x1080, 8)
        struct.pack_into(
            "<IIHH",
            clamped,
            512 + 0x80,
            0x1000,
            12,
            (identity.IMAGE_REL_BASED_DIR64 << 12) | 0x10,
            0,
        )
        image = identity.Image(bytes(clamped))
        self.assertEqual(image.relocated, set())
        self.assertEqual(image.masked(0x100E, 12), bytes(range(0x0E, 0x1A)))

        # If NumberOfRvaAndSizes excludes index 5 (BASERELOC), relocations are ignored.
        no_dirs = bytearray(fixture64())
        struct.pack_into("<I", no_dirs, 88 + 108, 5)
        struct.pack_into("<II", no_dirs, 88 + 112 + 5 * 8, 0x1080, 12)
        struct.pack_into(
            "<IIHH",
            no_dirs,
            512 + 0x80,
            0x1000,
            12,
            (identity.IMAGE_REL_BASED_DIR64 << 12) | 0x10,
            0,
        )
        self.assertEqual(identity.Image(bytes(no_dirs)).relocated, set())

    # spec: NAT-ID-1
    def test_identity_zero_fills_virtual_tails_without_reading_coff_symbols(self):
        raw = bytearray(fixture64())
        # Give .text VirtualSize = 0x300 (768) while SizeOfRawData = 0x200 (512);
        # bytes at file offset 1024.. are trailing COFF symbols, not section payload.
        struct.pack_into("<I", raw, 328 + 8, 0x300)
        image = identity.Image(bytes(raw))
        # Spanning across SizeOfRawData into VirtualSize must zero-fill the tail.
        spanning = image.masked(0x11F8, 16)
        self.assertEqual(spanning[:8], bytes(range(0xF8, 0x100)))
        self.assertEqual(spanning[8:], bytes(8))
        # Starting strictly inside the virtual tail must return zeros without TypeError.
        tail_only = image.masked(0x1210, 16)
        self.assertEqual(tail_only, bytes(16))

    # spec: NAT-ID-1
    def test_identity_undecorates_i386_symbols_only_and_preserves_amd64_names(self):
        raw32 = bytearray(fixture())
        raw32[1024 : 1024 + 8] = b"_errno\0\0"
        img32 = identity.Image(bytes(raw32))
        rows32 = identity.module_rows(img32, img32)
        self.assertIn("errno", [row.split("\t")[3] for row in rows32[1:] if len(row.split("\t")) == 4])

        raw64 = bytearray(fixture64())
        raw64[1024 : 1024 + 8] = b"_errno\0\0"
        img64 = identity.Image(bytes(raw64))
        rows64 = identity.module_rows(img64, img64)
        func_names64 = [row.split("\t")[3] for row in rows64[1:] if len(row.split("\t")) == 4]
        self.assertIn("_errno", func_names64)
        self.assertNotIn("errno", func_names64)
