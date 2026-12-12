/* The loader reads module, procedure and directory names as counted strings,
 * as Windows 11 does: Length bounds the name and no terminator is needed.
 * Build: i686-w64-mingw32-gcc -O2 -Wall -o ldr_counted_names.exe ldr_counted_names.c */
#include <windows.h>
#include <stdio.h>
#include <string.h>

typedef LONG NTSTATUS;
typedef struct { USHORT Length, MaximumLength; WCHAR *Buffer; } USTR;
typedef struct { USHORT Length, MaximumLength; char *Buffer; } ASTR;

#define INVALID_PARAMETER     ((NTSTATUS)0xc000000d)
#define OBJECT_NAME_INVALID   ((NTSTATUS)0xc0000033)
#define DLL_NOT_FOUND         ((NTSTATUS)0xc0000135)
#define ORDINAL_NOT_FOUND     ((NTSTATUS)0xc0000138)
#define ENTRYPOINT_NOT_FOUND  ((NTSTATUS)0xc0000139)
#define UNTRUSTED_MOUNT_POINT ((NTSTATUS)0xc00004bc)

static NTSTATUS (WINAPI *pLdrLoadDll)(const WCHAR *, ULONG, const USTR *, HMODULE *);
static NTSTATUS (WINAPI *pLdrGetDllHandle)(const WCHAR *, ULONG, const USTR *, HMODULE *);
static NTSTATUS (WINAPI *pLdrGetDllHandleEx)(ULONG, const WCHAR *, ULONG *, const USTR *, HMODULE *);
static NTSTATUS (WINAPI *pLdrGetProcedureAddress)(HMODULE, const ASTR *, ULONG, void **);
static NTSTATUS (WINAPI *pLdrAddDllDirectory)(const USTR *, void **);
static NTSTATUS (WINAPI *pLdrRemoveDllDirectory)(void *);

static unsigned failures;
static void check(const char *name, NTSTATUS status, int passed)
{
    if (passed) printf("%s=ok\n", name);
    else printf("%s=FAIL status=0x%08lx\n", name, (unsigned long)status);
    fflush(stdout);
    if (!passed) failures++;
}

static USTR counted(const WCHAR *text, USHORT length)
{
    USTR s = { length, length, (WCHAR *)text };
    return s;
}

/* Copies `bytes` of `text` to the end of a page whose successor is
 * inaccessible, so reading past them faults. */
