#!/bin/sh
# Build a Hitode Wine64 distribution on Linux x86_64.
# Defaults to a unified Win64+WoW64 build (--enable-archs=x86_64,i386 plus a
# companion scalar-SSE i386 build supplying i386 wineboot.exe, apisetschema.dll,
# and lib/wine/i386-unix/*.so); pass --win64-only for a standalone x86_64 build.
#
# Usage:
#   build-win64.sh [--win64-only] [--no-prefix-template] \
#       WINE_SOURCE_ARCHIVE NEW_WORK_DIR DIST [JOBS]
#
# The source archive must match tools/release/wine.json. Unstripped binaries are
# retained under NEW_WORK_DIR/debug-dist for identity.py; DIST receives stripped
# lib/wine/x86_64-windows, lib/wine/x86_64-unix, lib/wine/i386-windows and
# lib/wine/i386-unix (when unified), share/wine, bin/wineserver,
# share/hitode/identity, share/hitode/prefix (unless --no-prefix-template is
# passed), and share/hitode/win64-dist.json.
set -eu
unset CDPATH
export LC_ALL=C

usage() {
    echo "usage: $0 [--win64-only] [--no-prefix-template] WINE_SOURCE_ARCHIVE NEW_WORK_DIR DIST [JOBS]" >&2
    exit 2
}

win64_only=0
generate_prefix=1
while [ "$#" -gt 0 ]; do
    case "$1" in
        --win64-only)
            win64_only=1
            shift
            ;;
        --no-prefix-template)
            generate_prefix=0
            shift
            ;;
        -h|--help)
            usage
            ;;
        --)
            shift
            break
            ;;
        -*)
            echo "build-win64.sh: unknown option: $1" >&2
            usage
            ;;
        *)
            break
            ;;
    esac
done

if [ "$#" -lt 3 ] || [ "$#" -gt 4 ]; then
    usage
fi

archive_arg=$1
work_arg=$2
dist_arg=$3
jobs=${4:-2}
case "$jobs" in
    ''|0|*[!0-9]*)
        echo "build-win64.sh: JOBS must be a positive integer" >&2
        exit 2
        ;;
esac
if ! [ "$jobs" -gt 0 ]; then
    echo "build-win64.sh: JOBS must be a positive integer" >&2
    exit 2
fi

host_platform="$(uname -s):$(uname -m)"
if [ "$host_platform" != Linux:x86_64 ]; then
    echo "build-win64.sh: building Wine64 requires Linux x86_64 (detected $host_platform)" >&2
    exit 1
fi

required_tools="gcc make flex bison patch tar sha256sum python3 strip x86_64-w64-mingw32-gcc x86_64-w64-mingw32-strip"
if [ "$win64_only" -eq 0 ]; then
    required_tools="$required_tools i686-w64-mingw32-gcc i686-w64-mingw32-strip"
fi
for tool in $required_tools; do
    command -v "$tool" >/dev/null || { echo "build-win64.sh: $tool is required" >&2; exit 1; }
done

tools=$(cd -P -- "$(dirname -- "$0")" >/dev/null && pwd -P)
if [ ! -f "$archive_arg" ]; then
    echo "build-win64.sh: Wine source archive not found: $archive_arg" >&2
    exit 1
fi
archive_dir=$(cd -P -- "$(dirname -- "$archive_arg")" >/dev/null && pwd -P)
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
    echo "build-win64.sh: Wine source archive does not match tools/release/wine.json" >&2
    exit 1
fi

strip_trailing_slashes() {
    p=$1
    while [ "$p" != / ] && [ "${p%/}" != "$p" ]; do
        p=${p%/}
    done
    printf '%s\n' "$p"
}

