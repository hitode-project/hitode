#!/usr/bin/env python3
"""Create or verify the manifest of a local Hitode Wine64 build."""

import argparse
import hashlib
import json
import re
import stat
import struct
import sys
import tempfile
from pathlib import Path

PINS = Path(__file__).resolve().parent.parent / "release" / "wine.json"
WINDOWS = "lib/wine/x86_64-windows"
UNIX = "lib/wine/x86_64-unix"
DATA = "share/wine"
SERVER = "bin/wineserver"
MANIFEST_DIR = "share/hitode"
MANIFEST = "win64-dist.json"
PE_EXTENSIONS = {".acm", ".cpl", ".dll", ".drv", ".exe", ".mui", ".ocx", ".sys"}
REQUIRED = {
    f"{WINDOWS}/ntdll.dll",
    f"{WINDOWS}/kernel32.dll",
    f"{WINDOWS}/kernelbase.dll",
    f"{WINDOWS}/win32u.dll",
    f"{UNIX}/ntdll.so",
    f"{UNIX}/win32u.so",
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
                raise ValueError(f"missing directory: {path.relative_to(root)}") from None
            path.mkdir()
            continue
        if not stat.S_ISDIR(mode):
            raise ValueError(f"expected a directory, not a link or file: {path.relative_to(root)}")
    return path


def regular_files(root: Path, folder: Path):
    for path in sorted(folder.iterdir()):
        mode = path.lstat().st_mode
        if stat.S_ISDIR(mode):
            yield from regular_files(root, path)
        elif stat.S_ISREG(mode):
            yield path
        else:
            raise ValueError(f"expected a regular file, not a link: {path.relative_to(root)}")


def check_pe_header(stream, head: bytes, size: int, name: str):
    if len(head) == 64 and head[:2] == b"MZ":
        offset = struct.unpack_from("<I", head, 60)[0]
        if 64 <= offset <= size - 26:
            stream.seek(offset)
            pe = stream.read(26)
            if len(pe) == 26 and pe[:6] == b"PE\0\0\x64\x86":
                optional, = struct.unpack_from("<H", pe, 20)
                if 2 <= optional <= size - offset - 24 and pe[24:] == b"\x0b\x02":
                    return
    raise ValueError(f"{name}: expected an AMD64 PE32+ header")


def check_elf_header(head: bytes, name: str, *, server: bool):
    if len(head) == 64 and head[:7] == b"\x7fELF\x02\x01\x01":
        kind, machine, version = struct.unpack_from("<HHI", head, 16)
        header_size, = struct.unpack_from("<H", head, 52)
        if kind in ((2, 3) if server else (3,)) and (machine, version, header_size) == (62, 1, 64):
            return
    raise ValueError(f"{name}: expected an x86_64 ELF64 {'program' if server else 'shared object'} header")


def file_row(path: Path, root: Path, *, windows=False, unix=False, server=False) -> dict:
    name = path.relative_to(root).as_posix()
    metadata = path.lstat()
    if not stat.S_ISREG(metadata.st_mode):
        raise ValueError(f"expected a regular file, not a link: {name}")
    with path.open("rb") as stream:
        head = stream.read(64)
        if windows and path.suffix.lower() in PE_EXTENSIONS:
            check_pe_header(stream, head, metadata.st_size, name)
        if server or (unix and (path.suffix == ".so" or ".so." in path.name)):
            check_elf_header(head, name, server=server)
        if server and not metadata.st_mode & 0o111:
            raise ValueError(f"{name}: missing executable bit")
        stream.seek(0)
        digest = hashlib.sha256()
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return {"path": name, "sha256": digest.hexdigest(), "bytes": metadata.st_size}


def inventory(root: Path) -> dict:
    pin = json.loads(PINS.read_text(encoding="utf-8"))["source"]
    version = pin["directory"].removeprefix("wine-")
    if not re.fullmatch(r"wine-[0-9]+(?:\.[0-9]+)+(?:-rc[0-9]+)?", pin["directory"]):
        raise ValueError("Wine source pin does not name a versioned source directory")
    if not re.fullmatch(r"[0-9a-f]{64}", pin["sha256"]):
        raise ValueError("Wine source pin has an invalid SHA-256")
    files = []
    for name in (WINDOWS, UNIX, DATA):
        folder = directory(root, name, optional=name == DATA)
        if folder is not None:
            files.extend(
                file_row(path, root, windows=name == WINDOWS, unix=name == UNIX)
                for path in regular_files(root, folder)
            )
    if (root / "bin").exists():
        directory(root, "bin")
    server_path = root / SERVER
    if server_path.exists():
        files.append(file_row(server_path, root, server=True))
    missing = REQUIRED - {row["path"] for row in files}
    if missing:
        raise ValueError(f"missing required distribution file: {', '.join(sorted(missing))}")
    return {
        "schema": 1,
        "artifact": "hitode-wine64",
        "wine": version,
        "guest_arch": "x86_64",
        "wineserver_host": "in-process" if not server_path.exists() else "linux-x86_64",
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


def verify(root: Path, record: dict):
    path = directory(root, MANIFEST_DIR) / MANIFEST
    if not stat.S_ISREG(path.lstat().st_mode):
        raise ValueError(f"{MANIFEST_DIR}/{MANIFEST}: expected a regular manifest file")
    saved = json.loads(path.read_text(encoding="utf-8"))
    if json.dumps(saved, sort_keys=True) != json.dumps(record, sort_keys=True):
        raise ValueError("manifest does not match the project pin or the distribution inventory")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("create", "verify"))
    parser.add_argument("dist", type=Path)
    args = parser.parse_args()
    try:
        root = args.dist.resolve(strict=True)
        record = inventory(root)
        (create if args.action == "create" else verify)(root, record)
    except (OSError, ValueError) as error:
        print(f"Wine64 distribution: {error}", file=sys.stderr)
        return 1
    print(f"Wine64 distribution: {args.action} OK ({len(record['files'])} files)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
