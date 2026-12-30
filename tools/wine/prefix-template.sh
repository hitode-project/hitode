#!/bin/sh
# Build the prefix template that Wine sessions start from: what Wine's own
# `wineboot --init` makes of an empty prefix, run with the Wine installation
# that sessions use.
#
#   tools/wine/prefix-template.sh <install> <output>
#
# <install> is the Wine installation (`bin/wine`, `lib/wine`, `share/wine`);
# the template goes in <output>, normally <install>/share/hitode/prefix. Run it
# where that Wine runs (Linux), headless.
#
# The template holds the registry files and the files wine.inf installs in
# drive_c. A file that is a copy of one of the installation's modules is not
# kept: `links.tsv` names the module, and a session links it, as it links
# system32 (and syswow64 in unified Win64+WoW64 installs). Values naming this
# machine or the installation's location are dropped; Wine writes them again
# when a session starts.
#
# Producer/consumer contract with `crates/adv-runtime/src/wine/session.rs`:
# - Legacy i386-only (`lib/wine/i386-windows` only):
#   * Sessions link top-level `lib/wine/i386-windows/*` into `drive_c/windows/system32`.
#   * `prefix-template.sh` prunes `drive_c/windows/syswow64`, skips exact-name
#     top-level `drive_c/windows/system32/*` modules/NLS files, emits renamed
#     aliases (such as `comctl32.dll` -> `comctl32_v6.dll`) and subdirectory
#     module copies as `<drive_c-relpath>\t<module>` (bare `<module>` name) in
#     `links.tsv`, which sessions resolve under `lib/wine/i386-windows/<module>`.
# - Unified Win64+WoW64 (`lib/wine/x86_64-windows` and `lib/wine/i386-windows`):
#   * Sessions link top-level `lib/wine/x86_64-windows/*` into `drive_c/windows/system32`
#     and `lib/wine/i386-windows/*` into `drive_c/windows/syswow64`.
#   * `prefix-template.sh` initializes a `#arch=win64` prefix, preserves `syswow64`
#     subdirectories and non-module files in both trees, skips only exact-name
#     top-level modules/NLS files already provisioned by sessions, emits renamed
#     top-level aliases (such as `comctl32.dll` -> `comctl32_v6.dll`) and
#     subdirectory module copies matching `system32` against `x86_64-windows`
#     and `syswow64` against `i386-windows` as `<drive_c-relpath>\t<arch-dir>/<module>`
#     (for example `x86_64-windows/wbemprox.dll` or `i386-windows/wbemprox.dll`)
#     in `links.tsv`, which sessions resolve under `lib/wine/<arch-dir>/<module>`.
# - Every path and module name written to the template or `links.tsv` must be
#   free of tab (`\t`) and newline (`\n`) bytes; offending paths fail the build.
set -eu
unset CDPATH

install=$(cd -- "$1" >/dev/null && pwd)
output=$2
modules32=$install/lib/wine/i386-windows
modules64=$install/lib/wine/x86_64-windows
nls=$install/share/wine/nls
if [ -d "$modules64" ] && [ -d "$modules32" ]; then
    mode=unified
elif [ -d "$modules64" ]; then
    mode=win64
else
    mode=legacy
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/home"

wine() {
    if [ "$mode" != legacy ]; then
        env -i PATH=/usr/bin:/bin LC_CTYPE=C.UTF-8 USER=Player HOME="$work/home" WINEPREFIX="$work/prefix" \
            WINEARCH=win64 WINEDEBUG=-all WINEDLLOVERRIDES=mscoree,mshtml= "$install/bin/wine" "$@"
    else
        env -i PATH=/usr/bin:/bin LC_CTYPE=C.UTF-8 USER=Player HOME="$work/home" WINEPREFIX="$work/prefix" \
            WINEDEBUG=-all WINEDLLOVERRIDES=mscoree,mshtml= "$install/bin/wine" "$@"
    fi
}
wine wineboot --init
# Register the media filters and transforms, including Wine's filter mapper entries.
wine regsvr32 /s winegstreamer.dll
if [ "$mode" = unified ] && [ -f "$work/prefix/drive_c/windows/syswow64/regsvr32.exe" ]; then
    wine 'C:\windows\syswow64\regsvr32.exe' /s winegstreamer.dll
