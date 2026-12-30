#!/usr/bin/env python3
"""Write the code identity table of a Wine distribution.

usage: identity.py DIST STRIPPED_DIST [PE_MODULE ...]

DIST is the installation with debug information, as build-media.sh leaves
it; STRIPPED_DIST is the runtime distribution. For every PE module in
lib/wine/i386-windows the table records a hash of the stripped image's
headers, which the runtime compares with the headers of a mapped image,
and every function from the COFF symbol table of the unstripped image
except import thunks: its RVA, size, a hash of its bytes with base
relocations masked, and its undecorated name. Rows of two fields follow:
the RVA and name of each static data symbol whose name is unique in the
module, which native code resolves instead of pinning addresses. Each module's table is
written to STRIPPED_DIST/share/hitode/identity/<module>.tsv, so the runtime
reads only the tables of the modules it maps. Unix i386 ELF modules use
their ELF and program headers, STT_FUNC symbols (including local symbols),
local STT_OBJECT symbols for the data rows, and the dwords patched by dynamic
relocations.
When PE module names are supplied, update only those identity tables.
"""

import re
import struct
import sys
from pathlib import Path

MODULES = "lib/wine/i386-windows"
MODULES64 = "lib/wine/x86_64-windows"
UNIX_MODULES = "lib/wine/i386-unix"
OUTPUT = "share/hitode/identity"
OUTPUT64 = "share/hitode/identity/x86_64-windows"
IMAGE_FILE_MACHINE_I386 = 0x014C
IMAGE_FILE_MACHINE_AMD64 = 0x8664
IMAGE_SCN_CNT_CODE = 0x20
IMAGE_REL_BASED_HIGHLOW = 3
IMAGE_REL_BASED_DIR64 = 10
DT_FUNCTION = 0x20


