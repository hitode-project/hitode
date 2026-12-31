"""Split the unsigned arm64 APK before zipalign and signing.

Usage: python3 tools/android/split_symbols.py INPUT.apk OUTPUT.apk SYMBOLS.zip NDK_BIN
The debug companion works as HITODE_ANDROID_LIB. Never relink for symbols.
"""
from copy import copy
from hashlib import sha256
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import zipfile

LIB = "lib/arm64-v8a/libadv_launcher.so"


def sections(data):
    """ELF64 little-endian section headers keyed by name."""
    if data[:6] != b"\x7fELF\x02\x01" or struct.unpack_from("<H", data, 18)[0] != 183:
        raise ValueError("expected an arm64 ELF library")
    start = struct.unpack_from("<Q", data, 40)[0]
    size, count, names = struct.unpack_from("<HHH", data, 58)
    headers = [struct.unpack_from("<IIQQQQ", data, start + i * size) for i in range(count)]
    base = headers[names][4]
    return {data[base + index:data.index(0, base + index)]: values for index, *values in headers}


def symbol_rows(data, headers):
    _, _, _, start, length = headers[b".symtab"]
    strings = headers[b".strtab"][3]
    for row in struct.iter_unpack("<I20s", data[start:start + length]):
        at = strings + row[0]
        yield data[at:data.index(0, at)], row[1]


def check_release(data):
    """Require line tables before splitting and Android 10 compatible RELR."""
    headers = sections(data)
    if b".debug_line" not in headers or not headers[b".debug_line"][-1]:
        raise ValueError("release library lacks source line tables")
    _, _, _, start, length = headers[b".dynamic"]
    tags = dict(struct.iter_unpack("<QQ", data[start:start + length]))
    # DT_ANDROID_RELR, DT_ANDROID_RELRSZ, DT_ANDROID_RELRENT.
    if not (tags.get(0x6fffe000) and tags.get(0x6fffe001) and tags.get(0x6fffe003) == 8):
        raise ValueError("missing Android RELR dynamic tags")


def verify(original, stripped, companion):
    before, after, symbols = map(sections, (original, stripped, companion))
    for name in (b".symtab", b".strtab"):
        if name in after or name not in before or name not in symbols:
            raise ValueError(f"missing or unsplit {name!r}")
        if symbols[name][0] == 8 or not symbols[name][-1]:
            raise ValueError(f"incomplete {name!r}")
    # llvm-objcopy can repack strings. Compare every resolved name and record.
    if any(a != b for a, b in zip(symbol_rows(original, before),
                                  symbol_rows(companion, symbols), strict=True)):
        raise ValueError("debug companion changed symbol records")
    for name, fields in before.items():
        kind, flags, _, offset, size = fields
        if name.startswith(b".debug_"):
            if name in after or name not in symbols or symbols[name][-1] != size:
                raise ValueError(f"missing or unsplit {name!r}")
            at = symbols[name][3]
            if original[offset:offset + size] != companion[at:at + size]:
                raise ValueError(f"changed debug section {name!r}")
        if not flags & 2:  # SHF_ALLOC
            continue
        if fields != after.get(name) or (kind != 8 and
                original[offset:offset + size] != stripped[offset:offset + size]):
            raise ValueError(f"strip changed loaded section {name!r}")


def write_player(apk, output, stripped):
    with zipfile.ZipFile(output, "w") as out:
        for source in apk.infolist():
            entry = copy(source)
            if entry.filename == LIB:
                # zipalign recalculates alignment for the replacement library.
                entry.extra = b""
                out.writestr(entry, stripped)
            else:
                out.writestr(entry, apk.read(source))


def split(source, output, archive, tools):
    with tempfile.TemporaryDirectory(dir=output.parent) as tmp, zipfile.ZipFile(source) as apk:
        full = Path(tmp) / "original.so"
        debug = Path(tmp) / "libadv_launcher.so"
        player = Path(tmp) / "player.so"
        original = apk.read(LIB)
        check_release(original)
        full.write_bytes(original)
        subprocess.run([tools / "llvm-objcopy", "--only-keep-debug", full, debug], check=True)
        subprocess.run([tools / "llvm-strip", "--strip-unneeded", "-o", player, full], check=True)
        stripped = player.read_bytes()
        verify(original, stripped, debug.read_bytes())
        with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as out:
            out.write(debug, debug.name)
            out.writestr("SHA256SUMS.txt", f"{sha256(stripped).hexdigest()}  {LIB}\n")
        write_player(apk, output, stripped)


if __name__ == "__main__":
    split(*(Path(arg) for arg in sys.argv[1:]))
