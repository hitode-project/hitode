"""Unit tests for tools/wine/win64_dist.py using synthetic PE32+/PE32/ELF64/ELF32 fixtures."""

from __future__ import annotations

import hashlib
import json
import lzma
import os
from pathlib import Path
import struct
import subprocess
import sys
import tarfile
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import compact  # noqa: E402
import identity  # noqa: E402
from test_compact import fixture64  # noqa: E402
from win64_dist import (  # noqa: E402
    DATA,
    IDENTITY,
    MANIFEST,
    MANIFEST_DIR,
    PINS,
    PREFIX_TEMPLATE,
    READER64,
    READER_FILES,
    READER_LICENSE,
    REQUIRED_NLS,
    REQUIRED_WIN64,
    REQUIRED_WOW64,
    SERVER,
    UNIX32,
    UNIX64,
    WINDOWS32,
    WINDOWS64,
    X64_BLOCK_BYTES,
    X64_MANIFEST,
    pinned_roots,
)

SCRIPT = Path(__file__).with_name("win64_dist.py")


def pe_header(machine=0x8664, magic=0x020B, *, optional_size=None, sections=1, truncate_to=None):
    # Full fixed optional header (112 bytes for PE32+, 96 bytes for PE32) plus section table.
    if optional_size is None:
        optional_size = 240 if magic == 0x020B else 224
    total = 64 + 24 + optional_size + sections * 40
    head = bytearray(total)
    head[:2] = b"MZ"
    struct.pack_into("<I", head, 60, 64)
    struct.pack_into("<4sHH", head, 64, b"PE\0\0", machine, sections)
    struct.pack_into("<H", head, 84, optional_size)
    if optional_size >= 2:
        struct.pack_into("<H", head, 88, magic)
    if truncate_to is not None:
        return bytes(head[:truncate_to])
    return bytes(head)


def pe_importing(*names):
    """A PE32+ image whose only section is its import table."""
    head = bytearray(pe_header())
    base = 0x1000
    struct.pack_into("<I", head, 64 + 24 + 108, 16)
    struct.pack_into("<II", head, 64 + 24 + 112 + 8, base, 20 * (len(names) + 1))
    table, text = bytearray(), bytearray()
    for name in names:
        table += struct.pack("<IIIII", 0, 0, 0, base + 20 * (len(names) + 1) + len(text), 0)
        text += name.encode() + b"\0"
    data = bytes(table) + bytes(20) + bytes(text)
    struct.pack_into("<IIII", head, 64 + 24 + 240 + 8, len(data), base, len(data), len(head))
    return bytes(head) + data


def pe32_header(*, optional_size=224, sections=1, truncate_to=None):
    return pe_header(
        machine=0x014C,
        magic=0x010B,
        optional_size=optional_size,
        sections=sections,
        truncate_to=truncate_to,
    )


def elf_header(kind=3, machine=62, *, phnum=1, phentsize=56, phoff=64, truncate_to=None):
    total = max(64, phoff + phnum * phentsize) if phnum else 64
    head = bytearray(total)
    head[:7] = b"\x7fELF\x02\x01\x01"
    struct.pack_into("<HHI", head, 16, kind, machine, 1)
    struct.pack_into("<Q", head, 32, phoff if phnum else 0)
    struct.pack_into("<HHH", head, 52, 64, phentsize, phnum)
    if truncate_to is not None:
        return bytes(head[:truncate_to])
    return bytes(head)


def elf32_header(kind=3, machine=3, *, phnum=1, phentsize=32, phoff=52, truncate_to=None):
    total = max(64, phoff + phnum * phentsize) if phnum else 64
    head = bytearray(total)
    head[:7] = b"\x7fELF\x01\x01\x01"
    struct.pack_into("<HHI", head, 16, kind, machine, 1)
    struct.pack_into("<I", head, 28, phoff if phnum else 0)
    struct.pack_into("<HHH", head, 40, 52, phentsize, phnum)
    if truncate_to is not None:
        return bytes(head[:truncate_to])
    return bytes(head)


