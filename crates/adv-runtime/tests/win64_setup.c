/* A 64-bit setup on a disc: install a file and itself, then run from there. */
#include <windows.h>
#include <wchar.h>

int wmain(void)
{
    static const WCHAR folder[] = L"C:\\Program Files\\Wide Probe";
    WCHAR path[MAX_PATH], directory[MAX_PATH];
    if (!GetModuleFileNameW(NULL, path, MAX_PATH)) return 1;
    if (!GetCurrentDirectoryW(MAX_PATH, directory)) return 2;
    if (!_wcsicmp(path + wcslen(path) - 9, L"\\game.exe")) return GetDriveTypeW(L"D:\\") == DRIVE_CDROM ? 7 : 8; /* privacy: allow authored guest path */
    if (_wcsicmp(path, L"D:\\setup.exe")) return 3; /* privacy: allow authored guest path */
    if (_wcsicmp(directory, L"D:\\")) return 4; /* privacy: allow authored guest path */
    if (!CreateDirectoryW(folder, NULL)) return 5;
    if (!CopyFileW(L"data.bin", L"C:\\Program Files\\Wide Probe\\data.bin", TRUE)) return 6;
    if (!CopyFileW(path, L"C:\\Program Files\\Wide Probe\\game.exe", TRUE)) return 9;
    return 0;
}
