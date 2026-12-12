/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 -Wall -o hotpatch.exe hotpatch.c
 *
 * Hooks that read the hot-patch slack before builtin exports (WINE-SRC-6).
 * argv[1] picks the run:
 *   strict     A hook that accepts only NOP slack reads CreateFontA directly
 *              and TextOutA through ReadProcessMemory, and a hook that
 *              accepts either patches CreateFontW. Without NOP slack it
 *              gives up and the process crashes; exit 0 means the NOP hook
 *              found its slack and the slack it did not need stayed INT3.
 *   plain      A crash that read no slack.
 *   accepting  A crash after a hook that read and patched its slack.
 */
#include <windows.h>
#include <string.h>

static const unsigned char nop[7] = {0x90, 0x90, 0x90, 0x90, 0x90, 0x8b, 0xff};
static const unsigned char int3[7] = {0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0x8b, 0xff};

static unsigned char *slack(const char *module, const char *name)
{
    return (unsigned char *)GetProcAddress(LoadLibraryA(module), name) - 5;
}

// A hook that accepts either slack: it checks, then claims the slack with
// a jump to itself, leaving the entry as it is.
static int patch(unsigned char *at)
{
    DWORD old;
    if (memcmp(at, nop, 7) && memcmp(at, int3, 7))
        return 0;
    if (!VirtualProtect(at, 7, PAGE_EXECUTE_READWRITE, &old))
        return 0;
    at[0] = 0xe9;
    *(DWORD *)(at + 1) = (DWORD)-5;
    VirtualProtect(at, 7, old, &old);
    FlushInstructionCache(GetCurrentProcess(), at, 7);
    return 1;
}

static void crash(void)
{
    RaiseException(EXCEPTION_ACCESS_VIOLATION, EXCEPTION_NONCONTINUABLE, 0, NULL);
}

int main(int argc, char **argv)
{
    const char *run = argc > 1 ? argv[1] : "";
    if (!strcmp(run, "plain"))
        crash();
    if (!strcmp(run, "accepting")) {
        if (!patch(slack("gdi32.dll", "CreateFontW")))
            return 2;
        crash();
    }
    if (strcmp(run, "strict"))
        return 3;
    unsigned char text[7];
    SIZE_T got = 0;
    int direct = !memcmp(slack("gdi32.dll", "CreateFontA"), nop, 7);
    int copied = ReadProcessMemory(GetCurrentProcess(), slack("gdi32.dll", "TextOutA"), text, 7, &got)
        && got == 7 && !memcmp(text, nop, 7);
    if (!direct || !copied) {
        patch(slack("gdi32.dll", "CreateFontW"));
        crash();
    }
    // Reading more slack now would choose it on a crash: only the copy looks.
    if (memcmp(slack("gdi32.dll", "CreateFontW"), int3, 7)
        || memcmp(slack("gdi32.dll", "GetBkColor"), int3, 7))
        return 4;
    return 0;
}
