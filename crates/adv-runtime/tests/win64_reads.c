// Reads its own image sequentially, then at a position.
#include <windows.h>

static char bytes[3][4096];

int main(void)
{
    char path[MAX_PATH];
    DWORD count;
    GetModuleFileNameA(NULL, path, MAX_PATH);
    HANDLE file = CreateFileA(path, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
    if (file == INVALID_HANDLE_VALUE) return 1;
    for (int i = 0; i < 2; i++)
        if (!ReadFile(file, bytes[i], sizeof(bytes[i]), &count, NULL) || count != sizeof(bytes[i]))
            return 2;
    SetFilePointer(file, 512, NULL, FILE_BEGIN);
    if (!ReadFile(file, bytes[2], 1000, &count, NULL) || count != 1000) return 3;
    CloseHandle(file);
    return memcmp(bytes[0] + 512, bytes[2], 1000) || bytes[0][0] != 'M' ? 4 : 0;
}