fi
wine reg add 'HKCU\Software\Wine\Drivers' /v Audio /d advaudio /f >/dev/null
# Sessions derive missing-family replacements from the host's installed fonts.
env -i PATH=/usr/bin:/bin WINEPREFIX="$work/prefix" "$install/bin/wineserver" --wait

rm -rf -- "$output"
mkdir -p -- "$output"
output=$(cd -- "$output" >/dev/null && pwd)
# Wine's drive for the host's root, which only font paths use.
host_root='="Z:\\' # privacy: allow the values naming it are dropped
for file in system.reg user.reg userdef.reg; do
    # Strip build-machine host font paths, hostnames, persistent ComputerName
    # entries, and TCP/IP Domain values from their machine-identity sections.
    HOST_ROOT="$host_root" awk '
        BEGIN { host_root = ENVIRON["HOST_ROOT"] }
        index($0, host_root) > 0 { next }
        /^\[/ {
            sec = tolower($0)
            in_computername = (sec ~ /^\[[^]]*\\+control\\+computername\\+(active)?computername\]/)
            in_tcpip = (sec ~ /^\[[^]]*\\+services\\+tcpip\\+parameters\]/)
            print
            next
        }
        /^"Hostname"=/ || /^"NV Hostname"=/ { next }
        in_computername && /^"ComputerName"=/ { next }
        in_tcpip && (/^"Domain"=/ || /^"DhcpDomain"=/) { next }
        { print }
    ' "$work/prefix/$file" >"$output/$file"
done

cd "$work/prefix"
links_tmp=$work/links.tsv.unsorted
: >"$links_tmp"

dir_worker='
set -eu
output=$1
shift
tab=$(printf "\t")
nl=$(printf "\nX")
nl=${nl%X}
for directory do
    case "$directory" in
        *"$tab"*|*"$nl"*)
            printf "prefix-template.sh: directory path contains tab or newline\n" >&2
            exit 1
            ;;
    esac
    mkdir -p -- "$output/$directory"
done
'

file_worker='
set -eu
mode=$1
output=$2
links_tmp=$3
modules32=$4
modules64=$5
nls=$6
shift 6

tab=$(printf "\t")
nl=$(printf "\nX")
nl=${nl%X}

reject_unsafe() {
    case "$1" in
        *"$tab"*|*"$nl"*)
            printf "prefix-template.sh: %s contains tab or newline\n" "$2" >&2
            exit 1
            ;;
    esac
}

match_module() {
    _file=$1
    _dir=$2
    _arch=$3
    _name=$4
    if [ -f "$_dir/$_name" ] && cmp -s -- "$_file" "$_dir/$_name"; then
        if [ -n "$_arch" ]; then
            printf "%s/%s\n" "$_arch" "$_name"
        else
            printf "%s\n" "$_name"
        fi
        return 0
    fi
    case "$_name" in
        *.dll)
            _v6="${_name%.dll}_v6.dll"
            if [ -f "$_dir/$_v6" ] && cmp -s -- "$_file" "$_dir/$_v6"; then
                if [ -n "$_arch" ]; then
                    printf "%s/%s\n" "$_arch" "$_v6"
                else
                    printf "%s\n" "$_v6"
                fi
                return 0
            fi
            ;;
    esac
    return 1
}

is_exact_top_level_module() {
    _dir=$1
    _name=$2
    [ -f "$_dir/$_name" ] || [ -f "$nls/$_name" ]
}

record_link() {
    reject_unsafe "$1" "manifest path"
    reject_unsafe "$2" "manifest module"
    printf "%s\t%s\n" "$1" "$2" >>"$links_tmp"
}