check_disjoint_paths() {
    relation=$(python3 -c '
import os, sys
a = os.path.realpath(sys.argv[1])
b = os.path.realpath(sys.argv[2])
print("overlap" if a == b or os.path.commonpath([a, b]) in (a, b) else "disjoint")
' "$1" "$2")
    if [ "$relation" != disjoint ]; then
        echo "build-win64.sh: WORK and DIST must not overlap or nest" >&2
        return 1
    fi
}

# Strip trailing slashes (except "/") so -L catches symlinked DIST/WORK arguments.
dist_check=$(strip_trailing_slashes "$dist_arg")
work_check=$(strip_trailing_slashes "$work_arg")
if [ -L "$dist_check" ]; then
    echo "build-win64.sh: DIST must not be a symlink: $dist_arg" >&2
    exit 1
fi
if [ -e "$dist_check" ] && [ ! -d "$dist_check" ]; then
    echo "build-win64.sh: DIST must be an empty directory: $dist_arg" >&2
    exit 1
fi
if [ -e "$work_check" ] || [ -L "$work_check" ]; then
    echo "build-win64.sh: WORK must not already exist: $work_arg" >&2
    exit 1
fi
check_disjoint_paths "$work_check" "$dist_check" || exit 1

mkdir -p -- "$dist_check"
if [ -L "$dist_check" ]; then
    echo "build-win64.sh: DIST must not be a symlink: $dist_arg" >&2
    exit 1
fi
dist=$(cd -P -- "$dist_check" >/dev/null && pwd -P)
if ! existing=$(find "$dist" -mindepth 1 -maxdepth 1 -print -quit); then
    echo "build-win64.sh: failed to inspect DIST: $dist" >&2
    exit 1
fi
if [ -n "$existing" ]; then
    echo "build-win64.sh: DIST must be empty for a fresh build" >&2
    exit 1
fi

mkdir -- "$work_arg"
root=$(cd -P -- "$work_arg" >/dev/null && pwd -P)
if ! check_disjoint_paths "$root" "$dist"; then
    rmdir -- "$root" 2>/dev/null || true
    exit 1
fi
mkdir "$root/source" "$root/build" "$root/install" "$root/debug-dist"
tar -xJf "$archive" -C "$root/source"
source="$root/source/$source_dir"
if [ ! -x "$source/configure" ]; then
    echo "build-win64.sh: extracted source is missing $source_dir/configure" >&2
    exit 1
fi

for patch_file in "$tools"/patches/*.patch; do
    [ -f "$patch_file" ] || continue
    patch -d "$source" -p1 -s --forward <"$patch_file"
done

if [ "$win64_only" -eq 0 ]; then
    archs="x86_64,i386"
    manifest_layout="unified"
else
    archs="x86_64"
    manifest_layout="win64-only"
fi

# 1. Primary Win64 (or Win64+WoW64) build.
# Relative source and DESTDIR paths keep host build directories out of __FILE__
# and avoid whitespace splitting inside Wine's unquoted $(DESTDIR) recipes.
cd "$root/build"
"../source/$source_dir/configure" --enable-win64 --enable-archs="$archs" \
    --disable-tests --with-mingw --with-freetype \
    --without-x --without-wayland --without-pulse --without-alsa --without-oss \
    --without-gstreamer --without-ffmpeg --without-cups --without-dbus \
    --without-sane --without-gphoto --without-v4l2 --without-pcap --without-usb \
    --without-udev --without-unwind --without-krb5 --without-gssapi \
    --without-netapi --without-opencl --without-vulkan \
    --without-sdl --without-capi --without-xinerama --without-fontconfig \
    --without-gnutls --without-inotify --without-pcsclite --without-osmesa \
    --without-smbios

make -j"$jobs"
# Top-level install-lib installs libs, share/wine, bin/wine loader, and bin/wineserver.
make -j"$jobs" install-lib DESTDIR=../install

# Build the PE winegstreamer module without winegstreamer.so (host supplies Unix side).
enable_winegstreamer=yes ./config.status --recheck
./config.status
make -j"$jobs" dlls/winegstreamer/x86_64-windows/winegstreamer.dll
cp dlls/winegstreamer/x86_64-windows/winegstreamer.dll \
    "$root/install/usr/local/lib/wine/x86_64-windows/winegstreamer.dll"

# 2. Companion i386 scalar-SSE build in unified mode so Hitode's 32-bit
# bootstrap (wineboot.exe, apisetschema.dll) and i386-unix libraries
# (ntdll.so, win32u.so, ws2_32.so) are built and staged alongside Win64.
if [ "$win64_only" -eq 0 ]; then
    mkdir "$root/build-i386" "$root/install-i386"
    cd "$root/build-i386"
    PKG_CONFIG_LIBDIR=/usr/lib/i386-linux-gnu/pkgconfig:/usr/share/pkgconfig \
    "../source/$source_dir/configure" --host=i686-linux-gnu CC='gcc -m32' \
        CFLAGS='-g -O2 -msse2 -mfpmath=sse -fno-tree-vectorize' \
        CROSSCFLAGS='-g -O2 -msse2 -mfpmath=sse -fno-tree-vectorize' \
        --enable-archs=i386 --disable-tests --with-freetype --with-mingw \
        --without-x --without-wayland --without-pulse --without-alsa --without-oss \
        --without-gstreamer --without-ffmpeg --without-cups --without-dbus \
        --without-sane --without-gphoto --without-v4l2 --without-pcap --without-usb \
        --without-udev --without-unwind --without-krb5 --without-gssapi \
        --without-netapi --without-opencl --without-osmesa --without-vulkan \
        --without-sdl --without-capi --without-xinerama --without-fontconfig \
        --without-gnutls --without-inotify --without-pcsclite --without-smbios
    make -j"$jobs"
    make -j"$jobs" install-lib DESTDIR=../install-i386
    PKG_CONFIG_LIBDIR=/usr/lib/i386-linux-gnu/pkgconfig:/usr/share/pkgconfig \
        enable_winegstreamer=yes ./config.status --recheck
    ./config.status
    make -j"$jobs" dlls/winegstreamer/i386-windows/winegstreamer.dll
    cp dlls/winegstreamer/i386-windows/winegstreamer.dll \
        "$root/install-i386/usr/local/lib/wine/i386-windows/winegstreamer.dll"
fi

# 3. Assemble the unstripped debug distribution (retained for identity.py).
debug_local="$root/debug-dist/usr/local"
mkdir -p "$debug_local/lib/wine/x86_64-windows" "$debug_local/lib/wine/x86_64-unix" "$debug_local/share" "$debug_local/bin"
cp -a "$root/install/usr/local/lib/wine/x86_64-windows/." "$debug_local/lib/wine/x86_64-windows/"
cp -a "$root/install/usr/local/lib/wine/x86_64-unix/." "$debug_local/lib/wine/x86_64-unix/"
if [ "$win64_only" -eq 0 ]; then
    mkdir -p "$debug_local/lib/wine/i386-windows" "$debug_local/lib/wine/i386-unix"
    if [ -d "$root/install/usr/local/lib/wine/i386-windows" ]; then
        cp -a "$root/install/usr/local/lib/wine/i386-windows/." "$debug_local/lib/wine/i386-windows/"
    fi
    cp -a "$root/install-i386/usr/local/lib/wine/i386-windows/." "$debug_local/lib/wine/i386-windows/"
    cp -a "$root/install-i386/usr/local/lib/wine/i386-unix/." "$debug_local/lib/wine/i386-unix/"
fi
if [ -d "$root/install/usr/local/share/wine" ]; then
    cp -a "$root/install/usr/local/share/wine" "$debug_local/share/"
fi
if [ -x "$root/install/usr/local/bin/wineserver" ]; then
    cp "$root/install/usr/local/bin/wineserver" "$debug_local/bin/wineserver"
fi

# 4. Stage DIST and strip debug info / build-directory paths before identity,
# prefix generation, and manifest hashing (WINE-MEDIA-7).
windows64="$dist/lib/wine/x86_64-windows"
unix64="$dist/lib/wine/x86_64-unix"
mkdir -p "$windows64" "$unix64" "$dist/share" "$dist/bin"
cp -a "$debug_local/lib/wine/x86_64-windows/." "$windows64/"
cp -a "$debug_local/lib/wine/x86_64-unix/." "$unix64/"
find "$windows64" -type f -exec x86_64-w64-mingw32-strip --strip-debug {} +
find "$unix64" -type f -exec strip --strip-debug {} +

if [ "$win64_only" -eq 0 ]; then
    windows32="$dist/lib/wine/i386-windows"
    unix32="$dist/lib/wine/i386-unix"
    mkdir -p "$windows32" "$unix32"
    cp -a "$debug_local/lib/wine/i386-windows/." "$windows32/"
    cp -a "$debug_local/lib/wine/i386-unix/." "$unix32/"
    find "$windows32" -type f -exec i686-w64-mingw32-strip --strip-debug {} +
    find "$unix32" -type f -exec strip --strip-debug {} +
fi
if [ -d "$debug_local/share/wine" ]; then
    cp -a "$debug_local/share/wine" "$dist/share/"
fi
if [ -x "$debug_local/bin/wineserver" ]; then
    cp "$debug_local/bin/wineserver" "$dist/bin/wineserver"
    strip --strip-debug "$dist/bin/wineserver"
fi

# 5. Generate identity tables from the unstripped/stripped pair.
python3 "$tools/identity.py" "$root/debug-dist" "$dist"

# 6. Generate the prefix template using stripped binaries in a temporary runner
# directory so bin/wine stays out of DIST while every staged file is stripped.
if [ "$generate_prefix" -eq 1 ]; then
    prefix_host="$root/prefix-host"
    mkdir -p "$prefix_host/bin" "$prefix_host/lib" "$prefix_host/share"
    cp -a "$dist/lib/wine" "$prefix_host/lib/"
    if [ -d "$dist/share/wine" ]; then
        cp -a "$dist/share/wine" "$prefix_host/share/"
    fi
    if [ -x "$root/install/usr/local/bin/wine" ]; then
        cp "$root/install/usr/local/bin/wine" "$prefix_host/bin/wine"
        strip --strip-debug "$prefix_host/bin/wine"
    fi
    if [ -x "$dist/bin/wineserver" ]; then
        cp "$dist/bin/wineserver" "$prefix_host/bin/wineserver"
    fi
    sh "$tools/prefix-template.sh" "$prefix_host" "$dist/share/hitode/prefix"
    python3 "$tools/win64_dist.py" create --layout "$manifest_layout" --require-prefix-template "$dist"
else
    python3 "$tools/win64_dist.py" create --layout "$manifest_layout" "$dist"
fi
