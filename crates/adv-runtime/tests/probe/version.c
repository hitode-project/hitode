/* Build: i686-w64-mingw32-gcc -O2 -Wall -o version_probe.exe version.c -lversion */
#include <windows.h>
#include <stdio.h>

typedef BOOL (WINAPI *get_by_handle_fn)(DWORD, HANDLE, LPVOID *, PDWORD);

static unsigned failures;

static void check(const char *name, int passed)
{
    printf("%s: %s\n", name, passed ? "ok" : "FAIL");
    fflush(stdout);
    failures += !passed;
}

static int verify_version_block(void *data, DWORD len)
{
    VS_FIXEDFILEINFO *info = NULL;
    UINT info_len = 0;
    return data && len > 0
        && VerQueryValueW(data, L"\\", (LPVOID *)&info, &info_len)
        && info && info_len >= sizeof(VS_FIXEDFILEINFO)
        && info->dwSignature == VS_FFI_SIGNATURE;
}

int main(void)
{
    static const char *const exports[17] = {
        "GetFileVersionInfoA",
        "GetFileVersionInfoByHandle",
        "GetFileVersionInfoExA",
        "GetFileVersionInfoExW",
        "GetFileVersionInfoSizeA",
        "GetFileVersionInfoSizeExA",
        "GetFileVersionInfoSizeExW",
        "GetFileVersionInfoSizeW",
        "GetFileVersionInfoW",
        "VerFindFileA",
        "VerFindFileW",
        "VerInstallFileA",
        "VerInstallFileW",
        "VerLanguageNameA",
        "VerLanguageNameW",
        "VerQueryValueA",
        "VerQueryValueW",
    };
    HMODULE mod = LoadLibraryW(L"C:\\windows\\system32\\version.dll");
    check("load-version-dll", mod != NULL);
    if (!mod) return 1;

    int all_exports = 1;
    for (int i = 0; i < 17; i++) {
        if (!GetProcAddress(mod, exports[i])) {
            printf("missing export: %s\n", exports[i]);
            all_exports = 0;
        }
    }
    check("all-17-exports", all_exports);

    get_by_handle_fn by_name = (get_by_handle_fn)GetProcAddress(mod, "GetFileVersionInfoByHandle");
    get_by_handle_fn by_ord = (get_by_handle_fn)GetProcAddress(mod, MAKEINTRESOURCEA(2));
    check("ordinal-2-matches", by_name != NULL && by_name == by_ord);

    WCHAR lang[64] = {0};
    check("ver-language-name", VerLanguageNameW(0x0409, lang, 64) > 0 && lang[0] != 0);

    WCHAR dll_path[MAX_PATH];
    check("module-path", GetModuleFileNameW(mod, dll_path, MAX_PATH) > 0);

    DWORD dummy = 0;
    DWORD direct_size = GetFileVersionInfoSizeW(dll_path, &dummy);
    check("retained-resource-size", direct_size > 0);
    if (direct_size > 0) {
        void *buf = LocalAlloc(LMEM_FIXED, direct_size);
        int ok = buf && GetFileVersionInfoW(dll_path, 0, direct_size, buf)
            && verify_version_block(buf, direct_size);
        check("retained-resource-query", ok);
        if (buf) LocalFree(buf);
    }

    HANDLE file = CreateFileW(
        dll_path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE,
        NULL, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    check("open-version-dll", file != INVALID_HANDLE_VALUE);
    if (file != INVALID_HANDLE_VALUE) {
        LPVOID data = NULL;
        DWORD len = 0;
        BOOL ok = by_name(0, file, &data, &len);
        check("by-handle-flags-0", ok && verify_version_block(data, len));
        check("local-free-0", data && LocalFree(data) == NULL);

        data = NULL;
        len = 0;
        ok = by_name(FILE_VER_GET_LOCALISED, file, &data, &len);
        check("by-handle-localised", ok && verify_version_block(data, len));
        check("local-free-localised", data && LocalFree(data) == NULL);

        data = NULL;
        len = 0;
        ok = by_name(FILE_VER_GET_NEUTRAL, file, &data, &len);
        check("by-handle-neutral", ok && verify_version_block(data, len));
        check("local-free-neutral", data && LocalFree(data) == NULL);

        SetLastError(0);
        check("null-data-out", !by_name(0, file, NULL, &len) && GetLastError() == ERROR_INVALID_PARAMETER);
        SetLastError(0);
        check("null-len-out", !by_name(0, file, &data, NULL) && GetLastError() == ERROR_INVALID_PARAMETER);
        CloseHandle(file);
    }

    {
        LPVOID data = NULL;
        DWORD len = 0;
        SetLastError(0);
        check("invalid-handle", !by_name(0, INVALID_HANDLE_VALUE, &data, &len) && GetLastError() != 0);
    }

    {
        WCHAR temp_dir[MAX_PATH], temp_file[MAX_PATH];
        GetTempPathW(MAX_PATH, temp_dir);
        GetTempFileNameW(temp_dir, L"ver", 0, temp_file);
        HANDLE empty = CreateFileW(
            temp_file, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ,
            NULL, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
        if (empty != INVALID_HANDLE_VALUE) {
            LPVOID data = NULL;
            DWORD len = 0;
            SetLastError(0);
            check("no-resource-file", !by_name(0, empty, &data, &len) && data == NULL);
            CloseHandle(empty);
        }
        DeleteFileW(temp_file);
    }

    FreeLibrary(mod);
    if (!failures) printf("version probe ok\n");
    return failures ? 1 : 0;
}
