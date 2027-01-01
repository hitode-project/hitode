#!/usr/bin/env python3
"""Create or verify the manifest of a Hitode Wine64 or unified Win64+WoW64 build,
or pack its Win64 layer for the launcher to download."""

from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import json
import lzma
import os
import re
import stat
import struct
import sys
import tarfile
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import compact  # noqa: E402

PINS = Path(__file__).resolve().parent.parent / "release" / "wine.json"
# Which modules a session may need at once: the same for both halves of Wine.
LAYOUT = (
    Path(__file__).resolve().parents[2] / "apps/adv-launcher/src-tauri/build/layout.rs"
)
WINDOWS64 = "lib/wine/x86_64-windows"
WINDOWS = WINDOWS64
WINDOWS32 = "lib/wine/i386-windows"
UNIX64 = "lib/wine/x86_64-unix"
UNIX = UNIX64
UNIX32 = "lib/wine/i386-unix"
DATA = "share/wine"
SERVER = "bin/wineserver"
PREFIX_TEMPLATE = "share/hitode/prefix"
IDENTITY = "share/hitode/identity"
MANIFEST_DIR = "share/hitode"
MANIFEST = "win64-dist.json"
READER64 = f"{WINDOWS64}/LunaHook64.dll"
READER_LICENSE = f"{MANIFEST_DIR}/licenses/LunaHook64"
READER_FILES = {
    "LICENSE", "NOTICE.json", "LunaTranslator.tar.gz", "CMakeLists.txt",
    "engines.cpp", "guest.cpp", "guest.h", "runtime.h",
}
# What the optional Win64 layer adds to an i386-only distribution. Everything
# else of a unified distribution is already bundled with the player.
X64_LAYER = (WINDOWS64, UNIX64, f"{IDENTITY}/x86_64-windows", READER_LICENSE, PREFIX_TEMPLATE)
X64_MANIFEST = f"{MANIFEST_DIR}/wine-x64.json"
# Opening a deferred module decodes its block up to that module.
X64_BLOCK_BYTES = 8 << 20
# Versions of the same library, which compress to little when they share a block.
X64_FAMILIES = (
    r"d3dx9_",
    r"d3dx1[01]|d3dcompiler_|d3dcsx",
    r"msvc|vcruntime|concrt|vcomp|atl",
    r"xaudio|xact|x3daudio|xapofx",
    r"msxml|mshtml|ieframe|jscript|vbscript|wininet|urlmon|iertutil|inetc",
)
PE_EXTENSIONS = {
    ".acm",
    ".ax",
    ".com",
    ".cpl",
    ".dll",
    ".dll16",
    ".drv",
    ".drv16",
    ".exe",
    ".exe16",
    ".mod16",
    ".msstyles",
    ".mui",
    ".ocx",
    ".sys",
    ".tlb",
    ".vxd",
}
REQUIRED_WIN64 = {
    f"{WINDOWS64}/ntdll.dll",
    f"{WINDOWS64}/apisetschema.dll",
    f"{WINDOWS64}/kernel32.dll",
    f"{WINDOWS64}/kernelbase.dll",
    f"{WINDOWS64}/win32u.dll",
    f"{UNIX64}/ntdll.so",
    f"{UNIX64}/win32u.so",
}
REQUIRED = REQUIRED_WIN64
REQUIRED_WOW64 = {
    f"{WINDOWS32}/ntdll.dll",
    f"{WINDOWS32}/apisetschema.dll",
    f"{WINDOWS32}/wineboot.exe",
    f"{WINDOWS32}/kernel32.dll",
    f"{WINDOWS32}/kernelbase.dll",
    f"{WINDOWS32}/win32u.dll",
    f"{UNIX32}/ntdll.so",
    f"{UNIX32}/win32u.so",
    f"{UNIX32}/ws2_32.so",
}
REQUIRED_NLS = {
    f"{DATA}/nls/l_intl.nls",
    f"{DATA}/nls/locale.nls",
}
REQUIRED_PREFIX_HIVES = ("system.reg", "user.reg", "userdef.reg")
REQUIRED_PREFIX_TEMPLATE = {
    *(f"{PREFIX_TEMPLATE}/{hive}" for hive in REQUIRED_PREFIX_HIVES),
    f"{PREFIX_TEMPLATE}/links.tsv",
}


