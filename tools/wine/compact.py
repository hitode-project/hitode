"""Stage the pinned Wine installation for the player, keeping the input intact.
win64_dist.py trims the modules of the downloadable Win64 layer the same way.

Usage: python3 tools/wine/compact.py DIST CACHE
Prints the staged directory. Only linked PE32 and PE32+ files with the pinned
MinGW symbol layout are eligible. Keep the original distribution for build tools.
"""
import hashlib
from pathlib import Path
import shutil
import struct
import sys
import tempfile

import identity


def checksum(data: bytes) -> int:
    """PE checksum with the checksum field already cleared."""
    words = memoryview(data + bytes(len(data) % 2)).cast("H")
    total = sum(words) if sys.byteorder == "little" else sum((w >> 8) | ((w & 255) << 8) for w in words)
    while total >> 16:
        total = (total & 65535) + (total >> 16)
    return total + len(data)


def compact(data: bytes) -> bytes:
    """Remove the trailing COFF tables, leaving the PE exports and unwind data."""
    if len(data) < 64 or data[:2] != b"MZ":
        return data
    pe = struct.unpack_from("<I", data, 60)[0]
    if pe < 64 or pe + 24 > len(data):
        return data
    signature = data[pe:pe + 6]
    if signature == b"PE\0\0L\x01":
        expected_optional, expected_magic, dir_offset = 224, b"\x0b\x01", 96
    elif signature == b"PE\0\0d\x86":
        expected_optional, expected_magic, dir_offset = 240, b"\x0b\x02", 112
    else:
        return data
    if pe + 24 + expected_optional > len(data):
        return data
    count, start, number, optional = struct.unpack_from("<HxxxxIIH", data, pe + 6)
    if not start or not number or optional != expected_optional or data[pe + 24:pe + 26] != expected_magic:
        return data
    # Don't touch signed images, external debug records or overlays.
    directories = pe + 24 + dir_offset
    if any(data[directories + 8*i:directories + 8*i + 8] != bytes(8) for i in (4, 6)):
        return data
    strings = start + 18 * number
    if strings + 4 > len(data) or strings + struct.unpack_from("<I", data, strings)[0] != len(data):
        return data
    sections = pe + 24 + optional
    headers = struct.unpack_from("<I", data, pe + 84)[0]
    if not count or not sections + count * 40 <= headers <= start:
        return data
    unwind = None
    for i in range(count):
        at = sections + 40 * i
        size, offset = struct.unpack_from("<II", data, at + 16)
        if offset + size > start or any(data[at + 24:at + 36]):
            return data
        # Wine 11 pe_map_file ignores the string table with zero symbols.
        # dwarf2_parse also accepts LLD's inline eight-byte unwind section name.
        if data[at] == ord("/"):
            if (unwind is not None or data[at:at + 8] != b"/4" + bytes(6)
                    or data[strings + 4:strings + 14] != b".eh_frame\0"):
                return data
            unwind = at

    result = bytearray(data[:start])
    if unwind is not None:
        result[unwind:unwind + 8] = b".eh_fram"
    struct.pack_into("<II", result, pe + 12, 0, 0)
    struct.pack_into("<I", result, pe + 88, 0)
    struct.pack_into("<I", result, pe + 88, checksum(result))
    return bytes(result)


def trim(root: Path) -> None:
    """Compact the modules of both widths under `root` in place, with the identity
    table of each."""
    for modules_dir, output_dir in (
        (identity.MODULES, identity.OUTPUT),
        (identity.MODULES64, identity.OUTPUT64),
    ):
        modules_root = root / modules_dir
        if not modules_root.is_dir():
            continue
        for path in modules_root.iterdir():
            table = root / output_dir / (path.name.lower() + ".tsv")
            if not table.is_file():
                continue
            original = path.read_bytes()
            packed = compact(original)
            if packed is original:
                continue
            before, after = identity.Image(original), identity.Image(packed)
            # Hitode's identity rows came from the full build. Never regenerate
            # them from a player image. Check all mapped payloads, not just code.
            if (after.symbols or after.symbol_count or before.sections != after.sections
                    or before.headers != after.headers or len(packed) != before.symbols
                    or original[before.headers:before.symbols] != packed[after.headers:]):
                raise ValueError(f"{path.name}: changed Wine image contents")
            header, rows = table.read_bytes().split(b"\n", 1)
            if int(header, 16) != identity.fnv1a64(original[:before.headers]):
                raise ValueError(f"{path.name}: mismatched Wine identity")
            path.write_bytes(packed)
            table.write_bytes(b"%016x\n" % identity.fnv1a64(packed[:after.headers]) + rows)


def stage(source: Path, cache: Path) -> Path:
    key = hashlib.sha256(Path(__file__).read_bytes() + Path(identity.__file__).read_bytes())
    for path in sorted(source.rglob("*")):
        key.update(path.relative_to(source).as_posix().encode() + b"\0")
        if path.is_file():
            key.update(hashlib.sha256(path.read_bytes()).digest())
    target = cache / key.hexdigest()
    if target.is_dir():
        return target
    cache.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(dir=cache) as tmp:
        root = Path(tmp) / "player"
        shutil.copytree(source, root)
        trim(root)
        try:
            root.rename(target)
        except OSError:
            if not target.is_dir():
                raise
    return target


if __name__ == "__main__":
    print(stage(Path(sys.argv[1]), Path(sys.argv[2])))