def fnv1a64(data: bytes) -> int:
    value = 0xCBF29CE484222325
    for byte in data:
        value = ((value ^ byte) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return value


class Image:
    def __init__(self, data: bytes):
        self.data = data
        if len(data) < 0x40 or data[:2] != b"MZ":
            raise ValueError("not a PE image")
        pe = struct.unpack_from("<I", data, 0x3C)[0]
        if pe + 24 > len(data) or data[pe : pe + 4] != b"PE\0\0":
            raise ValueError("not a PE image")
        self.machine, count, self.symbols, self.symbol_count, optional = struct.unpack_from(
            "<HHxxxxIIH", data, pe + 4
        )
        opt_start = pe + 24
        opt_end = opt_start + optional
        if opt_end > len(data) or optional < 2:
            raise ValueError("truncated PE optional header")
        magic = struct.unpack_from("<H", data, opt_start)[0]
        if self.machine == IMAGE_FILE_MACHINE_I386 and magic == 0x10B:
            fixed_optional = 96
            self.reloc_width = 4
            reloc_kind = IMAGE_REL_BASED_HIGHLOW
        elif self.machine == IMAGE_FILE_MACHINE_AMD64 and magic == 0x20B:
            fixed_optional = 112
            self.reloc_width = 8
            reloc_kind = IMAGE_REL_BASED_DIR64
        else:
            raise ValueError(
                f"unsupported or mismatched PE machine/magic ({self.machine:#x}/{magic:#x})"
            )
        if optional < fixed_optional:
            raise ValueError("truncated PE optional header")
        self.headers = struct.unpack_from("<I", data, opt_start + 60)[0]
        num_dirs = struct.unpack_from("<I", data, opt_start + fixed_optional - 4)[0]
        data_dirs = opt_start + fixed_optional
        if num_dirs > 5 and data_dirs + 6 * 8 <= opt_end:
            reloc_rva, reloc_size = struct.unpack_from("<II", data, data_dirs + 5 * 8)
        else:
            reloc_rva, reloc_size = 0, 0
        table = opt_end
        if table + count * 40 > len(data):
            raise ValueError("truncated PE section table")
        self.sections = []
        for i in range(count):
            _, vsize, va, raw_size, raw = struct.unpack_from("<8sIIII", data, table + 40 * i)
            flags = struct.unpack_from("<I", data, table + 40 * i + 36)[0]
            self.sections.append((va, vsize, raw, raw_size, flags))
        self.relocated = set()
        if reloc_size:
            span = self._raw_span(reloc_rva)
            if span is not None:
                offset, section_raw_end = span
                end = min(offset + reloc_size, section_raw_end)
                while offset + 8 <= end:
                    page, size = struct.unpack_from("<II", data, offset)
                    if size < 8 or size % 2 != 0 or offset + size > end:
                        break
                    for (entry,) in struct.iter_unpack("<H", data[offset + 8 : offset + size]):
                        if entry >> 12 == reloc_kind:
                            self.relocated.add(page + (entry & 0xFFF))
                    offset += size

    def _raw_span(self, rva: int):
        for va, vsize, raw, raw_size, _ in self.sections:
            mem_size = vsize or raw_size
            limit = min(mem_size, raw_size)
            if va <= rva < va + limit:
                return raw + rva - va, min(raw + limit, len(self.data))
        return None

    def offset(self, rva: int):
        span = self._raw_span(rva)
        return span[0] if span is not None else None

    def read_mapped(self, rva: int, size: int) -> bytes:
        """Mapped bytes for `[rva, rva + size)` inside its containing section.

        Bytes past `SizeOfRawData` within `VirtualSize` are zero-filled per PE
        section mapping semantics instead of reading trailing file data.
        """
        if size <= 0:
            return b""
        for va, vsize, raw, raw_size, _ in self.sections:
            mem_size = vsize or raw_size
            sec_end = va + mem_size
            if va <= rva < sec_end:
                clamped = min(size, sec_end - rva)
                rel = rva - va
                raw_avail = max(0, min(raw_size, mem_size) - rel)
                file_copy = min(clamped, raw_avail)
                out = bytearray(clamped)
                if file_copy > 0:
                    start = raw + rel
                    chunk = self.data[start : start + file_copy]
                    out[: len(chunk)] = chunk
                return bytes(out)
        return b""

    def masked(self, rva: int, size: int) -> bytes:
        """The bytes at `rva`, with every relocated slot zeroed."""
        code = bytearray(self.read_mapped(rva, size))
        actual = len(code)
        if not actual:
            return b""
        width = getattr(self, "reloc_width", 4)
        for at in range(rva - (width - 1), rva + actual):
            if at in self.relocated:
                for i in range(max(at, rva), min(at + width, rva + actual)):
                    code[i - rva] = 0
        return bytes(code)

    def symbol_name(self, name: str) -> str:
        """Undecorate i386 symbols only; preserve exact symbol names on AMD64."""
        return undecorate(name) if self.machine == IMAGE_FILE_MACHINE_I386 else name

    def functions(self):
        """(rva, name) of every function symbol, by address."""
        data, strings = self.data, self.symbols + 18 * self.symbol_count
        found, index = {}, 0
        while index < self.symbol_count:
            at = self.symbols + 18 * index
            name, value, section, kind, _, aux = struct.unpack_from("<8sIhHBB", data, at)
            index += 1 + aux
            if kind != DT_FUNCTION or section <= 0:
                continue
            if name[:4] == b"\0\0\0\0":
                start = strings + struct.unpack_from("<I", name, 4)[0]
                name = data[start : data.index(b"\0", start)]
            va, _, _, _, flags = self.sections[section - 1]
            if flags & IMAGE_SCN_CNT_CODE:
                found.setdefault(va + value, name.rstrip(b"\0").decode())
        return sorted(found.items())

    def variables(self):
        """(rva, name) of every static data symbol outside code sections.

        Wine keeps module state file-static; the external data symbols are
        mostly the GUIDs every module links from the uuid libraries.
        """
        data, strings = self.data, self.symbols + 18 * self.symbol_count
        found, index = [], 0
        while index < self.symbol_count:
            at = self.symbols + 18 * index
            name, value, section, kind, storage, aux = struct.unpack_from("<8sIhHBB", data, at)
            index += 1 + aux
            # IMAGE_SYM_CLASS_STATIC; section symbols carry an aux record.
            if kind == DT_FUNCTION or section <= 0 or storage != 3 or aux:
                continue
            if name[:4] == b"\0\0\0\0":
                start = strings + struct.unpack_from("<I", name, 4)[0]
                name = data[start : data.index(b"\0", start)]
            name = name.rstrip(b"\0").decode()
            va, _, _, _, flags = self.sections[section - 1]
            if not flags & IMAGE_SCN_CNT_CODE and not name.startswith((".", "__imp_", "_imp__")):
                found.append((va + value, self.symbol_name(name)))
        return found

    def code_end(self, rva: int) -> int:
        for va, vsize, _, raw_size, _ in self.sections:
            mem_size = vsize or raw_size
            if va <= rva < va + mem_size:
                return va + mem_size
        return rva


def undecorate(name: str) -> str:
    """`_name@8`, `@name@8` and `_name` as `name`."""
    if name[:1] in "_@":
        name = name[1:]
    return re.sub(r"@\d+$", "", name)


def module_rows(debug: Image, stripped: Image) -> list[str]:
    rows = [f"{fnv1a64(stripped.data[: stripped.headers]):016x}"]
    functions = debug.functions()
    for i, (rva, symbol) in enumerate(functions):
        end = functions[i + 1][0] if i + 1 < len(functions) else stripped.code_end(rva)
        end = min(end, stripped.code_end(rva))
        code = stripped.masked(rva, end - rva) if end > rva else b""
        # jmp [import]: the thunk of an imported function.
        if not code or code[:2] == b"\xff\x25" and end - rva <= 8:
            continue
        digest = fnv1a64(code) & 0xFFFFFFFF
        rows.append(f"{rva:x}\t{end - rva:x}\t{digest:08x}\t{debug.symbol_name(symbol)}")
    return rows + variable_rows(debug.variables())


def variable_rows(variables) -> list[str]:
    """Rows of the data symbols whose names name one address.

    GCC names a function-local static `name.N`, N counting statics across
    the translation unit, so the suffix moves with unrelated source edits;
    the row keeps the source name.
    """
    addresses: dict[str, set[int]] = {}
    for rva, name in variables:
        addresses.setdefault(re.sub(r"\.\d+$", "", name), set()).add(rva)
    unique = sorted((rvas.pop(), name) for name, rvas in addresses.items() if len(rvas) == 1)
    return [f"{rva:x}\t{name}" for rva, name in unique]


class Elf:
    def __init__(self, data: bytes):
        self.data = data
        if data[:6] != b"\x7fELF\x01\x01" or struct.unpack_from("<HH", data, 16) != (3, 3):
            raise ValueError("not an i386 ELF shared object")
        phoff, shoff = struct.unpack_from("<II", data, 28)
        phsize, phnum, shsize, shnum = struct.unpack_from("<HHHH", data, 42)
        self.headers = max(52, phoff + phsize * phnum)
        self.sections = [
            struct.unpack_from("<10I", data, shoff + i * shsize) for i in range(shnum)
        ]
        self.segments = [
            struct.unpack_from("<8I", data, phoff + i * phsize) for i in range(phnum)
        ]
        self.relocated = set()
        for _, kind, flags, _, offset, size, _, _, _, entsize in self.sections:
            if kind == 9 and flags & 2:  # allocated SHT_REL, not debug relocations
                for at in range(offset, offset + size, entsize):
                    address, info = struct.unpack_from("<II", data, at)
                    if info & 0xff in (1, 2, 6, 7, 8):
                        self.relocated.add(address)

    def offset(self, rva: int):
        for kind, offset, va, _, size, _, _, _ in self.segments:
            if kind == 1 and va <= rva < va + size:
                return offset + rva - va
        return None

    def read_mapped(self, rva: int, size: int) -> bytes:
        if size <= 0:
            return b""
        for kind, offset, va, _, filesz, memsz, _, _ in self.segments:
            if kind == 1 and va <= rva < va + memsz:
                clamped = min(size, va + memsz - rva)
                rel = rva - va
                raw_avail = max(0, filesz - rel)
                file_copy = min(clamped, raw_avail)
                out = bytearray(clamped)
                if file_copy > 0:
                    start = offset + rel
                    chunk = self.data[start : start + file_copy]
                    out[: len(chunk)] = chunk
                return bytes(out)
        return b""

    masked = Image.masked

    def symbols(self, kind: int, local: bool = False):
        """(value, size, name) of every sized symbol of `kind`, locals
        included, or only the locals."""
        for _, section_kind, _, _, offset, size, link, _, _, entsize in self.sections:
            if section_kind != 2:  # SHT_SYMTAB
                continue
            strings = self.sections[link][4]
            for at in range(offset, offset + size, entsize):
                name, value, length, info, _, section = struct.unpack_from("<IIIBBH", self.data, at)
                if info & 0xf != kind or not length or not section or (local and info >> 4):
                    continue
                start = strings + name
                yield value, length, self.data[start : self.data.index(b"\0", start)].decode()

    def functions(self):
        found = {}
        for value, length, name in self.symbols(2):  # STT_FUNC
            found.setdefault(value, (length, name))
        return sorted(found.items())

    def variables(self):
        return [(value, name) for value, _, name in self.symbols(1, local=True)]  # STT_OBJECT


def elf_rows(debug: Elf, stripped: Elf) -> list[str]:
    rows = [f"{fnv1a64(stripped.data[: stripped.headers]):016x}"]
    for rva, (size, name) in debug.functions():
        code = stripped.masked(rva, size)
        rows.append(f"{rva:x}\t{size:x}\t{fnv1a64(code) & 0xffffffff:08x}\t{name}")
    return rows + variable_rows(debug.variables())


def write_pe_tables(windows: Path, debug_root: Path, output: Path, names: list[str]) -> None:
    if not windows.is_dir() or not debug_root.is_dir():
        return
    output.mkdir(parents=True, exist_ok=True)
    paths = [windows / name for name in names] if names else sorted(windows.iterdir())
    for path in paths:
        try:
            image = Image(path.read_bytes())
            debug = Image((debug_root / path.name).read_bytes())
        except (ValueError, struct.error, FileNotFoundError):
            continue
        rows = module_rows(debug, image)
        (output / f"{path.name.lower()}.tsv").write_text("\n".join(rows) + "\n")


def main(argv: list[str]) -> int:
    if len(argv) < 2:
        print(__doc__.strip().splitlines()[2], file=sys.stderr)
        return 2
    dist, stripped = Path(argv[0]), Path(argv[1])
    names = argv[2:]
    debug_wine = next(
        (p for p in (dist / "usr/local/lib/wine", dist / "lib/wine") if p.is_dir()),
        None,
    )
    if debug_wine is None:
        print(f"missing lib/wine under {dist}", file=sys.stderr)
        return 1
    output = stripped / OUTPUT
    debug_root = debug_wine / "i386-windows"
    if (stripped / MODULES).is_dir() and debug_root.is_dir():
        write_pe_tables(stripped / MODULES, debug_root, output, names)
    debug_root64 = debug_wine / "x86_64-windows"
    if (stripped / MODULES64).is_dir() and debug_root64.is_dir():
        write_pe_tables(stripped / MODULES64, debug_root64, stripped / OUTPUT64, names)
    if names:
        return 0
    unix_debug = debug_wine / "i386-unix"
    if (stripped / UNIX_MODULES).is_dir() and unix_debug.is_dir():
        output.mkdir(parents=True, exist_ok=True)
        for path in sorted((stripped / UNIX_MODULES).glob("*.so")):
            image = Elf(path.read_bytes())
            debug = Elf((unix_debug / path.name).read_bytes())
            rows = elf_rows(debug, image)
            (output / f"{path.name.lower()}.tsv").write_text("\n".join(rows) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