def write_prefix_template(root: Path, *, links: str = "", hive_headers=None):
    template = root / PREFIX_TEMPLATE
    template.mkdir(parents=True, exist_ok=True)
    headers = hive_headers or {}
    for reg in ("system.reg", "user.reg", "userdef.reg"):
        header = headers.get(reg, "WINE REGISTRY Version 2\n#arch=win64\n")
        (template / reg).write_text(header, encoding="utf-8")
    (template / "links.tsv").write_text(links, encoding="utf-8")
    return template


class Win64DistributionTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name) / "wine64"
        for name in reversed(sorted(REQUIRED_WIN64)):
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            if name.startswith(UNIX64):
                path.write_bytes(elf_header())
            else:
                path.write_bytes(pe_header())
        self.data = self.root / DATA / "example" / "resource.txt"
        self.data.parent.mkdir(parents=True)
        self.data.write_text("synthetic packaging fixture\n", encoding="utf-8")
        self.manifest = self.root / MANIFEST_DIR / MANIFEST

    def populate_nls(self):
        for rel in sorted(REQUIRED_NLS):
            nls = self.root / rel
            nls.parent.mkdir(parents=True, exist_ok=True)
            nls.write_bytes(b"synthetic nls fixture")

    def populate_wow64(self):
        for name in reversed(sorted(REQUIRED_WOW64)):
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            if name.startswith(UNIX32):
                path.write_bytes(elf32_header())
            else:
                path.write_bytes(pe32_header())
        self.populate_nls()

    def install_reader(self):
        (self.root / READER64).write_bytes(pe_header())
        folder = self.root / READER_LICENSE
        folder.mkdir(parents=True)
        for name in READER_FILES:
            (folder / name).write_bytes(b"synthetic reader source")

    def run_cli(self, action, *extra):
        return subprocess.run(
            [sys.executable, str(SCRIPT), action, str(self.root), *extra],
            capture_output=True,
            text=True,
            check=False,
        )

    def ok(self, action, *extra):
        result = self.run_cli(action, *extra)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result

    def rejects(self, action, message, *extra):
        result = self.run_cli(action, *extra)
        self.assertEqual(result.returncode, 1, result)
        self.assertIn(message, result.stderr)
        return result

    def test_standalone_win64_create_and_verify_are_deterministic(self):
        self.ok("create")
        first = self.manifest.read_bytes()
        record = json.loads(first)
        pin = json.loads(PINS.read_text(encoding="utf-8"))["source"]
        self.assertEqual(record["schema"], 1)
        self.assertEqual(record["artifact"], "hitode-wine64")
        self.assertEqual(record["layout"], "win64-only")
        self.assertEqual(record["wine"], pin["directory"].removeprefix("wine-"))
        self.assertEqual(record["source_archive_sha256"], pin["sha256"])
        self.assertEqual(record["guest_arch"], "x86_64")
        self.assertEqual(record["guest_archs"], ["x86_64"])
        self.assertEqual(record["wineserver_host"], "in-process")
        self.assertFalse(record["prefix_template"])
        files = record["files"]
        self.assertEqual(
            [item["path"] for item in files],
            sorted(REQUIRED_WIN64 | {self.data.relative_to(self.root).as_posix()}),
        )
        for item in files:
            contents = (self.root / item["path"]).read_bytes()
            self.assertEqual(item["bytes"], len(contents))
            self.assertEqual(item["sha256"], hashlib.sha256(contents).hexdigest())
        os.utime(self.data, (1, 1))
        self.ok("create", "--layout", "win64-only")
        self.assertEqual(self.manifest.read_bytes(), first)
        self.ok("verify")
        self.ok("verify", "--layout", "win64-only")
        self.rejects("verify", "missing directory: lib/wine/i386-windows", "--layout", "unified")

    def test_unified_win64_wow64_create_and_verify_cover_both_arches_i386_unix_and_prefix_template(self):
        self.populate_wow64()
        wbem64 = self.root / WINDOWS64 / "wbemprox.dll"
        wbem32 = self.root / WINDOWS32 / "wbemprox.dll"
        wbem64.write_bytes(pe_header())
        wbem32.write_bytes(pe32_header())
        links = (
            "drive_c/windows/system32/wbem/wbemprox.dll\tx86_64-windows/wbemprox.dll\n"
            "drive_c/windows/syswow64/wbem/wbemprox.dll\ti386-windows/wbemprox.dll\n"
        )
        write_prefix_template(self.root, links=links)
        identity_file = self.root / IDENTITY / "x86_64-windows" / "ntdll.dll.tsv"
        identity_file.parent.mkdir(parents=True, exist_ok=True)
        identity_file.write_text("0123456789abcdef\n", encoding="utf-8")

        self.ok("create", "--layout", "unified", "--require-prefix-template")
        record = json.loads(self.manifest.read_text(encoding="utf-8"))
        self.assertEqual(record["artifact"], "hitode-wine64-wow64")
        self.assertEqual(record["layout"], "unified-win64-wow64")
        self.assertEqual(record["guest_arch"], "x86_64")
        self.assertEqual(record["guest_archs"], ["x86_64", "i386"])
        self.assertTrue(record["prefix_template"])
        paths = {item["path"] for item in record["files"]}
        self.assertTrue(REQUIRED_WIN64.issubset(paths))
        self.assertTrue(REQUIRED_WOW64.issubset(paths))
        self.assertTrue(REQUIRED_NLS.issubset(paths))
        self.assertIn(f"{PREFIX_TEMPLATE}/system.reg", paths)
        self.assertIn(f"{PREFIX_TEMPLATE}/links.tsv", paths)
        self.assertIn(f"{IDENTITY}/x86_64-windows/ntdll.dll.tsv", paths)

        self.ok("verify")
        self.ok("verify", "--layout", "unified", "--require-prefix-template")
        self.rejects("verify", "unexpected directory in win64-only layout", "--layout", "win64-only")

        # Missing required i386 bootstrap, i386-unix, or NLS files fails verification.
        for missing_rel in (
            f"{WINDOWS32}/wineboot.exe",
            f"{WINDOWS32}/apisetschema.dll",
            f"{UNIX32}/ws2_32.so",
            *sorted(REQUIRED_NLS),
        ):
            with self.subTest(missing=missing_rel):
                target = self.root / missing_rel
                original = target.read_bytes()
                target.unlink()
                self.rejects("verify", Path(missing_rel).name)
                target.write_bytes(original)

        # Tampering with an i386 module, i386-unix library, or prefix template file fails verification.
        for target in (
            wbem32,
            self.root / UNIX32 / "win32u.so",
            self.root / PREFIX_TEMPLATE / "system.reg",
        ):
            with self.subTest(target=target.name):
                original = target.read_bytes()
                target.write_bytes(original + b"\n# tampered\n")
                self.rejects("verify", "inventory")
                target.write_bytes(original)
        self.ok("verify")

    def test_prefix_template_validation_enforces_hive_preambles_and_strict_links(self):
        self.populate_wow64()
        self.rejects("create", "missing directory: share/hitode/prefix", "--require-prefix-template")

        # Missing required hive.
        template = write_prefix_template(self.root)
        (template / "userdef.reg").unlink()
        self.rejects("create", "userdef.reg")

        # Every hive (system.reg, user.reg, userdef.reg) must start with the
        # Wine registry signature and declare #arch=win64 in the preamble only.
        for hive in ("system.reg", "user.reg", "userdef.reg"):
            with self.subTest(hive=hive, case="missing_signature"):
                write_prefix_template(
                    self.root,
                    hive_headers={hive: "REGEDIT4\n#arch=win64\n"},
                )
                self.rejects("create", "WINE REGISTRY Version 2")
            with self.subTest(hive=hive, case="empty"):
                write_prefix_template(self.root, hive_headers={hive: ""})
                self.rejects("create", "WINE REGISTRY Version 2")
            with self.subTest(hive=hive, case="win32"):
                write_prefix_template(
                    self.root,
                    hive_headers={hive: "WINE REGISTRY Version 2\n#arch=win32\n"},
                )
                self.rejects("create", hive)
            with self.subTest(hive=hive, case="conflicting"):
                write_prefix_template(
                    self.root,
                    hive_headers={hive: "WINE REGISTRY Version 2\n#arch=win64\n#arch=win32\n"},
                )
                self.rejects("create", hive)
            with self.subTest(hive=hive, case="indented_conflicting"):
                write_prefix_template(
                    self.root,
                    hive_headers={hive: "WINE REGISTRY Version 2\n#arch=win64\n  #arch=win32\n"},
                )
                self.rejects("create", hive)
            with self.subTest(hive=hive, case="trailing_space"):
                write_prefix_template(
                    self.root,
                    hive_headers={hive: "WINE REGISTRY Version 2\n#arch=win64 \n"},
                )
                self.rejects("create", hive)
            with self.subTest(hive=hive, case="after_section"):
                write_prefix_template(
                    self.root,
                    hive_headers={hive: "WINE REGISTRY Version 2\n[Section]\n#arch=win64\n"},
                )
                self.rejects("create", "missing #arch=win64")
            with self.subTest(hive=hive, case="after_indented_section"):
                write_prefix_template(
                    self.root,
                    hive_headers={hive: "WINE REGISTRY Version 2\n  [Section]\n#arch=win64\n"},
                )
                self.rejects("create", "missing #arch=win64")

        # Even if a module name containing ".." exists on disk, links.tsv must reject it.
        dotdot_mod = self.root / WINDOWS64 / "a..dll"
        dotdot_mod.write_bytes(pe_header())
        self.addCleanup(lambda: dotdot_mod.unlink(missing_ok=True))

        # Strict raw links.tsv validation: blank rows, //, ., .., unsafe module names, cross-arch mismatch.
        for links, message in (
            ("\n", "blank entry"),
            (
                "drive_c/windows/system32/wbem/ntdll.dll\tx86_64-windows/ntdll.dll\n\n",
                "blank entry",
            ),
            (
                "drive_c/windows//system32/wbem/ntdll.dll\tx86_64-windows/ntdll.dll\n",
                "invalid path segment",
            ),
            (
                "drive_c/windows/./system32/wbem/ntdll.dll\tx86_64-windows/ntdll.dll\n",
                "invalid path segment",
            ),
            (
                "drive_c/windows/../escape.dll\tx86_64-windows/ntdll.dll\n",
                "invalid path segment",
            ),
            (
                "drive_c/windows/system32/wbem/a..dll\tx86_64-windows/a..dll\n",
                "unsafe module name",
            ),
            (
                "drive_c/windows/system32/wbem/ntdll.dll\tntdll.dll\n",
                "must qualify architecture",
            ),
            (
                "drive_c/windows/system32/wbem/ntdll.dll\ti386-windows/ntdll.dll\n",
                "system32 link must target x86_64-windows",
            ),
            (
                "drive_c/windows/syswow64/wbem/ntdll.dll\tx86_64-windows/ntdll.dll\n",
                "syswow64 link must target i386-windows",
            ),
            (
                "drive_c/windows/system32/wbem/missing.dll\tx86_64-windows/missing.dll\n",
                "missing linked module",
            ),
            (
                "drive_c/windows/system32/wbem/ntdll.dll\tx86_64-windows/sub/ntdll.dll\n",
                "must qualify architecture",
            ),
        ):
            with self.subTest(links=links):
                write_prefix_template(self.root, links=links)
                self.rejects("create", message)

        dotdot_mod.unlink()

        # Valid unified template passes.
        write_prefix_template(
            self.root,
            links=(
                "drive_c/windows/system32/wbem/ntdll.dll\tx86_64-windows/ntdll.dll\n"
                "drive_c/windows/syswow64/wbem/ntdll.dll\ti386-windows/ntdll.dll\n"
            ),
        )
        self.ok("create", "--layout", "unified", "--require-prefix-template")
        self.ok("verify", "--layout", "unified", "--require-prefix-template")

    # spec: HOST-LIB-17
    def test_pack_x64_holds_only_the_win64_layer_and_is_reproducible(self):
        self.populate_wow64()
        self.install_reader()
        write_prefix_template(self.root)
        fonts = self.root / PREFIX_TEMPLATE / "drive_c" / "windows" / "Fonts"
        fonts.mkdir(parents=True)
        for name in (f"{IDENTITY}/ntdll.dll.tsv", f"{IDENTITY}/x86_64-windows/ntdll.dll.tsv"):
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("0123456789abcdef\n", encoding="utf-8")
        output = self.root.parent / "out"
        output.mkdir()
        self.rejects("pack-x64", "missing manifest", str(output))
        self.ok("create", "--layout", "unified", "--require-prefix-template")

        version = json.loads(self.manifest.read_text(encoding="utf-8"))["wine"]
        archive = output / f"hitode-wine-x64-{version}.tar.xz"
        result = self.ok("pack-x64", str(output))
        first = archive.read_bytes()
        self.assertIn(hashlib.sha256(first).hexdigest(), result.stdout)
        self.assertIn(f"{len(first)} bytes", result.stdout)
        self.assertEqual([path.name for path in output.iterdir()], [archive.name])

        with tarfile.open(archive) as tar:
            members = {member.name: member for member in tar.getmembers()}
            record = json.load(tar.extractfile(X64_MANIFEST))
            for row in record["files"]:
                data = tar.extractfile(row["path"]).read()
                self.assertEqual(row["bytes"], len(data))
                self.assertEqual(row["sha256"], hashlib.sha256(data).hexdigest())
        files = {name for name, member in members.items() if member.isfile()}
        layer = {row["path"] for row in record["files"]}
        self.assertEqual((record["component"], record["wine"]), ("wine-x64", version))
        self.assertEqual(files, layer | {X64_MANIFEST})
        self.assertLessEqual(REQUIRED_WIN64, layer)
        self.assertIn(READER64, layer)
        self.assertIn(f"{READER_LICENSE}/LunaTranslator.tar.gz", layer)
        self.assertIn(f"{READER_LICENSE}/LICENSE", layer)
        self.assertIn(f"{READER_LICENSE}/NOTICE.json", layer)
        self.assertIn(f"{READER_LICENSE}/guest.cpp", layer)
        self.assertIn(f"{IDENTITY}/x86_64-windows/ntdll.dll.tsv", layer)
        self.assertIn(f"{PREFIX_TEMPLATE}/system.reg", layer)
        # The i386 build, its identity tables and shared data are bundled already.
        for bundled in (WINDOWS32, UNIX32, DATA, f"{IDENTITY}/ntdll.dll.tsv", f"{MANIFEST_DIR}/{MANIFEST}"):
            self.assertFalse([name for name in members if name.startswith(bundled)], bundled)
        self.assertTrue(members[fonts.relative_to(self.root).as_posix()].isdir())
        for member in members.values():
            self.assertTrue(member.isfile() or member.isdir(), member.name)
            self.assertEqual((member.mtime, member.uid, member.gid), (0, 0, 0))
            self.assertEqual((member.uname, member.gname), ("", ""))

        # Files the archive leaves out may differ from the manifest.
        self.data.write_text("added after the build\n", encoding="utf-8")
        self.rejects("verify", "inventory")
        os.utime(self.root / WINDOWS64 / "ntdll.dll", (1, 1))
        (self.root / WINDOWS64 / "ntdll.dll").chmod(0o755)
        self.ok("pack-x64", str(output))
        self.assertEqual(archive.read_bytes(), first)

    # spec: NAT-ID-1
    def test_pack_x64_trims_coff_tables_as_the_bundled_half_does(self):
        self.populate_wow64()
        self.install_reader()
        write_prefix_template(self.root)
        source = fixture64()
        module = self.root / WINDOWS64 / "symbols.dll"
        module.write_bytes(source)
        table = self.root / IDENTITY / "x86_64-windows" / "symbols.dll.tsv"
        table.parent.mkdir(parents=True)
        rows = b"\n1000\t20\t87654321\tfirst64\n"
        known = b"%016x" % identity.fnv1a64(source[:512]) + rows
        table.write_bytes(known)
        output = self.root.parent / "out"
        output.mkdir()
        self.ok("create", "--layout", "unified", "--require-prefix-template")
        self.ok("pack-x64", str(output))

        (archive,) = output.iterdir()
        with tarfile.open(archive) as tar:
            packed = tar.extractfile(module.relative_to(self.root).as_posix()).read()
            names = tar.extractfile(table.relative_to(self.root).as_posix()).read()
        self.assertEqual(packed, compact.compact(source))
        self.assertLess(len(packed), len(source))
        self.assertEqual(names, b"%016x" % identity.fnv1a64(packed[:512]) + rows)
        # The distribution keeps its symbols for the build tools.
        self.assertEqual((module.read_bytes(), table.read_bytes()), (source, known))
        self.ok("verify", "--layout", "unified", "--require-prefix-template")

    def test_pack_x64_defers_whole_blocks_of_modules_no_startup_needs(self):
        self.populate_wow64()
        self.install_reader()
        write_prefix_template(self.root)
        identity = self.root / IDENTITY / "x86_64-windows" / "ntdll.dll.tsv"
        identity.parent.mkdir(parents=True)
        identity.write_text("0123456789abcdef\n", encoding="utf-8")
        modules = {
            "evr.dll": pe_importing("KERNEL32.dll", "Direct.DLL", "absent.dll"),
            "Direct.dll": pe_importing("indirect.dll"),
            "indirect.dll": pe_importing(),
            "cold.dll": pe_importing("ntdll.dll", "colder.dll"),
            "colder.dll": pe_importing(),
            "large.dll": pe_importing() + bytes(X64_BLOCK_BYTES),
        }
        for name, data in modules.items():
            (self.root / WINDOWS64 / name).write_bytes(data)
        self.ok("create")
        output = self.root.parent / "out"
        output.mkdir()
        self.ok("pack-x64", str(output))
        (archive,) = output.iterdir()

        packed = archive.read_bytes()
        streams = []
        while packed:
            stream = lzma.LZMADecompressor()
            data = stream.decompress(packed)
            streams.append((packed[: len(packed) - len(stream.unused_data)], data))
            packed = stream.unused_data
        size = int(streams[0][1][124:135], 8)
        record = json.loads(streams[0][1][512 : 512 + size])
        files, blocks = record["files"], record["blocks"]
        name = {row["path"].rpartition("/")[2]: i for i, row in enumerate(files)}
        self.assertEqual(record["schema"], 2)
        self.assertIn(PREFIX_TEMPLATE, record["folders"])

        # What Wine's startup and the host read, with all that it imports.
        self.assertIn("evr.dll", pinned_roots())
        for row in files:
            module = row["path"].startswith(f"{WINDOWS64}/")
            deferred = row["path"].rpartition("/")[2] in ("cold.dll", "colder.dll", "large.dll")
            self.assertEqual(row["pinned"], not deferred, row["path"])
            self.assertTrue(module or row["pinned"])
        self.assertEqual(
            files[name["evr.dll"]]["deps"], sorted([name["kernel32.dll"], name["Direct.dll"]])
        )

        # Every further stream is one block of whole members.
        self.assertEqual(len(streams), len(blocks) + 1)
        self.assertEqual(sorted(i for b in blocks for i in b["files"]), list(range(len(files))))
        start = 0
        for block, (raw, data) in zip(blocks, streams[1:]):
            self.assertEqual((block["start"], block["bytes"]), (start, len(raw)))
            self.assertEqual(block["sha256"], hashlib.sha256(raw).hexdigest())
            self.assertEqual(len({files[i]["pinned"] for i in block["files"]}), 1)
            start += len(raw)
            at = 0
            for i in block["files"]:
                at += 512
                contents = data[at : at + files[i]["bytes"]]
                self.assertEqual(files[i]["sha256"], hashlib.sha256(contents).hexdigest())
                at += -(-len(contents) // 512) * 512
            self.assertEqual(data[at:], bytes(1024) if block is blocks[-1] else b"")
        self.assertGreater(len([b for b in blocks if not files[b["files"][0]]["pinned"]]), 1)

    def test_pack_x64_refuses_other_layouts_changed_files_and_its_own_folder(self):
        self.ok("create")
        output = self.root.parent / "out"
        output.mkdir()
        self.rejects("pack-x64", f"missing directory: {WINDOWS32}", str(output))
        self.populate_wow64()
        self.ok("create")
        self.rejects("pack-x64", PREFIX_TEMPLATE, str(output))
        write_prefix_template(self.root)
        identity = self.root / IDENTITY / "x86_64-windows" / "ntdll.dll.tsv"
        identity.parent.mkdir(parents=True)
        identity.write_text("0123456789abcdef\n", encoding="utf-8")
        self.ok("create")
        self.rejects("pack-x64", "missing directory", str(output))
        self.install_reader()
        source = self.root / READER_LICENSE / "LunaTranslator.tar.gz"
        source.unlink()
        self.rejects("create", "LunaTranslator.tar.gz")
        source.write_bytes(b"synthetic reader source")
        self.ok("create")
        self.rejects("pack-x64", "outside the distribution", str(self.root / DATA))
        (self.root / WINDOWS64 / "win32u.dll").write_bytes(pe_header() + b"changed")
        self.rejects("pack-x64", "inventory", str(output))
        self.assertEqual(list(output.iterdir()), [])
        self.assertEqual(self.run_cli("pack-x64").returncode, 2)
        self.assertEqual(self.run_cli("verify", str(output)).returncode, 2)

    def test_verify_rejects_tampering_including_data(self):
        self.ok("create")
        for path in (self.data, self.root / WINDOWS64 / "ntdll.dll"):
            with self.subTest(path=path.name):
                original = path.read_bytes()
                path.write_bytes(original + b"changed")
                self.rejects("verify", "inventory")
                path.write_bytes(original)
        extra = self.root / WINDOWS64 / "extra.dll"
        extra.write_bytes(pe_header())
        self.rejects("verify", "inventory")
        extra.unlink()
        self.ok("verify")

    def test_missing_module_and_modified_pin_fail_verification(self):
        self.ok("create")
        module = self.root / WINDOWS64 / "kernelbase.dll"
        contents = module.read_bytes()
        module.unlink()
        self.rejects("verify", "kernelbase.dll")
        module.write_bytes(contents)
        record = json.loads(self.manifest.read_bytes())
        record["wine"] = "99.0"
        self.manifest.write_text(json.dumps(record), encoding="utf-8")
        self.rejects("verify", "project pin")
        # Duplicate JSON keys (e.g. "schema": 2 followed by "schema": 1) must be rejected.
        self.ok("create")
        original_manifest = self.manifest.read_text(encoding="utf-8")
        dup_manifest = original_manifest.replace('"schema": 1,', '"schema": 2,\n  "schema": 1,', 1)
        self.assertNotEqual(dup_manifest, original_manifest)
        self.manifest.write_text(dup_manifest, encoding="utf-8")
        self.rejects("verify", "duplicate JSON key")
        self.manifest.write_text(original_manifest, encoding="utf-8")
        self.ok("verify")

    def test_wrong_architecture_truncated_headers_and_all_pe_extensions_fail_before_manifest(self):
        self.populate_wow64()
        for name, header, message in (
            (f"{WINDOWS64}/ntdll.dll", pe32_header(), "AMD64 PE32+"),
            (f"{WINDOWS64}/win32u.dll", pe_header(magic=0x010B), "AMD64 PE32+"),
            (f"{WINDOWS64}/ntdll.dll", b"MZ", "AMD64 PE32+"),
            # Short optional header (< 112 bytes for PE32+, < 96 bytes for PE32).
            (f"{WINDOWS64}/ntdll.dll", pe_header(optional_size=104), "AMD64 PE32+"),
            (f"{WINDOWS32}/ntdll.dll", pe32_header(optional_size=88), "i386 PE32"),
            # Out-of-bounds PE section table past EOF.
            (f"{WINDOWS64}/ntdll.dll", pe_header(sections=4, truncate_to=64 + 24 + 240 + 40), "AMD64 PE32+"),
            (f"{WINDOWS32}/ntdll.dll", pe32_header(sections=4, truncate_to=64 + 24 + 224 + 40), "i386 PE32"),
            # Wrong PE architecture in i386-windows.
            (f"{WINDOWS32}/ntdll.dll", pe_header(), "i386 PE32"),
            (f"{WINDOWS32}/win32u.dll", pe_header(machine=0x014C, magic=0x020B), "i386 PE32"),
            # Wrong ELF arch / kind / out-of-bounds program headers.
            (f"{UNIX64}/ntdll.so", elf_header(machine=183), "x86_64 ELF64"),
            (f"{UNIX64}/win32u.so", elf_header(kind=2), "shared object"),
            (f"{UNIX64}/ntdll.so", elf_header(phnum=3, truncate_to=64 + 56), "x86_64 ELF64"),
            (f"{UNIX32}/win32u.so", elf_header(), "i386 ELF32"),
            (f"{UNIX32}/ws2_32.so", elf32_header(kind=2), "i386 ELF32"),
            (f"{UNIX32}/ntdll.so", elf32_header(phnum=3, truncate_to=52 + 32), "i386 ELF32"),
        ):
            with self.subTest(name=name, message=message):
                path = self.root / name
                original = path.read_bytes()
                path.write_bytes(header)
                self.rejects("create", message)
                self.assertFalse(self.manifest.exists())
                path.write_bytes(original)

        # Verify extended Wine PE module extensions are validated too.
        for ext in (".ax", ".com", ".dll16", ".drv16", ".exe16", ".mod16", ".msstyles", ".tlb", ".vxd"):
            with self.subTest(ext=ext):
                bad64 = self.root / WINDOWS64 / f"sample{ext}"
                bad64.write_bytes(pe32_header())
                self.rejects("create", "AMD64 PE32+")
                bad64.unlink()
                bad32 = self.root / WINDOWS32 / f"sample{ext}"
                bad32.write_bytes(pe_header())
                self.rejects("create", "i386 PE32")
                bad32.unlink()

    def test_external_server_when_present_is_checked(self):
        server = self.root / SERVER
        server.parent.mkdir(parents=True, exist_ok=True)
        server.write_bytes(elf_header(machine=183))
        self.rejects("create", "x86_64 ELF64")
        self.assertFalse(self.manifest.exists())
        server.write_bytes(elf_header(kind=2, phnum=4, truncate_to=64 + 56))
        server.chmod(0o755)
        self.rejects("create", "x86_64 ELF64")
        server.write_bytes(elf_header(kind=2))
        server.chmod(0o755)
        self.ok("create")
        record = json.loads(self.manifest.read_text(encoding="utf-8"))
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
        # Broken symlink at bin/wineserver is also rejected.
        (self.root / "bin").mkdir()
        (self.root / SERVER).symlink_to(outside / "missing")
        self.rejects("create", "not a link")
        (self.root / SERVER).unlink()
        (self.root / "bin").rmdir()
        # Symlink at share/hitode is rejected without touching outside directory.
        (self.root / MANIFEST_DIR).symlink_to(outside, target_is_directory=True)
        self.rejects("create", "not a link")
        self.assertFalse((outside / MANIFEST).exists())
        self.assertEqual(payload.read_text(encoding="utf-8"), "stay untouched")


if __name__ == "__main__":
    unittest.main()