def directory(root: Path, name: str, *, optional=False, create=False) -> Path | None:
    path = root
    for component in name.split("/"):
        path /= component
        try:
            mode = path.lstat().st_mode
        except FileNotFoundError:
            if optional:
                return None
            if not create:
                raise ValueError(f"missing directory: {name}") from None
            path.mkdir()
            continue
        if not stat.S_ISDIR(mode):
            raise ValueError(f"expected a directory, not a link or file: {path.relative_to(root)}")
    return path


def path_lstat(path: Path):
    try:
        return path.lstat()
    except FileNotFoundError:
        return None


def regular_files(root: Path, folder: Path):
    for path in sorted(folder.iterdir()):
        mode = path.lstat().st_mode
        if stat.S_ISDIR(mode):
            yield from regular_files(root, path)
        elif stat.S_ISREG(mode):
            yield path
        else:
            raise ValueError(f"expected a regular file, not a link: {path.relative_to(root)}")


def check_pe_header(stream, head: bytes, size: int, name: str, *, arch: str = "x86_64"):
    if arch == "x86_64":
        expected_machine = 0x8664
        expected_magic = 0x020B
        min_optional = 112
        label = "AMD64 PE32+"
    elif arch == "i386":
        expected_machine = 0x014C
        expected_magic = 0x010B
        min_optional = 96
        label = "i386 PE32"
    else:
        raise ValueError(f"unsupported PE architecture check: {arch}")

    if len(head) == 64 and head[:2] == b"MZ":
        offset = struct.unpack_from("<I", head, 60)[0]
        if 64 <= offset <= size - 26:
            stream.seek(offset)
            pe = stream.read(26)
            if len(pe) == 26 and pe[:4] == b"PE\0\0":
                machine, sections = struct.unpack_from("<HH", pe, 4)
                optional, = struct.unpack_from("<H", pe, 20)
                magic, = struct.unpack_from("<H", pe, 24)
                section_table_end = offset + 24 + optional + sections * 40
                if (
                    machine == expected_machine
                    and magic == expected_magic
                    and optional >= min_optional
                    and offset + 24 + optional <= size
                    and section_table_end <= size
                ):
                    return
    raise ValueError(f"{name}: expected an {label} header")


def check_elf_header(head: bytes, size: int, name: str, *, arch: str = "x86_64", server: bool = False):
    if arch == "x86_64":
        if len(head) == 64 and head[:7] == b"\x7fELF\x02\x01\x01":
            kind, machine, version = struct.unpack_from("<HHI", head, 16)
            phoff, = struct.unpack_from("<Q", head, 32)
            header_size, phentsize, phnum = struct.unpack_from("<HHH", head, 52)
            ph_valid = (
                phnum == 0
                or (
                    phentsize == 56
                    and phoff >= 64
                    and phoff + phnum * phentsize <= size
                )
            )
            if (
                kind in ((2, 3) if server else (3,))
                and (machine, version, header_size) == (62, 1, 64)
                and ph_valid
            ):
                return
        raise ValueError(
            f"{name}: expected an x86_64 ELF64 {'program' if server else 'shared object'} header"
        )
    if arch == "i386":
        if len(head) >= 52 and head[:7] == b"\x7fELF\x01\x01\x01":
            kind, machine, version = struct.unpack_from("<HHI", head, 16)
            phoff, = struct.unpack_from("<I", head, 28)
            header_size, phentsize, phnum = struct.unpack_from("<HHH", head, 40)
            ph_valid = (
                phnum == 0
                or (
                    phentsize == 32
                    and phoff >= 52
                    and phoff + phnum * phentsize <= size
                )
            )
            if kind == 3 and (machine, version, header_size) == (3, 1, 52) and ph_valid:
                return
        raise ValueError(f"{name}: expected an i386 ELF32 shared object header")
    raise ValueError(f"unsupported ELF architecture check: {arch}")


