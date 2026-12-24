/* Synthetic DLLs and callers for WINE-SYS-18 and NAT-BODY-22.
 * The test replaces version.dll in the probe's import table.
 * Build: i686-w64-mingw32-gcc -O2 -shared -Wl,--kill-at -DEXPORT_VALUE=11 -o static_import_decoded.dll static_import.c
 * Build: i686-w64-mingw32-gcc -O2 -shared -Wl,--kill-at -DEXPORT_VALUE=22 -o static_import_widened.dll static_import.c
 * Build: i686-w64-mingw32-gcc -O2 -shared -Wl,--kill-at -DBROKEN -o static_import_broken.dll static_import.c -lversion
 * Build: i686-w64-mingw32-gcc -O2 -shared -DPARENT -o static_import_parent.dll static_import.c -lversion
 * Build: i686-w64-mingw32-gcc -O2 -o static_import.exe static_import.c -lversion
 * Build: i686-w64-mingw32-gcc -O2 -DDYNAMIC -o static_import_dynamic.exe static_import.c
 * Build: i686-w64-mingw32-gcc -O2 -DSEARCH -o static_import_search.exe static_import.c
 */
#include <stddef.h>

#if defined(DYNAMIC) || defined(SEARCH)
#include <windows.h>
#endif

#ifdef EXPORT_VALUE
__declspec(dllexport) unsigned long __stdcall GetFileVersionInfoSizeA(const char *name,
                                                                     unsigned long *handle)
{
    return EXPORT_VALUE;
}
#elif defined(BROKEN)
__declspec(dllimport) unsigned long __stdcall GetFileVersionInfoSizeW(const unsigned short *, unsigned long *);
__declspec(dllexport) unsigned long __stdcall GetFileVersionInfoSizeA(const char *name,
                                                                     unsigned long *handle)
{
    return GetFileVersionInfoSizeW(0, 0);
}
#elif defined(DYNAMIC)
int main(void) { return LoadLibraryW(L"ab.dll") ? 1 : 0; }
#elif defined(SEARCH)
int main(void)
{
    WCHAR path[MAX_PATH];
    if (!GetFullPathNameW(L"later", MAX_PATH, path, NULL) || !SetDllDirectoryW(path)) return 1;
    HMODULE parent = LoadLibraryW(L"static_import_parent.dll");
    if (!parent) return 2;
    int (*imported)(void) = (void *)GetProcAddress(parent, "imported");
    return imported ? imported() : 3;
}
#else
__declspec(dllimport) unsigned long __stdcall GetFileVersionInfoSizeA(const char *, unsigned long *);
#ifdef PARENT
__declspec(dllexport) int imported(void) { return GetFileVersionInfoSizeA(0, 0); }
#else
int main(void) { return GetFileVersionInfoSizeA(0, 0); }
#endif
#endif
