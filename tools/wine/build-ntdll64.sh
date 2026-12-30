#!/bin/sh
# Build a Wine64 PE/ELF component pair for loader checks, not a distribution.
set -eu
export LC_ALL=C
if [ "$#" -lt 2 ] || [ "$#" -gt 3 ]; then
    echo "usage: $0 WINE_SOURCE_ARCHIVE NEW_WORK_DIR [JOBS]" >&2
    exit 2
fi
jobs=${3:-2}
case "$jobs" in
    ''|0|*[!0-9]*) echo "JOBS must be a positive integer" >&2; exit 2 ;;
esac
if ! [ "$jobs" -gt 0 ]; then
    echo "JOBS must be a positive integer" >&2
    exit 2
fi
if [ "$(uname -s):$(uname -m)" != Linux:x86_64 ]; then
    echo "this component build needs x86_64 Linux" >&2
    exit 1
fi
for tool in gcc make flex bison python3 x86_64-w64-mingw32-gcc x86_64-w64-mingw32-objdump readelf; do
    command -v "$tool" >/dev/null || { echo "$tool is required" >&2; exit 1; }
done

tools=$(cd "$(dirname "$0")" && pwd)
expected=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["source"]["sha256"])' \
    "$tools/../release/wine.json")
digest=$(sha256sum <"$1")
if [ "${digest%% *}" != "$expected" ]; then
    echo "Wine source archive does not match the project pin" >&2
    exit 1
fi
# A new tree ensures neither previously patched sources nor i386 artifacts enter the build.
mkdir "$2"
root=$(cd "$2" && pwd)
mkdir "$root/source" "$root/build"
tar -xJf "$1" -C "$root/source"
cd "$root/build"

../source/wine-11.0/configure --enable-win64 --enable-archs=x86_64 \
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