def file_row(
    path: Path,
    root: Path,
    *,
    pe_arch: str | None = None,
    unix_arch: str | None = None,
    server: bool = False,
) -> dict:
    name = path.relative_to(root).as_posix()
    metadata = path.lstat()
    if not stat.S_ISREG(metadata.st_mode):
        raise ValueError(f"expected a regular file, not a link: {name}")
    with path.open("rb") as stream:
        head = stream.read(64)
        if pe_arch is not None and path.suffix.lower() in PE_EXTENSIONS:
            check_pe_header(stream, head, metadata.st_size, name, arch=pe_arch)
        if server:
            check_elf_header(head, metadata.st_size, name, arch="x86_64", server=True)
        elif unix_arch is not None and (path.suffix == ".so" or ".so." in path.name):
            check_elf_header(head, metadata.st_size, name, arch=unix_arch, server=False)
        if server and not metadata.st_mode & 0o111:
            raise ValueError(f"{name}: missing executable bit")
        stream.seek(0)
        digest = hashlib.sha256()
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return {"path": name, "sha256": digest.hexdigest(), "bytes": metadata.st_size}


def validate_registry_hive(path: Path, rel_name: str):
    lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
    if not lines or lines[0] != "WINE REGISTRY Version 2":
        raise ValueError(f"{rel_name}: missing WINE REGISTRY Version 2 signature")
    arches = set()
    for line in lines[1:]:
        stripped = line.lstrip()
        if stripped.startswith("["):
            break
        if stripped.startswith("#arch="):
            arches.add(stripped)
    if not arches:
        raise ValueError(f"{rel_name}: missing #arch=win64 in registry preamble")
    if arches != {"#arch=win64"}:
        raise ValueError(
            f"{rel_name}: expected only #arch=win64 in registry preamble, found {', '.join(sorted(arches))}"
        )


def validate_raw_relpath(raw: str, label: str, *, line_number: int) -> list[str]:
    if not raw or raw.startswith("/") or raw.endswith("/") or "\\" in raw:
        raise ValueError(f"{PREFIX_TEMPLATE}/links.tsv:{line_number}: invalid {label}")
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in raw):
        raise ValueError(f"{PREFIX_TEMPLATE}/links.tsv:{line_number}: control character in {label}")
    parts = raw.split("/")
    if any(part in ("", ".", "..") for part in parts):
        raise ValueError(f"{PREFIX_TEMPLATE}/links.tsv:{line_number}: invalid path segment in {label}")
    return parts


def validate_prefix_template(root: Path, present: set[str], *, unified: bool):
    missing = REQUIRED_PREFIX_TEMPLATE - present
    if missing:
        raise ValueError(f"missing required prefix template file: {', '.join(sorted(missing))}")
    for hive in REQUIRED_PREFIX_HIVES:
        validate_registry_hive(root / PREFIX_TEMPLATE / hive, f"{PREFIX_TEMPLATE}/{hive}")

    links_path = root / PREFIX_TEMPLATE / "links.tsv"
    raw_bytes = links_path.read_bytes()
    if b"\r" in raw_bytes:
        raise ValueError(f"{PREFIX_TEMPLATE}/links.tsv: unexpected CR line ending")
    raw_text = raw_bytes.decode("utf-8")
    if not raw_text:
        return
    if raw_text.endswith("\n"):
        lines = raw_text[:-1].split("\n")
    else:
        lines = raw_text.split("\n")
    allowed_arches = {"x86_64-windows", "i386-windows"} if unified else {"x86_64-windows"}
    for number, line in enumerate(lines, 1):
        if not line:
            raise ValueError(f"{PREFIX_TEMPLATE}/links.tsv:{number}: blank entry is not allowed")
        parts = line.split("\t")
        if len(parts) != 2:
            raise ValueError(f"{PREFIX_TEMPLATE}/links.tsv:{number}: malformed link entry")
        dst, src = parts
        dst_parts = validate_raw_relpath(dst, "destination path", line_number=number)
        src_parts = validate_raw_relpath(src, "module target", line_number=number)
        if dst_parts[0] != "drive_c" or len(dst_parts) < 2:
            raise ValueError(f"{PREFIX_TEMPLATE}/links.tsv:{number}: destination must lie under drive_c/")
        if len(src_parts) != 2:
            raise ValueError(
                f"{PREFIX_TEMPLATE}/links.tsv:{number}: template link must qualify architecture (<arch-dir>/<module>)"
            )
        arch_dir, module = src_parts
        if arch_dir not in allowed_arches or not module:
            raise ValueError(f"{PREFIX_TEMPLATE}/links.tsv:{number}: unsupported module target {src}")
        if ".." in module:
            raise ValueError(f"{PREFIX_TEMPLATE}/links.tsv:{number}: unsafe module name {module}")
        if len(dst_parts) >= 3 and dst_parts[1].lower() == "windows":
            subdir = dst_parts[2].lower()
            if subdir == "system32" and arch_dir != "x86_64-windows":
                raise ValueError(
                    f"{PREFIX_TEMPLATE}/links.tsv:{number}: system32 link must target x86_64-windows"
                )
            if subdir == "syswow64" and arch_dir != "i386-windows":
                raise ValueError(
                    f"{PREFIX_TEMPLATE}/links.tsv:{number}: syswow64 link must target i386-windows"
                )
        target = f"lib/wine/{arch_dir}/{module}"
        if target not in present:
            raise ValueError(f"{PREFIX_TEMPLATE}/links.tsv:{number}: missing linked module {target}")


