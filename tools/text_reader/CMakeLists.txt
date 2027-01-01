cmake_minimum_required(VERSION 3.20)
project(LunaHook LANGUAGES CXX RC)

# LunaHook from HIllya51/LunaTranslator, GPLv3. Keep the upstream license
# and the dated adaptation notice with the reader in every distribution.
set(upstream_revision "1cafa7beee2548a8ad82ff26151bab092378fc88")

if(NOT MSVC OR NOT CMAKE_CXX_COMPILER_ARCHITECTURE_ID MATCHES "^(X86|x64)$")
    message(FATAL_ERROR "Use the MSVC x86 or x64 developer shell.")
endif()
if(CMAKE_SIZEOF_VOID_P EQUAL 8)
    set(bits 64)
    set(arch x86_64)
    set(license_dir share/hitode/licenses/LunaHook64)
    # Build directly from the source archive that accompanies the Win64 layer.
    set(LUNATRANSLATOR_ARCHIVE "" CACHE FILEPATH "Pinned LunaTranslator tar.gz")
    file(SHA256 "${LUNATRANSLATOR_ARCHIVE}" digest)
    if(NOT digest STREQUAL "668a1b169e7bd5c00a6fd62ca1bea0381fad534d8937c0985a4d2986ecbe38d1")
        message(FATAL_ERROR "Expected the LunaTranslator archive for ${upstream_revision}.")
    endif()
    file(ARCHIVE_EXTRACT INPUT "${LUNATRANSLATOR_ARCHIVE}" DESTINATION "${CMAKE_CURRENT_BINARY_DIR}")
    set(LUNAHOOK_ROOT "${CMAKE_CURRENT_BINARY_DIR}/LunaTranslator-${upstream_revision}/src/NativeImpl/LunaHook")
    install(FILES "${LUNATRANSLATOR_ARCHIVE}" DESTINATION ${license_dir} RENAME LunaTranslator.tar.gz)
    set(tables_pattern "^(charset_default |compound_chars_default |charset_IwakuraAria |charset_9 )")
else()
    set(bits 32)
    set(arch i386)
    set(license_dir share/hitode/licenses/LunaHook)
    set(LUNAHOOK_ROOT "" CACHE PATH "Upstream NativeImpl/LunaHook directory")
    set(tables_pattern "^(PiAS |thfont |kizfont |sizfont |charset_default |charset_Robotics_Notes_|charset_SG|compound_chars_)")
endif()
set(hook "${LUNAHOOK_ROOT}/LunaHook")
file(GLOB engines CONFIGURE_DEPENDS "${hook}/engine${bits}/*.cpp")

# Keep the upstream resource IDs for the selected PC decoders.
set(resources "${hook}/resource/resource.rc")
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS "${resources}")
file(STRINGS "${resources}" tables REGEX "${tables_pattern}")
string(JOIN "\n" tables ${tables})
file(CONFIGURE OUTPUT "${CMAKE_CURRENT_BINARY_DIR}/tables.rc" CONTENT "@tables@\n" @ONLY)

# Some translation units also implement script injection, font replacement or
# JIT-specific hooks. Compile only their read-only portions from the pinned tree.
function(section output input begin end)
    set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS "${hook}/${input}")
    file(READ "${hook}/${input}" source)
    string(FIND "${source}" "${begin}" first)
    if(first LESS 0)
        message(FATAL_ERROR "Missing start of ${output} in ${input}. Check the LunaTranslator revision.")
    endif()
    string(SUBSTRING "${source}" ${first} -1 tail)
    string(FIND "${tail}" "${end}" last)
    if(last LESS 0)
        message(FATAL_ERROR "Missing section boundary in ${input}. Check the LunaTranslator revision.")
    endif()
    string(SUBSTRING "${tail}" 0 ${last} selected)
    file(CONFIGURE OUTPUT "${CMAKE_CURRENT_BINARY_DIR}/${output}" CONTENT "@selected@" @ONLY)
endfunction()

if(bits EQUAL 64)
    list(APPEND engines "${hook}/engines/python/python3.cpp")
else()
    # Light.vn has read-only functions selected below. Bakin requires a CLR helper.
    list(REMOVE_ITEM engines "${hook}/engine32/Lightvn.cpp" "${hook}/engine32/Bakin.cpp")
    list(APPEND engines "${hook}/util/disasm/disasm.cc")
    section(lightvn.inc engine32/Lightvn.cpp "namespace\n{\n\tbool _1()" "bool Lightvn::attach_function()")
