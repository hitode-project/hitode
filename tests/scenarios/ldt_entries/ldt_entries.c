/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 ldt_entries.c -o ldt_entries.exe */
#include <windows.h>

typedef LONG (WINAPI *set_entries)(ULONG, ULONGLONG, ULONG, ULONGLONG);

int main(void)
{
    set_entries set = (void *)GetProcAddress(GetModuleHandleA("ntdll.dll"), "NtSetLdtEntries");
    if (!set || set(0x107, 0x12ca923456789abcULL, 0x10f, 0x5600f37812340123ULL))
        return 1;
    DWORD *table = *(DWORD **)(__readfsdword(0x30) + 0x220);
    if (!table || table[32] != 0x12345678 || table[8192 + 32] != 0x720a9abc ||
        table[33] != 0x56781234 || table[8192 + 33] != 0x13000123)
        return 2;
    if (set(0x107, 0, 0x10000, 0) != (LONG)0xc000011a || table[32] != 0x12345678)
        return 3;
    if (set(0, 0, 0x10f, 0) || table[33] || table[8192 + 33])
        return 4;
    return LoadLibraryA("krnl386.exe16") ? 0 : 5;
}