def inventory(root: Path, *, layout: str = "auto", require_prefix_template: bool = False) -> dict:
    pin = json.loads(PINS.read_text(encoding="utf-8"))["source"]
    version = pin["directory"].removeprefix("wine-")
    if not re.fullmatch(r"wine-[0-9]+(?:\.[0-9]+)+(?:-rc[0-9]+)?", pin["directory"]):
        raise ValueError("Wine source pin does not name a versioned source directory")
    if not re.fullmatch(r"[0-9a-f]{64}", pin["sha256"]):
        raise ValueError("Wine source pin has an invalid SHA-256")
    if layout not in ("auto", "unified", "win64-only"):
        raise ValueError(f"unsupported layout: {layout}")

    win64_dir = directory(root, WINDOWS64)
    unix64_dir = directory(root, UNIX64)
    wow64_dir = directory(root, WINDOWS32, optional=layout != "unified")
    unix32_dir = directory(root, UNIX32, optional=layout != "unified")
    if layout == "win64-only":
        if wow64_dir is not None:
            raise ValueError(f"unexpected directory in win64-only layout: {WINDOWS32}")
        if unix32_dir is not None:
            raise ValueError(f"unexpected directory in win64-only layout: {UNIX32}")
    unified = wow64_dir is not None or unix32_dir is not None
    if unified:
        if wow64_dir is None:
            raise ValueError(f"missing directory: {WINDOWS32}")
        if unix32_dir is None:
            raise ValueError(f"missing directory: {UNIX32}")

    files = []
    files.extend(file_row(path, root, pe_arch="x86_64") for path in regular_files(root, win64_dir))
    if wow64_dir is not None:
        files.extend(file_row(path, root, pe_arch="i386") for path in regular_files(root, wow64_dir))
    files.extend(file_row(path, root, unix_arch="x86_64") for path in regular_files(root, unix64_dir))
    if unix32_dir is not None:
        files.extend(file_row(path, root, unix_arch="i386") for path in regular_files(root, unix32_dir))

    data_dir = directory(root, DATA, optional=True)
    if data_dir is not None:
        files.extend(file_row(path, root) for path in regular_files(root, data_dir))

    prefix_dir = directory(root, PREFIX_TEMPLATE, optional=not require_prefix_template)
    if prefix_dir is not None:
        files.extend(file_row(path, root) for path in regular_files(root, prefix_dir))

    identity_dir = directory(root, IDENTITY, optional=True)
    if identity_dir is not None:
        files.extend(file_row(path, root) for path in regular_files(root, identity_dir))

    reader = directory(root, READER_LICENSE, optional=True)
    if reader is not None:
        files.extend(file_row(path, root) for path in regular_files(root, reader))

    if path_lstat(root / "bin") is not None:
        directory(root, "bin")
    server_path = root / SERVER
    has_server = path_lstat(server_path) is not None
    if has_server:
        files.append(file_row(server_path, root, server=True))

    present = {row["path"] for row in files}
    required = set(REQUIRED_WIN64)
    # The Wine build precedes the MSVC install. Once installed, the reader
    # and its corresponding source must travel together.
    if reader is not None or READER64 in present:
        required.add(READER64)
        required.update(f"{READER_LICENSE}/{name}" for name in READER_FILES)
    if unified:
        required |= REQUIRED_WOW64
    if unified or prefix_dir is not None:
        required |= REQUIRED_NLS
    missing = required - present
    if missing:
        raise ValueError(f"missing required distribution file: {', '.join(sorted(missing))}")

    if prefix_dir is not None:
        validate_prefix_template(root, present, unified=unified)

    return {
        "schema": 1,
        "artifact": "hitode-wine64-wow64" if unified else "hitode-wine64",
        "layout": "unified-win64-wow64" if unified else "win64-only",
        "wine": version,
        "guest_arch": "x86_64",
        "guest_archs": ["x86_64", "i386"] if unified else ["x86_64"],
        "wineserver_host": "linux-x86_64" if has_server else "in-process",
        "prefix_template": prefix_dir is not None,
        "source_archive_sha256": pin["sha256"],
        "files": sorted(files, key=lambda row: row["path"]),
    }


