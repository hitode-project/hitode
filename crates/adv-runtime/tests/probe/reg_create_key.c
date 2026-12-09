/* RegCreateKeyExW must return ERROR_FILE_NOT_FOUND instead of recursing to
 * stack overflow when a hooked NtCreateKey/NtOpenKey returns
 * STATUS_OBJECT_NAME_NOT_FOUND for a single-component subkey (NAT-BODY-21).
 * Build: i686-w64-mingw32-gcc -O2 -Wall -o reg_create_key.exe reg_create_key.c */
#include <windows.h>
#include <stdio.h>
#include <string.h>

typedef LONG NTSTATUS;
#define STATUS_OBJECT_NAME_NOT_FOUND ((NTSTATUS)0xC0000034L)

typedef struct {
    USHORT Length;
    USHORT MaximumLength;
    PWSTR Buffer;
} USTR;

typedef struct {
    ULONG Length;
    HANDLE RootDirectory;
    USTR *ObjectName;
    ULONG Attributes;
    PVOID SecurityDescriptor;
    PVOID SecurityQualityOfService;
} OBJATTR;

typedef NTSTATUS (WINAPI *NtCreateKeyFn)(
    PHANDLE, ACCESS_MASK, OBJATTR *, ULONG, USTR *, ULONG, PULONG);
typedef NTSTATUS (WINAPI *NtOpenKeyFn)(PHANDLE, ACCESS_MASK, OBJATTR *);
typedef NTSTATUS (WINAPI *NtOpenKeyExFn)(PHANDLE, ACCESS_MASK, OBJATTR *, ULONG);

static const HANDLE VIRTUAL_ROOT = (HANDLE)(ULONG_PTR)0x01810000u;

struct hook {
    BYTE *target;
    BYTE saved[5];
    BYTE *trampoline;
};

static struct hook hook_create, hook_open, hook_open_ex;
static unsigned create_hits, open_hits;
static unsigned failures;

static void check(const char *name, int passed)
{
    printf("%s=%s\n", name, passed ? "ok" : "FAIL");
    fflush(stdout);
    if (!passed) failures++;
}

static int install_hook(struct hook *h, const char *name, void *detour)
{
    HMODULE ntdll = GetModuleHandleA("ntdll.dll");
    BYTE *fn = (BYTE *)GetProcAddress(ntdll, name);
    if (!fn || fn[0] != 0xb8) return 0; /* mov eax, imm32 */
    BYTE *tramp = (BYTE *)VirtualAlloc(NULL, 64, MEM_COMMIT | MEM_RESERVE,
                                       PAGE_EXECUTE_READWRITE);
    if (!tramp) return 0;
    memcpy(h->saved, fn, 5);
    memcpy(tramp, fn, 5);
    tramp[5] = 0xe9;
    INT32 back = (INT32)((fn + 5) - (tramp + 10));
    memcpy(tramp + 6, &back, 4);
    FlushInstructionCache(GetCurrentProcess(), tramp, 16);

    DWORD old = 0;
    if (!VirtualProtect(fn, 5, PAGE_EXECUTE_READWRITE, &old)) return 0;
    fn[0] = 0xe9;
    INT32 rel = (INT32)((BYTE *)detour - (fn + 5));
    memcpy(fn + 1, &rel, 4);
    VirtualProtect(fn, 5, old, &old);
    FlushInstructionCache(GetCurrentProcess(), fn, 5);

    h->target = fn;
    h->trampoline = tramp;
    return 1;
}

static void remove_hook(struct hook *h)
{
    if (!h->target) return;
    DWORD old = 0;
    VirtualProtect(h->target, 5, PAGE_EXECUTE_READWRITE, &old);
    memcpy(h->target, h->saved, 5);
    VirtualProtect(h->target, 5, old, &old);
    FlushInstructionCache(GetCurrentProcess(), h->target, 5);
    h->target = NULL;
}

