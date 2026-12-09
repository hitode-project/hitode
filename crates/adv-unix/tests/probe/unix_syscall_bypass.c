/* The Unix syscall binding probe: hooks ntdll.dll!NtEnumerateKey with a 5-byte
 * inline jump before loading user32.dll (which loads win32u.so). User-mode PE
 * calls hit the hook, while win32u.so's own NtEnumerateKey calls bind directly
 * to the host dispatcher and bypass the PE hook.
 * Build: i686-w64-mingw32-gcc -O1 -o unix_syscall_bypass.exe unix_syscall_bypass.c */
#include <windows.h>
#include <stdio.h>
#include <string.h>

typedef LONG (WINAPI *nt_enum_key_fn)(
    HANDLE key, ULONG index, ULONG info_class, void *info, ULONG length, ULONG *result_len);
typedef BOOL (WINAPI *enum_display_devices_fn)(
    LPCSTR device, DWORD dev_num, PDISPLAY_DEVICEA display, DWORD flags);

static volatile LONG hook_hits = 0;

static LONG WINAPI hooked_enum_key(
    HANDLE key, ULONG index, ULONG info_class, void *info, ULONG length, ULONG *result_len)
{
    (void)key;
    (void)index;
    (void)info_class;
    (void)info;
    (void)length;
    (void)result_len;
    InterlockedIncrement(&hook_hits);
    return (LONG)0xc0000022u; /* STATUS_ACCESS_DENIED */
}

int main(void)
{
    HMODULE ntdll = GetModuleHandleA("ntdll.dll");
    unsigned char *target = (unsigned char *)GetProcAddress(ntdll, "NtEnumerateKey");
    unsigned char saved[5];
    unsigned char patch[5];
    DWORD old_prot = 0;
    ULONG out_len = 0;
    LONG pe_status;
    LONG hits_after_pe, hits_after_win32u;
    HMODULE user32;
    enum_display_devices_fn enum_devices;
    DISPLAY_DEVICEA dd;
    BOOL listed;

    if (!target)
    {
        printf("missing NtEnumerateKey\n");
        return 2;
    }

    memcpy(saved, target, sizeof(saved));
    if (!VirtualProtect(target, sizeof(patch), PAGE_EXECUTE_READWRITE, &old_prot))
    {
        printf("VirtualProtect failed\n");
        return 3;
    }

    patch[0] = 0xe9; /* jmp rel32 */
    {
        INT32 rel = (INT32)((unsigned char *)hooked_enum_key - (target + 5));
        memcpy(patch + 1, &rel, sizeof(rel));
    }
    memcpy(target, patch, sizeof(patch));
    FlushInstructionCache(GetCurrentProcess(), target, sizeof(patch));

    pe_status = ((nt_enum_key_fn)target)(NULL, 0, 0, NULL, 0, &out_len);
    hits_after_pe = hook_hits;

    /* Loading user32.dll initializes win32u.so and enumerates DISPLAY registry keys. */
    user32 = LoadLibraryA("user32.dll");
    enum_devices = user32 ? (enum_display_devices_fn)GetProcAddress(user32, "EnumDisplayDevicesA") : NULL;
    memset(&dd, 0, sizeof(dd));
    dd.cb = sizeof(dd);
    listed = enum_devices ? enum_devices(NULL, 0, &dd, 0) : FALSE;
    hits_after_win32u = hook_hits;

    memcpy(target, saved, sizeof(saved));
    FlushInstructionCache(GetCurrentProcess(), target, sizeof(saved));
    VirtualProtect(target, sizeof(saved), old_prot, &old_prot);

    printf("pe=0x%08lx hits_pe=%ld hits_win32u=%ld listed=%d\n",
           (unsigned long)pe_status, hits_after_pe, hits_after_win32u, listed ? 1 : 0);
    return (pe_status == (LONG)0xc0000022u && hits_after_pe == 1 && hits_after_win32u == 1 && listed) ? 0 : 1;
}
