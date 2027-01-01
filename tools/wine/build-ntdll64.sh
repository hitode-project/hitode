#!/bin/sh
# Build a Wine64 PE/ELF ntdll component pair on Linux x86_64 for loader checks,
# not a full distribution.
# Usage: build-ntdll64.sh WINE_SOURCE_ARCHIVE NEW_WORK_DIR [JOBS]
set -eu
unset CDPATH
export LC_ALL=C

if [ "$#" -lt 2 ] || [ "$#" -gt 3 ]; then
    echo "usage: $0 WINE_SOURCE_ARCHIVE NEW_WORK_DIR [JOBS]" >&2
    exit 2
fi

archive_arg=$1
work_arg=$2
jobs=${3:-2}
case "$jobs" in
    ''|0|*[!0-9]*)
        echo "build-ntdll64.sh: JOBS must be a positive integer" >&2
        exit 2
        ;;
esac
if ! [ "$jobs" -gt 0 ]; then
    echo "build-ntdll64.sh: JOBS must be a positive integer" >&2
    exit 2
fi

host_platform="$(uname -s):$(uname -m)"
if [ "$host_platform" != Linux:x86_64 ]; then
    echo "build-ntdll64.sh: building Wine64 components requires Linux x86_64 (detected $host_platform)" >&2
    exit 1
fi

for tool in gcc make flex bison tar sha256sum python3 x86_64-w64-mingw32-gcc x86_64-w64-mingw32-objdump readelf; do
    command -v "$tool" >/dev/null || { echo "build-ntdll64.sh: $tool is required" >&2; exit 1; }
done

tools=$(cd -- "$(dirname -- "$0")" >/dev/null && pwd)
if [ ! -f "$archive_arg" ]; then
    echo "build-ntdll64.sh: Wine source archive not found: $archive_arg" >&2
    exit 1
fi
archive_dir=$(cd -- "$(dirname -- "$archive_arg")" >/dev/null && pwd)
archive="$archive_dir/$(basename -- "$archive_arg")"

pin_info=$(python3 -c '
import json, sys
source = json.load(open(sys.argv[1], encoding="utf-8"))["source"]
print(source["sha256"])
print(source["directory"])
' "$tools/../release/wine.json")
expected_sha256=$(printf '%s\n' "$pin_info" | sed -n '1p')
source_dir=$(printf '%s\n' "$pin_info" | sed -n '2p')

digest=$(sha256sum <"$archive")
if [ "${digest%% *}" != "$expected_sha256" ]; then
    echo "build-ntdll64.sh: Wine source archive does not match tools/release/wine.json" >&2
    exit 1
fi

# A new tree ensures neither previously patched sources nor i386 artifacts enter the build.
mkdir -- "$work_arg"
root=$(cd -- "$work_arg" >/dev/null && pwd)
mkdir "$root/source" "$root/build"
tar -xJf "$archive" -C "$root/source"
if [ ! -x "$root/source/$source_dir/configure" ]; then
    echo "build-ntdll64.sh: extracted source is missing $source_dir/configure" >&2
    exit 1
fi

cd "$root/build"
"../source/$source_dir/configure" --enable-win64 --enable-archs=x86_64 \
    --without-x --without-wayland --without-pulse --without-alsa --without-oss \
    --without-gstreamer --without-ffmpeg --without-cups --without-dbus \
    --without-sane --without-gphoto --without-v4l2 --without-pcap --without-usb \
    --without-udev --without-unwind --without-krb5 --without-gssapi \
    --without-netapi --without-opencl --without-vulkan \
    --without-sdl --without-capi --without-xinerama --without-fontconfig \
    --without-gnutls --without-inotify --without-pcsclite --without-freetype

pe=dlls/ntdll/x86_64-windows/ntdll.dll
elf=dlls/ntdll/ntdll.so
make -j"$jobs" "$pe" "$elf"
x86_64-w64-mingw32-objdump -f "$pe" | grep 'file format pei-x86-64' >/dev/null
header=$(readelf -h "$elf")
printf '%s\n' "$header" | grep -E 'Class:[[:space:]]+ELF64' >/dev/null
printf '%s\n' "$header" | grep -E 'Type:[[:space:]]+DYN' >/dev/null
printf '%s\n' "$header" | grep -E 'Machine:[[:space:]]+Advanced Micro Devices X86-64' >/dev/null

windows="$root/components/lib/wine/x86_64-windows"
unix="$root/components/lib/wine/x86_64-unix"
mkdir -p "$windows" "$unix"
cp "$pe" "$windows/ntdll.dll"
cp "$elf" "$unix/ntdll.so"
printf 'Wine64 component pair: %s\n' "$root/components"
