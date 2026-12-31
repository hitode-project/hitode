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