endif()
section(renpy.inc engines/python/python.cpp "void RenpyCommonFilter(" "\nnamespace")
section(ppsspp.inc emulators/ppsspp.cpp "struct PPSSPPFunction" "#if 0")
section(v8_filter.inc engines/v8/v8.cpp "#define MAGIC_SEND" "namespace\n{\n\tbool useclipboard")
section(v8.inc engines/v8/v8.cpp "namespace\n{\n#ifndef _WIN64\n#define v8StringLength" "bool tryhookv8()")
foreach(runtime mono il2cpp)
    section(${runtime}.inc engines/unity/${runtime}.impl.cpp "#include" "void *create_string(")
    file(CONFIGURE OUTPUT "${CMAKE_CURRENT_BINARY_DIR}/${runtime}.cpp" CONTENT [=[
#include "@runtime@.inc"
#include "runtime.h"
monoil2cpp *create_@runtime@_runtime(HMODULE m) { return new @runtime@_impl(m); }
]=] @ONLY)
endforeach()

add_library(LunaHook MODULE
    engines.cpp
    ${CMAKE_CURRENT_BINARY_DIR}/tables.rc
    ${CMAKE_CURRENT_BINARY_DIR}/mono.cpp
    ${CMAKE_CURRENT_BINARY_DIR}/il2cpp.cpp
    ${hook}/engines/python/python2.cpp
    guest.cpp
    ${engines}
    ${hook}/enginecollection${bits}.cpp
    ${hook}/enginecontrol.cpp
    ${hook}/engines/lua/lua51.cpp
    ${hook}/engines/mages/mages.cpp
    ${hook}/engines/mages/readString.cpp
    ${hook}/engines/pchooks/pchooks.cpp
    ${hook}/util/dyncodec/dynsjis.cc
    ${hook}/util/dyncodec/dynsjiscodec.cc
    ${hook}/util/ithsys/ithsys.cc
    ${hook}/util/memdbg/memsearch.cc
    ${hook}/util/stringfilters.cpp
    ${hook}/util/util.cc
    ${LUNAHOOK_ROOT}/include/types.cpp
    ${LUNAHOOK_ROOT}/include/stringutils.cpp
    ${LUNAHOOK_ROOT}/include/InfoStrings.cpp
)
target_include_directories(LunaHook PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR} ${CMAKE_CURRENT_BINARY_DIR} ${hook}/engines/unity
    ${LUNAHOOK_ROOT} ${LUNAHOOK_ROOT}/include ${hook} ${hook}/util ${hook}/engines)
target_compile_features(LunaHook PRIVATE cxx_std_17)
target_compile_definitions(LunaHook PRIVATE BUILD_HOOK=1 UNICODE _UNICODE)
set_target_properties(LunaHook PROPERTIES OUTPUT_NAME "LunaHook${bits}" MSVC_RUNTIME_LIBRARY MultiThreaded)
string(REPLACE "/O2" "/O1" CMAKE_CXX_FLAGS_RELEASE "${CMAKE_CXX_FLAGS_RELEASE}")
# MSVC uses source paths when naming anonymous namespaces, which can
# otherwise change the link order across build directories.
target_compile_options(LunaHook PRIVATE
    "$<$<COMPILE_LANGUAGE:CXX>:/utf-8;/bigobj;/Gy;/experimental:deterministic>"
    "$<$<COMPILE_LANGUAGE:CXX>:/pathmap:${CMAKE_CURRENT_BINARY_DIR}=build>"
    "$<$<COMPILE_LANGUAGE:CXX>:/pathmap:${CMAKE_CURRENT_SOURCE_DIR}=adapter>"
    "$<$<COMPILE_LANGUAGE:CXX>:/pathmap:${LUNAHOOK_ROOT}=upstream>")
target_precompile_headers(LunaHook PRIVATE guest.h)
target_link_libraries(LunaHook PRIVATE Version Shlwapi Psapi)
target_link_options(LunaHook PRIVATE /OPT:REF /Brepro)
install(TARGETS LunaHook
    RUNTIME DESTINATION lib/wine/${arch}-windows
    LIBRARY DESTINATION lib/wine/${arch}-windows)

file(CONFIGURE OUTPUT "${CMAKE_CURRENT_BINARY_DIR}/NOTICE.json" CONTENT [=[
{
  "name": "LunaHook (LunaTranslator)",
  "versionInfo": "@upstream_revision@",
  "license": "GPL-3.0-only",
  "attribution": "HIllya51 and the LunaTranslator contributors. Upstream credits include Artikash/Textractor.",
  "downloadLocation": "https://github.com/HIllya51/LunaTranslator/archive/@upstream_revision@.tar.gz",
  "configuration": "tools/text_reader/CMakeLists.txt",
  "note": "Hitode contributors modified LunaHook@bits@.dll on 2027-01-01 to use a read-only guest registry, callbacks and upstream character tables. Distributed under GPLv3 without warranty. See LICENSE."
}
]=] @ONLY)
# The adapter sources go with the DLL they built.
install(FILES "${LUNAHOOK_ROOT}/../../../LICENSE" "${CMAKE_CURRENT_BINARY_DIR}/NOTICE.json"
    CMakeLists.txt engines.cpp guest.cpp guest.h runtime.h
    DESTINATION ${license_dir})
