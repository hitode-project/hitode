#!/bin/sh
# OpenAL Soft 1.19.1, i386 scalar SSE2 PE build for Wine userland.
# Usage: build-openal.sh SOURCE BUILD DIST STRIPPED_DIST
# Installs both soft_oal.dll and openal32.dll (identical PE image) and updates
# their identity tables in STRIPPED_DIST.
set -eu
tools=$(cd "$(dirname "$0")" && pwd)
source=$(cd "$1" && pwd)
mkdir -p "$2" "$3" "$4"
build=$(cd "$2" && pwd)
dist=$(cd "$3" && pwd)
stripped=$(cd "$4" && pwd)

flags="-g -O2 -fcommon -msse2 -mfpmath=sse -fno-tree-vectorize -ffile-prefix-map=$source=openal-soft -fdebug-prefix-map=$source=openal-soft -ffile-prefix-map=$build=openal-soft-build -fdebug-prefix-map=$build=openal-soft-build"

# Inherited by the native-tools sub-build on CMake 4+.
export CMAKE_POLICY_VERSION_MINIMUM=3.5

cmake -S "$source" -B "$build" \
    -DCMAKE_SYSTEM_NAME=Windows \
    -DCMAKE_SYSTEM_PROCESSOR=i686 \
    -DCMAKE_C_COMPILER=i686-w64-mingw32-gcc \
    -DCMAKE_RC_COMPILER=i686-w64-mingw32-windres \
    -DCMAKE_FIND_ROOT_PATH_MODE_PROGRAM=NEVER \
    -DCMAKE_FIND_ROOT_PATH_MODE_LIBRARY=ONLY \
    -DCMAKE_FIND_ROOT_PATH_MODE_INCLUDE=ONLY \
    -DCMAKE_C_FLAGS="$flags" \
    -DCMAKE_SHARED_LINKER_FLAGS="-static-libgcc -Wl,-Bstatic -latomic -Wl,-Bdynamic" \
    -DLIBTYPE=SHARED \
    -DALSOFT_UTILS=OFF \
    -DALSOFT_EXAMPLES=OFF \
    -DALSOFT_TESTS=OFF \
    -DALSOFT_INSTALL=OFF \
    -DALSOFT_BUILD_IMPORT_LIB=OFF \
    -DALSOFT_ENABLE_SSE_CODEGEN=ON \
    -DALSOFT_ENABLE_SSE2_CODEGEN=ON \
    -DALSOFT_CPUEXT_SSE=ON \
    -DALSOFT_CPUEXT_SSE2=ON \
    -DALSOFT_CPUEXT_SSE3=OFF \
    -DALSOFT_CPUEXT_SSE4_1=OFF \
    -DALSOFT_BACKEND_WASAPI=ON \
    -DALSOFT_REQUIRE_WASAPI=ON \
    -DALSOFT_BACKEND_WINMM=ON \
    -DALSOFT_BACKEND_COREAUDIO=OFF \
    -DALSOFT_BACKEND_DSOUND=OFF

jobs=$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)
cmake --build "$build" --target OpenAL -j"$jobs"

built="$build/soft_oal.dll"
if [ ! -f "$built" ]; then
    built="$build/OpenAL32.dll"
fi
test -f "$built"

debug_dir="$dist/usr/local/lib/wine/i386-windows"
strip_dir="$stripped/lib/wine/i386-windows"
mkdir -p "$debug_dir" "$strip_dir"
for name in soft_oal.dll openal32.dll; do
    cp "$built" "$debug_dir/$name"
    cp "$built" "$strip_dir/$name"
    i686-w64-mingw32-objcopy --strip-debug --file-alignment=512 "$strip_dir/$name"
done
python3 "$tools/identity.py" "$dist" "$stripped" soft_oal.dll openal32.dll
