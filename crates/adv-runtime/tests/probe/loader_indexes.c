/* i386 loader metadata and thread startup.
 * Build: i686-w64-mingw32-gcc -O2 -Wall loader_indexes.c -o loader_indexes.exe -lntdll */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

LONG WINAPI LdrFindEntryForAddress(void *, void **);
void *WINAPI RtlEncodeSystemPointer(void *);
LONG WINAPI NtSetInformationProcess(HANDLE, ULONG, void *, ULONG);
LONG WINAPI NtCreateThreadEx(HANDLE *, DWORD, void *, HANDLE, LPTHREAD_START_ROUTINE,
                             void *, ULONG, SIZE_T, SIZE_T, SIZE_T, void *);

struct image {
    void *handlers;
    HMODULE base;
    DWORD size, count;
};

struct table {
    DWORD count, capacity, epoch, overflow;
    struct image entries[512];
};

static void check(const char *name, BOOL ok)
{
    printf("%s=%s\n", name, ok ? "ok" : "fail");
    fflush(stdout);
    if (!ok) ExitProcess(1);
}

static IMAGE_NT_HEADERS *headers(HMODULE base)
{
    return (IMAGE_NT_HEADERS *)((BYTE *)base + ((IMAGE_DOS_HEADER *)base)->e_lfanew);
}

static DWORD *section(HMODULE base, const char *name, DWORD *words)
{
    IMAGE_NT_HEADERS *nt = headers(base);
    IMAGE_SECTION_HEADER *s = IMAGE_FIRST_SECTION(nt);
    for (unsigned i = 0; i < nt->FileHeader.NumberOfSections; i++, s++) {
        if (strcmp((char *)s->Name, name)) continue;
        *words = s->Misc.VirtualSize / sizeof(DWORD);
        return (DWORD *)((BYTE *)base + s->VirtualAddress);
    }
    *words = 0;
    return NULL;
}

static BOOL module_tree(HMODULE nt)
{
    void *entry;
    DWORD words, *data = section(nt, ".data", &words);
    if (LdrFindEntryForAddress(nt, &entry)) return FALSE;
    /* LDR_DATA_TABLE_ENTRY.BaseAddressIndexNode and RTL_RB_TREE.Root/Min. */
    DWORD *root = (DWORD *)((BYTE *)entry + 0x68);
    while (root[2] & ~3u) root = (DWORD *)(root[2] & ~3u);
    DWORD *minimum = root;
    while (*minimum) minimum = (DWORD *)*minimum;
    for (DWORD i = 0; i + 1 < words; i++)
        if (data[i] == (DWORD)root && data[i + 1] == (DWORD)minimum) return TRUE;
    return FALSE;
}

static struct table *inverted_table(HMODULE nt)
{
    DWORD words, *data = section(nt, ".mrdata", &words);
    for (DWORD i = 0; i + sizeof(struct table) / sizeof(DWORD) <= words; i++) {
        struct table *t = (struct table *)(data + i);
        if (t->capacity == 512 && t->entries[0].base == nt &&
            t->entries[0].size == headers(nt)->OptionalHeader.SizeOfImage) return t;
    }
    return NULL;
}

static BOOL valid(struct table *t)
{
    MEMORY_BASIC_INFORMATION mbi;
    if (!t || !t->count || t->count > t->capacity || (t->epoch & 1)) return FALSE;
    if (!VirtualQuery(t, &mbi, sizeof(mbi)) || mbi.Protect != PAGE_READONLY) return FALSE;
    for (DWORD i = 2; i < t->count; i++)
        if (t->entries[i - 1].base >= t->entries[i].base) return FALSE;
    return TRUE;
}

static struct image *find_image(struct table *t, HMODULE base)
{
    for (DWORD i = 0; i < t->count; i++)
        if (t->entries[i].base == base) return &t->entries[i];
    return NULL;
}

static DWORD WINAPI skipped(void *unused)
{
    return __readfsdword(0x2c) == 0;
}

static void replace_tls(DWORD *tls)
{
    DWORD count = tls[-2], marker = 123;
    DWORD *block = HeapAlloc(GetProcessHeap(), HEAP_ZERO_MEMORY, 8 + 4 * (count + 1));
    if (!block) return;
    /* A private vector can leave both header words zero. Windows copies
     * PreviousCount slots and does not synthesize a header. */
    DWORD *vector = block + 2;
    /* PROCESS_TLS_INFORMATION with one thread record. */
    DWORD grow[] = {0, 1, 1, count, 0, (DWORD)vector, 0};
    DWORD slot[] = {0, 0, 1, count - 1, 0, (DWORD)&marker, 0};
    DWORD restore[] = {0, 1, 1, count, 0, (DWORD)tls, 0};
    HANDLE process = GetCurrentProcess();
    check("replace_vector", !NtSetInformationProcess(process, 35, grow, sizeof(grow)) &&
          grow[4] == 2 && grow[5] == (DWORD)tls && grow[6] == GetCurrentThreadId() &&
          __readfsdword(0x2c) == (DWORD)vector && !block[0] && !memcmp(vector, tls, 4 * count));
    check("replace_slot", !NtSetInformationProcess(process, 35, slot, sizeof(slot)) &&
          slot[4] == 2 && slot[5] == tls[count - 1] && !slot[6] && vector[count - 1] == (DWORD)&marker);
    vector[count - 1] = slot[5];
    check("restore_vector", !NtSetInformationProcess(process, 35, restore, sizeof(restore)) &&
          restore[5] == (DWORD)vector && __readfsdword(0x2c) == (DWORD)tls);
    HeapFree(GetProcessHeap(), 0, block);
}

int main(void)
{
    HMODULE nt = GetModuleHandleA("ntdll.dll");
    DWORD *tls = (DWORD *)__readfsdword(0x2c);
    HANDLE thread;
    DWORD code;
    check("tls_vector", tls && tls[-2] && HeapSize(GetProcessHeap(), 0, tls - 2) == 8 + 4 * tls[-2]);
    check("module_tree", module_tree(nt));
    struct table *t = inverted_table(nt);
    check("inverted_table", valid(t) && find_image(t, GetModuleHandleA(NULL)));
    {
        DWORD before = t->count;
        HMODULE dll = LoadLibraryA("handlers.dll");
        if (!dll) return 1;
        struct image *image = find_image(t, dll);
        IMAGE_DATA_DIRECTORY dir = headers(dll)->OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG];
        void *handlers = (BYTE *)dll + dir.VirtualAddress + 72;
        check("safe_seh", valid(t) && t->count == before + 1 && dir.Size == 64 && image &&
              image->handlers == RtlEncodeSystemPointer(handlers) && image->count == 1);
        check("unload", FreeLibrary(dll) && valid(t) && t->count == before && !find_image(t, dll));
        DWORD epoch = t->epoch;
        check("failed_import", !LoadLibraryA("broken.dll") && GetLastError() == ERROR_MOD_NOT_FOUND &&
              valid(t) && t->epoch != epoch && t->count == before);
    }
    replace_tls(tls);
    /* THREAD_CREATE_FLAGS_SKIP_LOADER_INIT. Return through normal thread shutdown. */
    if (NtCreateThreadEx(&thread, THREAD_ALL_ACCESS, NULL, GetCurrentProcess(), skipped,
                         NULL, 0x20, 0, 0, 0, NULL)) return 1;
    check("skip_loader", WaitForSingleObject(thread, 5000) == WAIT_OBJECT_0 &&
          GetExitCodeThread(thread, &code) && code == 1);
    CloseHandle(thread);
    return 0;
}
