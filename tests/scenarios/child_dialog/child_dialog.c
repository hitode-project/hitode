/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 child_dialog.c -o child_dialog.exe -lgdi32 -luser32 */
#include <windows.h>

int main(int argc, char **argv)
{
    if (argc > 1) {
        /* A native dialog is the child's only window. It presents no frames. */
        return MessageBoxW(NULL, L"Continue?", L"Setup", MB_OKCANCEL) == IDOK ? 0 : 1;
    }

    HWND window = CreateWindowW(L"STATIC", L"", WS_POPUP | WS_VISIBLE,
                                0, 0, 160, 120, NULL, NULL, GetModuleHandleW(NULL), NULL);
    if (!window) return 4;
    WCHAR exe[MAX_PATH], command[] = L"child_dialog.exe child";
    STARTUPINFOW startup = {sizeof(startup)};
    PROCESS_INFORMATION child;
    if (!GetModuleFileNameW(NULL, exe, MAX_PATH) ||
        !CreateProcessW(exe, command, NULL, NULL, FALSE, 0, NULL, NULL, &startup, &child))
        return 2;
    CloseHandle(child.hThread);
    /* Parent frames must leave the child's dialog available for input. */
    DWORD code, wait;
    while ((wait = WaitForSingleObject(child.hProcess, 10)) == WAIT_TIMEOUT) {
        HDC dc = GetDC(window);
        PatBlt(dc, 0, 0, 160, 120, DSTINVERT);
        ReleaseDC(window, dc);
        GdiFlush();
    }
    if (wait != WAIT_OBJECT_0 || !GetExitCodeProcess(child.hProcess, &code))
        return 3;
    CloseHandle(child.hProcess);
    return code;
}