for file do
    reject_unsafe "$file" "file path"
    name=$(basename -- "$file" | tr "[:upper:]" "[:lower:]")
    if [ "$mode" = legacy ]; then
        case "$file" in
            drive_c/windows/system32/*/*)
                if module=$(match_module "$file" "$modules32" "" "$name"); then
                    record_link "$file" "$module"
                else
                    cp -- "$file" "$output/$file"
                fi
                ;;
            drive_c/windows/system32/*)
                if is_exact_top_level_module "$modules32" "$name"; then
                    :
                elif module=$(match_module "$file" "$modules32" "" "$name"); then
                    record_link "$file" "$module"
                else
                    cp -- "$file" "$output/$file"
                fi
                ;;
            *)
                if module=$(match_module "$file" "$modules32" "" "$name"); then
                    record_link "$file" "$module"
                else
                    cp -- "$file" "$output/$file"
                fi
                ;;
        esac
    elif [ "$mode" = win64 ]; then
        case "$file" in
            drive_c/windows/system32/*/*)
                if module=$(match_module "$file" "$modules64" "x86_64-windows" "$name"); then
                    record_link "$file" "$module"
                else
                    cp -- "$file" "$output/$file"
                fi
                ;;
            drive_c/windows/system32/*)
                if is_exact_top_level_module "$modules64" "$name"; then
                    :
                elif module=$(match_module "$file" "$modules64" "x86_64-windows" "$name"); then
                    record_link "$file" "$module"
                else
                    cp -- "$file" "$output/$file"
                fi
                ;;
            *)
                if module=$(match_module "$file" "$modules64" "x86_64-windows" "$name"); then
                    record_link "$file" "$module"
                else
                    cp -- "$file" "$output/$file"
                fi
                ;;
        esac
    else
        case "$file" in
            drive_c/windows/system32/*/*)
                if module=$(match_module "$file" "$modules64" "x86_64-windows" "$name"); then
                    record_link "$file" "$module"
                else
                    cp -- "$file" "$output/$file"
                fi
                ;;
            drive_c/windows/system32/*)
                if is_exact_top_level_module "$modules64" "$name"; then
                    :
                elif module=$(match_module "$file" "$modules64" "x86_64-windows" "$name"); then
                    record_link "$file" "$module"
                else
                    cp -- "$file" "$output/$file"
                fi
                ;;
            drive_c/windows/syswow64/*/*)
                if module=$(match_module "$file" "$modules32" "i386-windows" "$name"); then
                    record_link "$file" "$module"
                else
                    cp -- "$file" "$output/$file"
                fi
                ;;
            drive_c/windows/syswow64/*)
                if is_exact_top_level_module "$modules32" "$name"; then
                    :
                elif module=$(match_module "$file" "$modules32" "i386-windows" "$name"); then
                    record_link "$file" "$module"
                else
                    cp -- "$file" "$output/$file"
                fi
                ;;
            *"Program Files (x86)"*|*"/x86_"*)
                if module=$(match_module "$file" "$modules32" "i386-windows" "$name") ||
                   module=$(match_module "$file" "$modules64" "x86_64-windows" "$name"); then
                    record_link "$file" "$module"
                else
                    cp -- "$file" "$output/$file"
                fi
                ;;
            *)
                if module=$(match_module "$file" "$modules64" "x86_64-windows" "$name") ||
                   module=$(match_module "$file" "$modules32" "i386-windows" "$name"); then
                    record_link "$file" "$module"
                else
                    cp -- "$file" "$output/$file"
                fi
                ;;
        esac
    fi
done
'

if [ "$mode" != unified ]; then
    # Sessions link exact-name top-level system32 modules; keep subdirectories,
    # renamed aliases (such as comctl32.dll -> comctl32_v6.dll), and data files.
    find drive_c -path drive_c/windows/syswow64 -prune \
        -o -path drive_c/windows/globalization -prune \
        -o -type d -exec sh -c "$dir_worker" _ "$output" {} +
    find drive_c -path drive_c/windows/syswow64 -prune \
        -o -path drive_c/windows/globalization -prune \
        -o -type f -exec sh -c "$file_worker" _ "$mode" "$output" "$links_tmp" "$modules32" "$modules64" "$nls" {} +
else
    # Unified Win64+WoW64: sessions link top-level modules in both system32
    # (x86_64-windows) and syswow64 (i386-windows); keep subdirectories and
    # non-module files in both trees.
    find drive_c -path drive_c/windows/globalization -prune \
        -o -type d -exec sh -c "$dir_worker" _ "$output" {} +
    find drive_c -path drive_c/windows/globalization -prune \
        -o -type f -exec sh -c "$file_worker" _ "$mode" "$output" "$links_tmp" "$modules32" "$modules64" "$nls" {} +
fi
LC_ALL=C sort "$links_tmp" >"$output/links.tsv"