def create(root: Path, record: dict):
    parent = directory(root, MANIFEST_DIR, create=True)
    with tempfile.NamedTemporaryFile(
        dir=parent, prefix=".win64-dist-", mode="w", encoding="utf-8", newline="\n", delete=False
    ) as stream:
        temporary = Path(stream.name)
        try:
            json.dump(record, stream, indent=2)
            stream.write("\n")
            stream.close()
            temporary.chmod(0o644)
            temporary.replace(parent / MANIFEST)
        finally:
            temporary.unlink(missing_ok=True)


def load_json_no_duplicate_keys(text: str, label: str):
    def hook(pairs):
        result = {}
        for key, value in pairs:
            if key in result:
                raise ValueError(f"{label}: duplicate JSON key: {key}")
            result[key] = value
        return result

    return json.loads(text, object_pairs_hook=hook)


def saved_manifest(root: Path) -> dict:
    path = directory(root, MANIFEST_DIR) / MANIFEST
    metadata = path_lstat(path)
    if metadata is None:
        raise ValueError(f"missing manifest file: {MANIFEST_DIR}/{MANIFEST}")
    if not stat.S_ISREG(metadata.st_mode):
        raise ValueError(f"{MANIFEST_DIR}/{MANIFEST}: expected a regular manifest file")
    return load_json_no_duplicate_keys(
        path.read_text(encoding="utf-8"),
        f"{MANIFEST_DIR}/{MANIFEST}",
    )


def same_record(saved: dict, record: dict):
    if json.dumps(saved, sort_keys=True) != json.dumps(record, sort_keys=True):
        raise ValueError("manifest does not match the project pin or the distribution inventory")


def verify(root: Path, record: dict):
    same_record(saved_manifest(root), record)


def folders(root: Path, folder: Path):
    yield folder
    for path in sorted(folder.iterdir()):
        if stat.S_ISDIR(path.lstat().st_mode):
            yield from folders(root, path)


def pinned_roots() -> set[str]:
    """Use the bundled startup set with the Win64 text reader."""
    text = LAYOUT.read_text(encoding="utf-8")
    roots = set()
    for name in ("CORE", "SHELL", "FRONTS", "INTERACTIVE", "ORIGINALS"):
        found = re.search(rf'^const {name}: &str =\s*"([^"]+)";', text, re.MULTILINE)
        if found is None:
            raise ValueError(f"{LAYOUT.name}: no {name} modules")
        roots.update(found.group(1).split())
    roots.discard("lunahook32.dll")
    roots.add("lunahook64.dll")
    return roots


def pe_imports(data: bytes) -> list[str]:
    """The lowercase names of the DLLs a PE32+ image imports at load time."""
    try:
        header = struct.unpack_from("<I", data, 60)[0]
        sections, optional = struct.unpack_from("<H12xH", data, header + 6)
        if struct.unpack_from("<H", data, header + 24)[0] != 0x020B:
            return []
        directories, _, _, table = struct.unpack_from("<IIII", data, header + 24 + 108)
        if directories < 2 or table == 0:
            return []
        spans = [
            struct.unpack_from("<IIII", data, header + 24 + optional + 40 * i + 8)
            for i in range(sections)
        ]

        def offset(rva: int) -> int:
            for virtual, start, size, raw in spans:
                if start <= rva < start + max(virtual, size):
                    return rva - start + raw
            raise ValueError("an import outside the image")

        names = []
        at = offset(table)
        while name := struct.unpack_from("<I", data, at + 12)[0]:
            start = offset(name)
            names.append(data[start : data.index(b"\0", start)].decode("ascii").lower())
            at += 20
        return names
    except struct.error as error:
        raise ValueError(f"damaged import table: {error}") from None


