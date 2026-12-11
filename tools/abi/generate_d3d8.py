#!/usr/bin/env python3
"""Project the Direct3D 8 COM declarations from the pinned mingw-w64 d3d8.h.

The Windows SDK no longer ships d3d8.h, so the pinned mingw-w64 header is the
declaration source. Only slot order, x86 stack kinds and interface IDs are
projected; no header text enters the repository.
"""
import argparse
import hashlib
import json
from pathlib import Path
import re
import struct
from uuid import UUID

from generate_d3d7 import DATA, replace_section

D3D8_MARKER = "# Direct3D 8 from the pinned mingw-w64 d3d8.h."

RETURNS = {
    "HRESULT": ("i32", "HRESULT"),
    "ULONG": ("u32", "ULONG"),
    "UINT": ("u32", "UINT"),
    "DWORD": ("u32", "DWORD"),
    "WINBOOL": ("i32", "BOOL"),
    "D3DRESOURCETYPE": ("i32", "D3DRESOURCETYPE"),
    "HMONITOR": ("handle", "HMONITOR"),
    "void": ("void", "void"),
}
SCALARS = {
    "DWORD": "u32",
    "UINT": "u32",
    "D3DCOLOR": "u32",
    "D3DFORMAT": "u32",
    "WINBOOL": "i32",
    "float": "f32",
    "HWND": "handle",
    "D3DBACKBUFFER_TYPE": "i32",
    "D3DCUBEMAP_FACES": "i32",
    "D3DDEVTYPE": "i32",
    "D3DMULTISAMPLE_TYPE": "i32",
    "D3DPOOL": "i32",
    "D3DPRIMITIVETYPE": "i32",
    "D3DRENDERSTATETYPE": "i32",
    "D3DRESOURCETYPE": "i32",
    "D3DSTATEBLOCKTYPE": "i32",
    "D3DTEXTURESTAGESTATETYPE": "i32",
    "D3DTRANSFORMSTATETYPE": "i32",
}


def argument_type(argument):
    """The spelled type and x86 kind of one named parameter."""
    argument = " ".join(argument.split()).removeprefix("struct ")
    spelled = re.sub(r"\s*\*", "*", re.fullmatch(r"(.*?)\s*\w+", argument).group(1))
    kind = "ptr" if spelled.endswith("*") or spelled in ("REFIID", "REFGUID") else SCALARS[spelled]
    return spelled.replace("WINBOOL", "BOOL"), kind


def com_rows(header):
    header = re.sub(r"/\*.*?\*/|//[^\n]*", "", header, flags=re.S)
    interfaces = re.findall(
        r'DECLARE_INTERFACE_IID_\((\w+),\s*\w+,\s*"[^"]+"\)\s*\{(.*?)\n\};', header, re.S
    )
    for name, body in interfaces:
        for slot, method in enumerate(body.split(";")[:-1]):
            returned, explicit, plain, arguments = re.fullmatch(
                r"\s*STDMETHOD(?:_\(\s*(\w+)\s*,\s*(\w+)\s*\)|\((\w+)\))\(THIS_?\s*(.*?)\)\s*PURE\s*",
                method,
                re.S,
            ).groups()
            kind, spelled = RETURNS[returned or "HRESULT"]
            parameters = [f"this:{name}*:ptr:1"]
            for index, argument in enumerate(arguments.split(",") if arguments.strip() else []):
                spelled_argument, argument_kind = argument_type(argument)
                parameters.append(f"arg{index}:{spelled_argument}:{argument_kind}:1")
            yield "\t".join((name, str(slot), explicit or plain, kind, spelled, "|".join(parameters)))


def interface_ids(header):
    for name, fields in re.findall(r"DEFINE_GUID\(\s*IID_(IDirect3D\w*8),\s*([^)]*)\)", header):
        a, b, c, *tail = (int(part, 16) for part in fields.split(","))
        yield f"{name}\t{UUID(bytes_le=struct.pack('<IHH8B', a, b, c, *tail))}"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("include", type=Path, help="mingw-w64 i686-w64-mingw32/include directory")
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    manifest = json.loads((DATA / "sdk-source.json").read_text())["direct3d8"]
    path = args.include.resolve() / "d3d8.h"
    if hashlib.sha256(path.read_bytes()).hexdigest() != manifest["headers"]["d3d8.h"]:
        raise SystemExit("mingw-w64 header hash mismatch: d3d8.h")
    header = path.read_text()
    outputs = {
        "sdk-com-input.tsv": (D3D8_MARKER, list(com_rows(header))),
        "gfx-iids-input.tsv": (D3D8_MARKER, sorted(interface_ids(header))),
    }
    for name, (marker, rows) in outputs.items():
        target = DATA / name
        current = target.read_text()
        contents = replace_section(current, marker, rows)
        if args.check:
            if current != contents:
                raise SystemExit(f"Stale {name}")
        else:
            target.write_text(contents)


if __name__ == "__main__":
    main()