static NTSTATUS WINAPI detour_create_key(
    PHANDLE key, ACCESS_MASK access, OBJATTR *attr, ULONG title_index,
    USTR *cls, ULONG options, PULONG disp)
{
    if (attr && attr->RootDirectory == VIRTUAL_ROOT) {
        create_hits++;
        if (key) *key = NULL;
        return STATUS_OBJECT_NAME_NOT_FOUND;
    }
    return ((NtCreateKeyFn)hook_create.trampoline)(
        key, access, attr, title_index, cls, options, disp);
}

static NTSTATUS WINAPI detour_open_key(
    PHANDLE key, ACCESS_MASK access, OBJATTR *attr)
{
    if (attr && attr->RootDirectory == VIRTUAL_ROOT) {
        open_hits++;
        if (key) *key = NULL;
        return STATUS_OBJECT_NAME_NOT_FOUND;
    }
    return ((NtOpenKeyFn)hook_open.trampoline)(key, access, attr);
}

static NTSTATUS WINAPI detour_open_key_ex(
    PHANDLE key, ACCESS_MASK access, OBJATTR *attr, ULONG options)
{
    if (attr && attr->RootDirectory == VIRTUAL_ROOT) {
        open_hits++;
        if (key) *key = NULL;
        return STATUS_OBJECT_NAME_NOT_FOUND;
    }
    return ((NtOpenKeyExFn)hook_open_ex.trampoline)(key, access, attr, options);
}

int main(void)
{
    HKEY out = NULL;
    DWORD disp = 0;
    LSTATUS st = RegCreateKeyExW(
        HKEY_CURRENT_USER, L"Software\\HitodeProbeReg\\A\\B", 0, NULL, 0,
        KEY_ALL_ACCESS, NULL, &out, &disp);
    check("nested_create", st == ERROR_SUCCESS && out != NULL);
    if (out) RegCloseKey(out);

    check("hook_installed",
          install_hook(&hook_create, "NtCreateKey", detour_create_key) &&
          install_hook(&hook_open, "NtOpenKey", detour_open_key) &&
          install_hook(&hook_open_ex, "NtOpenKeyEx", detour_open_key_ex));

    create_hits = open_hits = 0;
    out = (HKEY)(ULONG_PTR)0xdeadbeefu;
    st = RegCreateKeyExW((HKEY)VIRTUAL_ROOT, L"Leaf", 0, NULL, 0,
                         KEY_ALL_ACCESS, NULL, &out, &disp);
    check("single_component",
          st == ERROR_FILE_NOT_FOUND && out == NULL &&
          create_hits >= 1 && create_hits <= 4 && open_hits <= 4);

    create_hits = open_hits = 0;
    out = (HKEY)(ULONG_PTR)0xdeadbeefu;
    st = RegCreateKeyExW((HKEY)VIRTUAL_ROOT, L"Leaf\\", 0, NULL, 0,
                         KEY_ALL_ACCESS, NULL, &out, &disp);
    check("trailing_slash",
          st == ERROR_FILE_NOT_FOUND && out == NULL &&
          create_hits >= 1 && create_hits <= 6 && open_hits <= 6);

    create_hits = open_hits = 0;
    out = (HKEY)(ULONG_PTR)0xdeadbeefu;
    st = RegCreateKeyExW((HKEY)VIRTUAL_ROOT, L"Parent\\Leaf", 0, NULL, 0,
                         KEY_ALL_ACCESS, NULL, &out, &disp);
    check("multi_component",
          st == ERROR_FILE_NOT_FOUND && out == NULL &&
          create_hits >= 2 && create_hits <= 6 && open_hits <= 6);

    remove_hook(&hook_open_ex);
    remove_hook(&hook_open);
    remove_hook(&hook_create);

    out = NULL;
    st = RegCreateKeyExW(
        HKEY_CURRENT_USER, L"Software\\HitodeProbeReg\\C\\D", 0, NULL, 0,
        KEY_ALL_ACCESS, NULL, &out, &disp);
    check("normal_after", st == ERROR_SUCCESS && out != NULL);
    if (out) RegCloseKey(out);

    return failures ? 1 : 0;
}