def closure(roots, deps: list[list[int]]) -> set[int]:
    todo, found = list(roots), set()
    while todo:
        index = todo.pop()
        if index not in found:
            found.add(index)
            todo.extend(deps[index])
    return found


def x64_layout(root: Path, files: list[dict]) -> tuple[list[dict], list[list[int]]]:
    """Mark what must be readable before the first program starts, and group the
    files into blocks that decode on their own."""
    modules = {
        row["path"].removeprefix(f"{WINDOWS64}/").lower(): index
        for index, row in enumerate(files)
        if row["path"].startswith(f"{WINDOWS64}/")
    }
    deps: list[list[int]] = [[] for _ in files]
    for index in modules.values():
        path = root / files[index]["path"]
        if path.suffix.lower() in PE_EXTENSIONS:
            try:
                names = pe_imports(path.read_bytes())
            except ValueError as error:
                raise ValueError(f"{files[index]['path']}: {error}") from None
            deps[index] = sorted({modules[name] for name in names if name in modules})
    # Hosts read everything but the modules directly.
    pinned = set(range(len(files))) - set(modules.values())
    pinned |= closure((modules[name] for name in pinned_roots() if name in modules), deps)
    votes = [0] * len(files)
    for index in modules.values():
        for used in closure([index], deps):
            votes[used] += 1

    def family(index: int) -> tuple:
        path = Path(files[index]["path"])
        name = path.name.lower()
        kinds = (i for i, start in enumerate(X64_FAMILIES) if re.match(start, name))
        return (
            index not in pinned,
            path.parts[:3],
            path.suffix.lower() != ".dll",
            next(kinds, len(X64_FAMILIES)) if index not in pinned else 0,
        )

    # Within a block, what many modules need comes first.
    order = sorted(range(len(files)), key=lambda i: (family(i), -votes[i], files[i]["path"]))
    blocks: list[list[int]] = []
    group, size = None, 0
    for index in order:
        length = files[index]["bytes"]
        if family(index) != group or size + length > X64_BLOCK_BYTES:
            blocks.append([])
            group, size = family(index), 0
        blocks[-1].append(index)
        size += length
    rows = [
        {**row, "pinned": index in pinned, "deps": deps[index]}
        for index, row in enumerate(files)
    ]
    return rows, blocks


def pack_x64(root: Path, record: dict, output: Path) -> Path:
    """Pack the Win64 layer of a unified distribution whose manifest lists that
    layer as it is; files elsewhere, such as an added Wine Mono, do not matter.
    The modules lose their COFF tables, as the bundled i386 half does. The
    distribution itself keeps them."""
    output = output.resolve(strict=True)
    if output == root or root in output.parents:
        raise ValueError("write the archive outside the distribution")
    if record["layout"] != "unified-win64-wow64" or not record["prefix_template"]:
        raise ValueError("pack-x64 needs a unified distribution with a prefix template")
    layer = [directory(root, name) for name in X64_LAYER]
    prefixes = tuple(f"{name}/" for name in X64_LAYER)

    def layered(record: dict) -> dict:
        files = [row for row in record["files"] if row["path"].startswith(prefixes)]
        return {**record, "files": files}

    record = layered(record)
    same_record(layered(saved_manifest(root)), record)
    names = {path.relative_to(root).as_posix() for top in layer for path in folders(root, top)}
    for name in X64_LAYER:
        names.update(parent.as_posix() for parent in Path(name).parents if parent.name)
    with tempfile.TemporaryDirectory(dir=output, prefix=".wine-x64-") as tmp:
        staged = Path(tmp)
        for row in record["files"]:
            data = (root / row["path"]).read_bytes()
            if hashlib.sha256(data).hexdigest() != row["sha256"]:
                raise ValueError(f"{row['path']}: changed while packing")
            path = staged / row["path"]
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        compact.trim(staged)
        files = [file_row(staged / row["path"], staged) for row in record["files"]]
        return write_x64(staged, {**record, "files": files}, names, output)


