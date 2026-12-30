#!/bin/sh
# Wine 11.0, i386 with scalar SSE: PE media side plus a decode-free Unix build.
# Usage: build-media.sh SOURCE BUILD DIST STRIPPED_DIST [d3d10]
# SOURCE gets tools/wine/patches applied once. Existing builds retain every
# installed binary except the modules listed in $modules.
set -eu
tools=$(cd "$(dirname "$0")" && pwd)
source=$(cd "$1" && pwd)
mkdir -p "$2" "$3" "$4"
build=$(cd "$2" && pwd)
dist=$(cd "$3" && pwd)
stripped=$(cd "$4" && pwd)
# The d3d10-only build updates just those two PE modules in an existing pair.
modules="winegstreamer.dll mfreadwrite.dll kernel32.dll kernelbase.dll dwrite.dll ntdll.dll dinput.dll dinput8.dll d3d10.dll d3d10_1.dll wined3d.dll msadp32.acm mciwave.dll dmime.dll amstream.dll dbghelp.dll mf.dll qasf.dll sechost.dll wmp.dll"
# Each XAudio2 version links its own copy of FAudio.
for version in 0 1 2 3 4 5 6 7 8 9; do
    modules="$modules xaudio2_$version.dll"
done
if [ "${5-}" = d3d10 ]; then
    modules="d3d10.dll d3d10_1.dll"
fi
for patch in "$tools"/patches/*.patch; do
    case "${patch##*/}: $modules " in
        d3d10-create-device.patch:*" d3d10.dll "*) ;;
        *:" d3d10.dll d3d10_1.dll ") continue ;;
    esac
    patch -d "$source" -p1 -R -s -f --dry-run < "$patch" >/dev/null 2>&1 ||
        patch -d "$source" -p1 -s < "$patch"
done
cd "$build"
if [ ! -f Makefile ]; then
    # A relative source path keeps the builder's directories out of __FILE__.
    relative=$(python3 -c 'import os, sys; print(os.path.relpath(*sys.argv[1:]))' "$source" "$build")
    PKG_CONFIG_LIBDIR=/usr/lib/i386-linux-gnu/pkgconfig:/usr/share/pkgconfig \
    "$relative/configure" --host=i686-linux-gnu CC='gcc -m32' \
        CFLAGS='-g -O2 -msse2 -mfpmath=sse -fno-tree-vectorize' \
        CROSSCFLAGS='-g -O2 -msse2 -mfpmath=sse -fno-tree-vectorize' \
        --enable-archs=i386 --with-freetype --with-mingw \
        --without-x --without-wayland --without-pulse --without-alsa --without-oss \
        --without-gstreamer --without-ffmpeg --without-cups --without-dbus \
        --without-sane --without-gphoto --without-v4l2 --without-pcap --without-usb \
        --without-udev --without-unwind --without-krb5 --without-gssapi \
        --without-netapi --without-opencl --without-osmesa --without-vulkan \
        --without-sdl --without-capi --without-xinerama --without-fontconfig \
        --without-gnutls --without-inotify --without-pcsclite --without-smbios
    make -j"$(nproc)"
    make -j"$(nproc)" install-lib DESTDIR="$dist"
fi
case " $modules " in
    *" winegstreamer.dll "*)
        PKG_CONFIG_LIBDIR=/usr/lib/i386-linux-gnu/pkgconfig:/usr/share/pkgconfig \
            enable_winegstreamer=yes ./config.status --recheck
        ./config.status
        ;;
esac
# Do not build winegstreamer.so; its interface is supplied by the host.
for module in $modules; do
    target="dlls/${module%.dll}/i386-windows/$module"
    make -j"$(nproc)" "$target"
    installed="usr/local/lib/wine/i386-windows/$module"
    mkdir -p "$dist/$(dirname "$installed")"
    cp "$target" "$dist/$installed"
done
if [ ! -d "$stripped/lib/wine" ]; then
    cp -a "$dist/usr/local/lib" "$dist/usr/local/share" "$stripped/"
    # Every file is a PE module (.sys, .cpl, .dll16 and the rest) or an ELF
    # file; their debug information names the build directory.
    find "$stripped/lib/wine/i386-windows" -type f \
        -exec i686-w64-mingw32-objcopy --strip-debug --file-alignment=512 {} \;
    find "$stripped/lib/wine/i386-unix" -type f -exec strip --strip-debug {} +
else
    for module in $modules; do
        installed="lib/wine/i386-windows/$module"
        cp "$dist/usr/local/$installed" "$stripped/$installed"
        i686-w64-mingw32-objcopy --strip-debug --file-alignment=512 "$stripped/$installed"
    done
fi
if [ "${5-}" = d3d10 ]; then
    python3 "$tools/identity.py" "$dist" "$stripped" d3d10.dll d3d10_1.dll
else
    python3 "$tools/identity.py" "$dist" "$stripped"
fi
