"""Authored ELF/ZIP fixtures for check-apk.py; run with unittest, no SDK needed."""
import importlib.util
from io import BytesIO
from pathlib import Path
import struct
import tempfile
import unittest
import zipfile

spec = importlib.util.spec_from_file_location("check_apk", Path(__file__).with_name("check-apk.py"))
checker = importlib.util.module_from_spec(spec)
spec.loader.exec_module(checker)
spec = importlib.util.spec_from_file_location("split_symbols", Path(__file__).with_name("split_symbols.py"))
symbols = importlib.util.module_from_spec(spec)
spec.loader.exec_module(symbols)


def elf(alignment=16384, *, wide=True, order="<", address=0):
    data = bytearray(128)
    data[:7] = b"\x7fELF" + bytes([2 if wide else 1, 1 if order == "<" else 2, 1])
    struct.pack_into(order + ("Q" if wide else "I"), data, 32 if wide else 28, 64)
    struct.pack_into(order + "HH", data, 54 if wide else 42, 56 if wide else 32, 1)
    if wide:
        struct.pack_into(order + "IIQQQQQQ", data, 64, 1, 5, 0, address, address, 128, 128, alignment)
    else:
        struct.pack_into(order + "IIIIIIII", data, 64, 1, 0, address, address, 128, 128, 5, alignment)
    return data


def add_library(archive, name, data, *, aligned=True, compressed=False):
    entry = zipfile.ZipInfo(name)
    entry.compress_type = zipfile.ZIP_DEFLATED if compressed else zipfile.ZIP_STORED
    if aligned:
        start = archive.fp.tell() + 30 + len(name.encode()) + 4
        padding = (-start) % checker.PAGE
        entry.extra = struct.pack("<HH", 0xCAFE, padding) + bytes(padding)
    archive.writestr(entry, data)