static void *guarded(const void *text, size_t bytes)
{
    char *base = VirtualAlloc(NULL, 0x2000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    DWORD old;
    VirtualProtect(base + 0x1000, 0x1000, PAGE_NOACCESS, &old);
    memcpy(base + 0x1000 - bytes, text, bytes);
    return base + 0x1000 - bytes;
}

static void load_cases(void)
{
    HMODULE module = NULL, version;
    NTSTATUS s;
    USTR name;

    name = counted(L"version.dllXY", 11 * sizeof(WCHAR));
    s = pLdrLoadDll(NULL, 0, &name, &module);
    version = GetModuleHandleA("version.dll");
    check("load_trailing", s, s == 0 && module && module == version);

    name = counted(L"versionXX.dll", 7 * sizeof(WCHAR));
    module = NULL;
    s = pLdrLoadDll(NULL, 0, &name, &module);
    check("load_short_ext", s, s == 0 && module == version);

    name = counted(L"version.dll\0zz", 14 * sizeof(WCHAR));
    s = pLdrLoadDll(NULL, 0, &name, &module);
    check("load_embedded_nul", s, s == UNTRUSTED_MOUNT_POINT);

    name = counted(L"version.dllX", 11 * sizeof(WCHAR) + 1);
    s = pLdrLoadDll(NULL, 0, &name, &module);
    check("load_odd_length", s, s == INVALID_PARAMETER);

    name = counted(L"version.dll", 0);
    s = pLdrLoadDll(NULL, 0, &name, &module);
    check("load_empty", s, s == UNTRUSTED_MOUNT_POINT);
}

static void handle_cases(void)
{
    HMODULE kernel32 = GetModuleHandleA("kernel32.dll"), module;
    NTSTATUS s;
    USTR name;

    name = counted(L"kernel32.dllXY", 12 * sizeof(WCHAR));
    module = NULL;
    s = pLdrGetDllHandle(NULL, 0, &name, &module);
    check("handle_trailing", s, s == 0 && module == kernel32);

    name = counted(L"kernel32XX.dll", 8 * sizeof(WCHAR));
    module = NULL;
    s = pLdrGetDllHandle(NULL, 0, &name, &module);
    check("handle_short_ext", s, s == 0 && module == kernel32);

    name = counted(L"kernel32.dllXY", 12 * sizeof(WCHAR));
    module = NULL;
    s = pLdrGetDllHandleEx(1, NULL, NULL, &name, &module);
    check("handle_ex_trailing", s, s == 0 && module == kernel32);

    name = counted(L"kernel32.dll\0zz", 15 * sizeof(WCHAR));
    s = pLdrGetDllHandle(NULL, 0, &name, &module);
    check("handle_embedded_nul", s, s == DLL_NOT_FOUND);

    name = counted(L"version.dll\0zz", 14 * sizeof(WCHAR));
    s = pLdrGetDllHandleEx(0, NULL, NULL, &name, &module);
    check("handle_ex_embedded_nul", s, s == DLL_NOT_FOUND);

    name = counted(L"kernel32.dllX", 12 * sizeof(WCHAR) + 1);
    s = pLdrGetDllHandle(NULL, 0, &name, &module);
    check("handle_odd_length", s, s == INVALID_PARAMETER);

    name = counted(L"kernel32.dll", 0);
    s = pLdrGetDllHandle(NULL, 0, &name, &module);
    check("handle_empty", s, s == DLL_NOT_FOUND);
}

static void procedure_cases(void)
{
    HMODULE kernel32 = GetModuleHandleA("kernel32.dll");
    void *tick = GetProcAddress(kernel32, "GetTickCount"), *proc;
    NTSTATUS s;
    ASTR name;

    name = (ASTR){ 12, 12, "GetTickCount64" };
    proc = NULL;
    s = pLdrGetProcedureAddress(kernel32, &name, 0, &proc);
    check("proc_prefix", s, s == 0 && proc == tick);

    name = (ASTR){ 12, 12, "GetTickCountXY" };
    proc = NULL;
    s = pLdrGetProcedureAddress(kernel32, &name, 0, &proc);
    check("proc_trailing", s, s == 0 && proc == tick);

    name = (ASTR){ 14, 14, "GetTickCount\0z" };
    proc = NULL;
    s = pLdrGetProcedureAddress(kernel32, &name, 0, &proc);
    check("proc_embedded_nul", s, s == 0 && proc == tick);

    name = (ASTR){ 0, 0, "GetTickCount" };
    s = pLdrGetProcedureAddress(kernel32, &name, 0, &proc);
    check("proc_empty", s, s == ENTRYPOINT_NOT_FOUND);

    name = (ASTR){ 0, 1, "" };
    s = pLdrGetProcedureAddress(kernel32, &name, 0, &proc);
    check("proc_empty_terminated", s, s == ENTRYPOINT_NOT_FOUND);

    name = (ASTR){ 14, 15, "NoSuchFunction" };
    s = pLdrGetProcedureAddress(kernel32, &name, 0, &proc);
    check("proc_missing", s, s == ENTRYPOINT_NOT_FOUND);

    s = pLdrGetProcedureAddress(kernel32, NULL, 0xfffe, &proc);
    check("proc_missing_ordinal", s, s == ORDINAL_NOT_FOUND);

    /* This executable exports nothing. */
    name = (ASTR){ 14, 15, "NoSuchFunction" };
    s = pLdrGetProcedureAddress(GetModuleHandleA(NULL), &name, 0, &proc);
    check("proc_no_exports", s, s == ENTRYPOINT_NOT_FOUND);

    s = pLdrGetProcedureAddress(GetModuleHandleA(NULL), NULL, 1, &proc);
    check("proc_no_exports_ordinal", s, s == ORDINAL_NOT_FOUND);

    SetLastError(0);
    check("proc_error_name", 0, !GetProcAddress(kernel32, "NoSuchFunction") && GetLastError() == ERROR_PROC_NOT_FOUND);
    SetLastError(0);
    check("proc_error_ordinal", 0, !GetProcAddress(kernel32, (const char *)0xfffe) && GetLastError() == ERROR_INVALID_ORDINAL);
}

static void directory_cases(void)
{
    WCHAR system[MAX_PATH], text[MAX_PATH + 16];
    UINT length = GetSystemDirectoryW(system, MAX_PATH);
    void *cookie;
    NTSTATUS s;
    USTR name;

    /* Only the counted part names the directory; the rest does not exist. */
    wcscpy(text, system);
    wcscat(text, L"\\nonexistent");
    name = counted(text, length * sizeof(WCHAR));
    cookie = NULL;
    s = pLdrAddDllDirectory(&name, &cookie);
    check("directory_trailing", s, s == 0 && cookie);
    if (!s) pLdrRemoveDllDirectory(cookie);

    wcscpy(text, system);
    wcscpy(text + length + 1, L"zz");
    name = counted(text, (length + 3) * sizeof(WCHAR));
    s = pLdrAddDllDirectory(&name, &cookie);
    check("directory_embedded_nul", s, s == OBJECT_NAME_INVALID);

    name = counted(system, length * sizeof(WCHAR) + 1);
    cookie = NULL;
    s = pLdrAddDllDirectory(&name, &cookie);
    check("directory_odd_length", s, s == 0 && cookie);
    if (!s) pLdrRemoveDllDirectory(cookie);
}

/* Last: a loader that reads past Length faults on the inaccessible page. */
static void unterminated_cases(void)
{
    HMODULE kernel32 = GetModuleHandleA("kernel32.dll"), module = NULL;
    void *proc = NULL, *cookie = NULL;
    WCHAR system[MAX_PATH];
    UINT length = GetSystemDirectoryW(system, MAX_PATH);
    NTSTATUS s;
    USTR name;
    ASTR ansi;

    name = counted(guarded(L"version.dll", 22), 22);
    s = pLdrLoadDll(NULL, 0, &name, &module);
    check("load_unterminated", s, s == 0 && module && module == GetModuleHandleA("version.dll"));

    name = counted(guarded(L"kernel32", 16), 16);
    module = NULL;
    s = pLdrGetDllHandleEx(1, NULL, NULL, &name, &module);
    check("handle_unterminated", s, s == 0 && module == kernel32);

    ansi = (ASTR){ 12, 12, guarded("GetTickCount", 12) };
    s = pLdrGetProcedureAddress(kernel32, &ansi, 0, &proc);
    check("proc_unterminated", s, s == 0 && proc == GetProcAddress(kernel32, "GetTickCount"));

    name = counted(guarded(system, length * sizeof(WCHAR)), length * sizeof(WCHAR));
    s = pLdrAddDllDirectory(&name, &cookie);
    check("directory_unterminated", s, s == 0 && cookie);
    if (!s) pLdrRemoveDllDirectory(cookie);
}

int main(void)
{
    HMODULE ntdll = GetModuleHandleA("ntdll.dll");
    pLdrLoadDll = (void *)GetProcAddress(ntdll, "LdrLoadDll");
    pLdrGetDllHandle = (void *)GetProcAddress(ntdll, "LdrGetDllHandle");
    pLdrGetDllHandleEx = (void *)GetProcAddress(ntdll, "LdrGetDllHandleEx");
    pLdrGetProcedureAddress = (void *)GetProcAddress(ntdll, "LdrGetProcedureAddress");
    pLdrAddDllDirectory = (void *)GetProcAddress(ntdll, "LdrAddDllDirectory");
    pLdrRemoveDllDirectory = (void *)GetProcAddress(ntdll, "LdrRemoveDllDirectory");

    load_cases();
    handle_cases();
    procedure_cases();
    directory_cases();
    unterminated_cases();
    printf("failures=%u\n", failures);
    return failures != 0;
}