def write_x64(root: Path, record: dict, names: set[str], output: Path) -> Path:
    """Write the files of `record` and the folders `names` as one archive. The
    same files give the same archive, whatever their times, owners and modes.

    The archive is a tar file in several xz streams. The first stream holds the
    manifest and the folders, each further one whole members, so the launcher
    can unpack one block without the others."""
    files, blocks = x64_layout(root, record["files"])

    def member(name: str, kind: bytes, data: bytes = b"") -> bytes:
        info = tarfile.TarInfo(name)
        info.type = kind
        info.size = len(data)
        info.mode = 0o755 if kind == tarfile.DIRTYPE else 0o644
        # One header block for each member, which a longer format does not keep.
        return info.tobuf(tarfile.USTAR_FORMAT) + data + bytes(-len(data) % tarfile.BLOCKSIZE)

    def compress(data: bytes) -> bytes:
        # The branch filter makes x86 calls to one target look alike.
        filters = [
            {"id": lzma.FILTER_X86},
            {
                "id": lzma.FILTER_LZMA2,
                "preset": 9 | lzma.PRESET_EXTREME,
                "dict_size": min(max(len(data), 1 << 16), 8 << 20),
            },
        ]
        return lzma.compress(data, check=lzma.CHECK_CRC64, filters=filters)

    def block(indices: list[int]) -> bytes:
        members = []
        for index in indices:
            row = files[index]
            data = (root / row["path"]).read_bytes()
            members.append(member(row["path"], tarfile.REGTYPE, data))
        if indices is blocks[-1]:
            members.append(bytes(2 * tarfile.BLOCKSIZE))
        return compress(b"".join(members))

    archive = output / f"hitode-wine-x64-{record['wine']}.tar.xz"
    with tempfile.NamedTemporaryFile(dir=output, prefix=".wine-x64-", delete=False) as stream:
        temporary = Path(stream.name)
        try:
            # Each block needs about 100 MiB to compress.
            with concurrent.futures.ThreadPoolExecutor(min(4, os.cpu_count() or 1)) as pool:
                packed = list(pool.map(block, blocks))
            ranges, start = [], 0
            for indices, data in zip(blocks, packed):
                ranges.append(
                    {
                        "start": start,
                        "bytes": len(data),
                        "sha256": hashlib.sha256(data).hexdigest(),
                        "files": indices,
                    }
                )
                start += len(data)
            manifest = {
                "schema": 2,
                "component": "wine-x64",
                "wine": record["wine"],
                "source_archive_sha256": record["source_archive_sha256"],
                "folders": sorted(names),
                "files": files,
                # Where each block starts, counted from the end of this stream.
                "blocks": ranges,
            }
            text = (json.dumps(manifest, separators=(",", ":")) + "\n").encode()
            head = [member(X64_MANIFEST, tarfile.REGTYPE, text)]
            head.extend(member(name, tarfile.DIRTYPE) for name in sorted(names))
            stream.write(compress(b"".join(head)))
            for data in packed:
                stream.write(data)
            stream.close()
            temporary.chmod(0o644)
            temporary.replace(archive)
        finally:
            temporary.unlink(missing_ok=True)
    return archive


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("create", "verify", "pack-x64"))
    parser.add_argument("dist", type=Path)
    parser.add_argument(
        "output",
        type=Path,
        nargs="?",
        help="pack-x64: the existing folder that receives hitode-wine-x64-VERSION.tar.xz",
    )
    parser.add_argument(
        "--layout",
        choices=("auto", "unified", "win64-only"),
        default="auto",
        help="expected distribution layout (default: auto-detect)",
    )
    parser.add_argument(
        "--require-prefix-template",
        action="store_true",
        help="require share/hitode/prefix to be present and valid",
    )
    args = parser.parse_args()
    packing = args.action == "pack-x64"
    if packing != (args.output is not None):
        parser.error("pack-x64 needs an output folder; the other actions take none")
    archive = None
    try:
        root = args.dist.resolve(strict=True)
        record = inventory(
            root,
            layout="unified" if packing else args.layout,
            require_prefix_template=packing or args.require_prefix_template,
        )
        if not packing:
            (create if args.action == "create" else verify)(root, record)
        else:
            archive = pack_x64(root, record, args.output)
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    except (OSError, ValueError) as error:
        print(f"Wine64 distribution: {error}", file=sys.stderr)
        return 1
    print(
        f"Wine64 distribution: {args.action} OK ({record['layout']}, {len(record['files'])} files)"
    )
    if archive is not None:
        print(f"{archive.name}: {archive.stat().st_size} bytes, sha256 {digest}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
