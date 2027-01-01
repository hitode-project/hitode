#include "guest.h"
#include "../fileversion.hpp"
#ifdef _WIN64
#include "emulators/yuzu.h"
#include "emulators/Ryujinx.h"
#include "emulators/vita3k.h"
#include "emulators/rpcs3.h"
#include "emulators/PCSX2.h"

// These engines require JIT hooks outside the guest reader contract.
bool yuzu::attach_function() { return false; }
bool Ryujinx::attach_function() { return false; }
bool vita3k::attach_function() { return false; }
bool rpcs3::attach_function() { return false; }
bool PCSX2::attach_function() { return false; }
#else
#include "engine32/Lightvn.h"
#include "engine32/Bakin.h"
#include "lightvn.inc"
bool Bakin::attach_function() { return false; }
bool Lightvn::attach_function() { return _1() || veryold(); }
#endif
#include "emulators/ppsspp.h"
#include "engines/python/python.h"
#include "engines/v8/v8.h"

#include "renpy.inc"
#include "ppsspp.inc"
#include "v8_filter.inc"
#define THISCALL __thiscall
#include "v8.inc"
#undef THISCALL

bool PPSSPPWindows::attach_function() { return InsertPPSSPPHLEHooks(); }
std::optional<version_t> queryversion() { return QueryVersion(processPath); }
bool hookrenpy(HMODULE) { return false; }

bool tryhookv8() {
    for (auto name : {LPCWSTR(nullptr), L"node.dll", L"nw.dll"}) {
        auto module = GetModuleHandleW(name);
        if (module && hookstring(module)) return true;
    }
    return false;
}

monoil2cpp *g_monoil2cpp = nullptr;
void monoil2cpp::ensure_tmp_font_loaded() {}
void unity_ui_string_embed_fun(uintptr_t &, TextBuffer) {}

// The upstream display-name buffer shadows the method name in createhook.
// Use the method member for both labels and avoid overlapping sprintf arguments.
#define sprintf(buffer, ...) sprintf_s(buffer, "%s:%s", klassName, this->name)
#include "unity/unity.cpp"
#undef sprintf
