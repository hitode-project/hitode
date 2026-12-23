/* Authored game files whose bytes arrive from a server while the guest runs.
 * Build: i686-w64-mingw32-gcc -O2 -Wall network_files.c -o network_files.exe */
#include <windows.h>
#include <stdio.h>

#define SIZE (6 * 1024 * 1024 + 123)

static volatile LONG ticks, finished;

static void check(const char *name, BOOL ok)
{
    printf("%s=%s\n", name, ok ? "ok" : "FAIL"); fflush(stdout);
    if (!ok) { printf("error=%lu\n", GetLastError()); ExitProcess(1); }
}
/* The host test fills its files with the same bytes. */
static BYTE expected(DWORD at)
{
    return (BYTE)((at * 2654435761u) >> 24);
}
static BOOL matches(const BYTE *bytes, DWORD at, DWORD count)
{
    DWORD i;
    for (i = 0; i < count; i++) if (bytes[i] != expected(at + i)) return FALSE;
    return TRUE;
}
static HANDLE open_file(const char *name, DWORD access, DWORD disposition)
{
    HANDLE file = CreateFileA(name, access, FILE_SHARE_READ, NULL, disposition, 0, NULL);
    check(name, file != INVALID_HANDLE_VALUE);
    return file;
}
static DWORD WINAPI count(void *arg)
{
    while (!finished) { InterlockedIncrement(&ticks); Sleep(5); }
    return 0;
}

int main(void)
{
    static BYTE buffer[200000];
    HANDLE file, map, thread;
    const BYTE *view;
    BYTE *writable;
    DWORD done, i;
    char text[8];

    file = open_file("data.pak", GENERIC_READ, OPEN_EXISTING);
    check("size", GetFileSize(file, NULL) == SIZE);
    /* The server holds this first read back; another thread must run on. */
    thread = CreateThread(NULL, 0, count, NULL, 0, NULL);
    check("slow read", ReadFile(file, buffer, 1000, &done, NULL) && done == 1000);
    check("other thread ran", ticks >= 10);
    finished = 1;
    WaitForSingleObject(thread, INFINITE);
    check("slow bytes", matches(buffer, 0, done));
    for (i = 1; i < 40; i++)
    {
        DWORD at = (i * 1234577u) % (SIZE - sizeof(buffer));
        SetFilePointer(file, at, NULL, FILE_BEGIN);
        if (!ReadFile(file, buffer, sizeof(buffer), &done, NULL) || done != sizeof(buffer)
            || !matches(buffer, at, done)) check("random read", FALSE);
    }
    check("random reads", TRUE);
    SetFilePointer(file, SIZE - 50, NULL, FILE_BEGIN);
    check("tail", ReadFile(file, buffer, 1000, &done, NULL) && done == 50
        && matches(buffer, SIZE - 50, 50));

    map = CreateFileMappingA(file, NULL, PAGE_READONLY, 0, 0, NULL);
    check("section", map != NULL);
    view = MapViewOfFile(map, FILE_MAP_READ, 0, 0, 0);
    check("view", view != NULL);
    for (i = 0; i < SIZE; i += 70001)
        if (view[i] != expected(i)) check("view bytes", FALSE);
    check("view bytes", view[SIZE - 1] == expected(SIZE - 1));
    UnmapViewOfFile(view);
    CloseHandle(map);
    CloseHandle(file);

    /* A write in the middle keeps the bytes around it. */
    file = open_file("system.dat", GENERIC_READ | GENERIC_WRITE, OPEN_EXISTING);
    SetFilePointer(file, 100000, NULL, FILE_BEGIN);
    check("write", WriteFile(file, "SAVE", 4, &done, NULL) && done == 4);
    SetFilePointer(file, 99000, NULL, FILE_BEGIN);
    check("around", ReadFile(file, buffer, 2000, &done, NULL) && done == 2000
        && matches(buffer, 99000, 1000) && !memcmp(buffer + 1000, "SAVE", 4)
        && matches(buffer + 1004, 100004, 996));
    CloseHandle(file);

    file = open_file("mapped.dat", GENERIC_READ | GENERIC_WRITE, OPEN_EXISTING);
    map = CreateFileMappingA(file, NULL, PAGE_READWRITE, 0, 0, NULL);
    writable = MapViewOfFile(map, FILE_MAP_WRITE, 0, 0, 0);
    check("writable view", writable && matches(writable, 0, 150000));
    memcpy(writable + 70000, "VIEW", 4);
    UnmapViewOfFile(writable);
    CloseHandle(map);
    CloseHandle(file);

    file = open_file("cut.dat", GENERIC_WRITE, CREATE_ALWAYS);
    check("rewrite", WriteFile(file, "new", 3, &done, NULL) && done == 3);
    CloseHandle(file);

    file = open_file("shorter.dat", GENERIC_READ | GENERIC_WRITE, OPEN_EXISTING);
    SetFilePointer(file, 90000, NULL, FILE_BEGIN);
    check("shorten", SetEndOfFile(file));
    CloseHandle(file);

    check("rename", MoveFileA("moved.dat", "renamed.dat"));
    file = open_file("renamed.dat", GENERIC_READ, OPEN_EXISTING);
    check("renamed bytes", ReadFile(file, buffer, 5000, &done, NULL) && done == 5000
        && matches(buffer, 0, 5000));
    CloseHandle(file);

    /* The usual way to save: write a new file over the old one. */
    file = open_file("save.tmp", GENERIC_WRITE, CREATE_NEW);
    WriteFile(file, "slot", 4, &done, NULL);
    CloseHandle(file);
    check("replace", MoveFileExA("save.tmp", "slot.dat", MOVEFILE_REPLACE_EXISTING));
    file = open_file("slot.dat", GENERIC_READ, OPEN_EXISTING);
    check("replaced bytes", ReadFile(file, text, 8, &done, NULL) && done == 4
        && !memcmp(text, "slot", 4));
    CloseHandle(file);
    check("read-only", SetFileAttributesA("locked.dat", FILE_ATTRIBUTE_READONLY));
    file = open_file("locked.dat", GENERIC_READ, OPEN_EXISTING);
    check("read-only bytes", ReadFile(file, buffer, 150000, &done, NULL) && done == 150000
        && matches(buffer, 0, done));
    CloseHandle(file);

    /* A scatter read takes its pages only. */
    file = CreateFileA("scatter.dat", GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING,
        FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED, NULL);
    check("scatter.dat", file != INVALID_HANDLE_VALUE);
    {
        FILE_SEGMENT_ELEMENT segments[2] = {{0}};
        OVERLAPPED where = {0};
        BYTE *page = VirtualAlloc(NULL, 4096, MEM_COMMIT, PAGE_READWRITE);
        segments[0].Buffer = PtrToPtr64(page);
        where.Offset = 8192;
        check("scatter", (ReadFileScatter(file, segments, 4096, NULL, &where)
            || GetLastError() == ERROR_IO_PENDING)
            && GetOverlappedResult(file, &where, &done, TRUE) && done == 4096
            && matches(page, 8192, 4096));
    }
    CloseHandle(file);
    check("delete", DeleteFileA("gone.dat"));
    check("deleted", GetFileAttributesA("gone.dat") == INVALID_FILE_ATTRIBUTES);
    return 0;
}