class ApkTests(unittest.TestCase):
    # spec: AND-APP-2, AND-APP-19
    def test_replacing_library_drops_only_its_old_zip_padding(self):
        source, player = BytesIO(), BytesIO()
        with zipfile.ZipFile(source, "w") as apk:
            add_library(apk, symbols.LIB, b"original", compressed=True)
            add_library(apk, "assets/wine.xz", b"wine")
        with zipfile.ZipFile(source) as apk:
            symbols.write_player(apk, player, b"stripped")
            self.assertTrue(apk.getinfo(symbols.LIB).extra)
            self.assertEqual(apk.read(symbols.LIB), b"original")
            with zipfile.ZipFile(player) as out:
                self.assertEqual(out.read(symbols.LIB), b"stripped")
                self.assertEqual(out.getinfo(symbols.LIB).extra, b"")
                self.assertEqual(out.getinfo(symbols.LIB).compress_type, zipfile.ZIP_DEFLATED)
                self.assertEqual(out.read("assets/wine.xz"), b"wine")
                self.assertEqual(out.getinfo("assets/wine.xz").extra, apk.getinfo("assets/wine.xz").extra)
                self.assertEqual(out.getinfo("assets/wine.xz").compress_type, zipfile.ZIP_STORED)

    # spec: AND-APP-2, REPORT-SITE-1
    def test_split_preserves_loaded_bytes_and_symbol_addresses(self):
        def image(*, code=b"CODE", address=4096, stripped=False, padding=b"", line=b"line"):
            sections = [
                (b"", 0, 0, b""),
                (b".text", 1, 6, code),
                (b".shstrtab", 3, 0, b""),
                (b".dynamic", 6, 0, struct.pack("<6Q", 0x6fffe000, 1024, 0x6fffe001, 8, 0x6fffe003, 8)),
            ]
            if not stripped:
                sections.extend([
                    (b".symtab", 2, 0, struct.pack("<IBBHQQ", 1 + len(padding), 2, 0, 1, address, 4)),
                    (b".strtab", 3, 0, b"\0" + padding + b"handler\0"),
                    (b".debug_line", 1, 0, line),
                ])
            names = b"".join(name + b"\0" for name, *_ in sections)
            data = elf()
            struct.pack_into("<H", data, 18, 183)
            struct.pack_into("<Q", data, 40, 128)
            struct.pack_into("<HHH", data, 58, 64, len(sections), 2)
            data.extend(bytes(64 * len(sections)))
            for i, (name, kind, flags, payload) in enumerate(sections):
                if i == 2:
                    payload = names
                struct.pack_into("<IIQQQQ", data, 128 + i * 64, names.index(name), kind, flags,
                                 4096 if flags else 0, 124 if flags else len(data), len(payload))
                if not flags:
                    data.extend(payload)
            data[124:128] = code
            return bytes(data)

        original, player = image(), image(stripped=True)
        symbols.check_release(original)
        with self.assertRaisesRegex(ValueError, "RELR"):
            symbols.check_release(original.replace(struct.pack("<Q", 0x6fffe000), bytes(8)))
        with self.assertRaisesRegex(ValueError, "source line"):
            symbols.check_release(player)
        with self.assertRaisesRegex(ValueError, "changed debug section"):
            symbols.verify(original, player, image(line=b"DIFF"))
        symbols.verify(original, player, image(padding=b"unused\0"))
        with self.assertRaisesRegex(ValueError, "changed loaded section"):
            symbols.verify(original, image(stripped=True, code=b"DIFF"), original)
        with self.assertRaisesRegex(ValueError, "changed symbol records"):
            symbols.verify(original, player, image(address=4097))
        with self.assertRaisesRegex(ValueError, "unsplit"):
            symbols.verify(original, original, original)

    # spec: AND-APP-2
    def test_all_libraries_are_checked(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "fixture.apk"
            with zipfile.ZipFile(path, "w") as archive:
                archive.writestr("classes.dex", b"fixture")
                add_library(archive, "lib/arm64-v8a/first.so", elf())
                add_library(archive, "lib/arm64-v8a/second.so", elf(65536))
                add_library(archive, "lib/arm64-v8a/third.so", elf(), aligned=False, compressed=True)
                for name, compression in checker.PAYLOADS.items():
                    archive.writestr(name, b"fixture", compress_type=compression)
            self.assertEqual(checker.check_apk(path), (3, 3))

    # spec: AND-APP-2
    def test_stored_zip_alignment_and_compressed_elf_alignment_are_checked(self):
        for library, options in ((elf(), {"aligned": False}), (elf(4096), {"compressed": True})):
            with self.subTest(options=options), tempfile.TemporaryDirectory() as directory:
                path = Path(directory) / "fixture.apk"
                with zipfile.ZipFile(path, "w") as archive:
                    add_library(archive, "lib/arm64-v8a/game.so", library, **options)
                with self.assertRaises(ValueError):
                    checker.check_apk(path)

    # spec: AND-APP-2
    def test_load_alignment_and_elf_formats(self):
        for wide in (True, False):
            for order in ("<", ">"):
                with self.subTest(wide=wide, order=order):
                    self.assertEqual(checker.check_elf(elf(wide=wide, order=order)), 1)
                    with self.assertRaises(ValueError):
                        checker.check_elf(elf(4096, wide=wide, order=order))
        with self.assertRaises(ValueError):
            checker.check_elf(elf(address=4096))
        with self.assertRaises((ValueError, struct.error)):
            checker.check_elf(b"\x7fELF\x02\x01")

    # spec: AND-APP-2
    def test_apk_without_native_libraries_is_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "fixture.apk"
            with zipfile.ZipFile(path, "w") as archive:
                archive.writestr("classes.dex", b"fixture")
            with self.assertRaises(ValueError):
                checker.check_apk(path)

    # spec: AND-APP-19
    def test_payloads_must_be_present_with_expected_compression(self):
        for name, expected in checker.PAYLOADS.items():
            wrong_method = zipfile.ZIP_DEFLATED if expected == zipfile.ZIP_STORED else zipfile.ZIP_STORED
            for compression in (None, wrong_method):
                with self.subTest(name=name, compression=compression), tempfile.TemporaryDirectory() as directory:
                    path = Path(directory) / "fixture.apk"
                    with zipfile.ZipFile(path, "w") as archive:
                        add_library(archive, "lib/arm64-v8a/game.so", elf())
                        for payload, method in checker.PAYLOADS.items():
                            if payload != name:
                                archive.writestr(payload, b"fixture", compress_type=method)
                            elif compression is not None:
                                archive.writestr(payload, b"fixture", compress_type=compression)
                    with self.assertRaisesRegex(ValueError, name):
                        checker.check_apk(path)


if __name__ == "__main__":
    unittest.main()
