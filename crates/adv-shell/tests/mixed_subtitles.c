/* A window in each of two processes of different machine types. The root
 * shows a line, starts the other build as its child, and shows another line
 * after the child exits. Space ends each line. Build at both widths. */
#include <windows.h>

#ifdef _WIN64
#define READER L"LunaHook64.dll"
#define CHILD L"mixed32.exe"
#else
#define READER L"LunaHook32.dll"
#define CHILD L"mixed64.exe"
#endif

static volatile WCHAR result;
static BOOL done;

__declspec(dllexport) void __cdecl show(const WCHAR *text)
{
    result = text[0];
}

static void (__cdecl *volatile draw)(const WCHAR *) = show;

static LRESULT CALLBACK proc(HWND hwnd, UINT msg, WPARAM w, LPARAM l)
{
    if (msg == WM_KEYDOWN && w == VK_SPACE) done = TRUE;
    return DefWindowProcW(hwnd, msg, w, l);
}

static void pump(void)
{
    MSG msg;
    while (PeekMessageW(&msg, NULL, 0, 0, PM_REMOVE)) DispatchMessageW(&msg);
}

/* Without its own reader the window presents frames but shows no text. */
static void line(HWND hwnd, const WCHAR *text)
{
    SetForegroundWindow(hwnd);
    SetFocus(hwnd);
    for (done = FALSE; !done; Sleep(200)) {
        HDC dc = GetDC(hwnd);
        RECT area = {0, 100, 32, 132};
        FillRect(dc, &area, GetStockObject(WHITE_BRUSH));
        if (GetModuleHandleW(READER)) {
            draw(text);
            TextOutW(dc, 0, 0, text, lstrlenW(text));
        }
        ReleaseDC(hwnd, dc);
        GdiFlush();
        pump();
    }
}

int main(int argc, char **argv)
{
    WNDCLASSW cls = { .lpfnWndProc = proc, .hInstance = GetModuleHandleW(NULL),
                      .hbrBackground = GetStockObject(BLACK_BRUSH), .lpszClassName = L"Mixed" };
    if (!RegisterClassW(&cls)) return 1;
    HWND hwnd = CreateWindowW(cls.lpszClassName, L"", WS_POPUP | WS_VISIBLE,
                              0, 0, 320, 200, NULL, NULL, cls.hInstance, NULL);
    if (!hwnd) return 2;
    UpdateWindow(hwnd);
    if (argc > 1) {
        line(hwnd, L"\x304b\x304d\x304f");
        return 0;
    }
    line(hwnd, L"\x3042\x3044\x3046");

    STARTUPINFOW si = { .cb = sizeof(si) };
    PROCESS_INFORMATION pi;
    WCHAR command[] = L"mixed child";
    if (!CreateProcessW(CHILD, command, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi))
        return 1000 + GetLastError();
    while (MsgWaitForMultipleObjects(1, &pi.hProcess, FALSE, INFINITE, QS_ALLINPUT) != WAIT_OBJECT_0)
        pump();
    DWORD code;
    if (!GetExitCodeProcess(pi.hProcess, &code)) return 3;
    if (code) return 2000 + code;
    line(hwnd, L"\x3055\x3057\x3059");
    return 0;
}
