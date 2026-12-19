#pragma once

#include "pchhook.h"

// The guest only supplies observations to the emulator. Engine paths that
// require changing page protections cannot run here.
inline BOOL WINAPI ReadOnlyPages(LPVOID, SIZE_T, DWORD, PDWORD) { return FALSE; }
#define VirtualProtect ReadOnlyPages

namespace Msg {
template <typename T> void Log(const T *, ...) {}
template <typename T> void Warning(const T *, ...) {}
template <typename T> void EmuConnected(const T *, ...) {}
template <typename T> void EngineType(const T *, ...) {}
}
