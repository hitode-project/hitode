/* Exercise the win32u Unix message queue and dispatch back into a PE64 WndProc. */
#include <windows.h>

static LRESULT CALLBACK proc(HWND hwnd, UINT msg, WPARAM wparam, LPARAM lparam)
{
    if (msg == WM_APP) return wparam + lparam;
    return DefWindowProcW(hwnd, msg, wparam, lparam);
}

int main(void)
{
    WNDCLASSW cls = { .lpfnWndProc = proc, .hInstance = GetModuleHandleW(NULL),
                      .lpszClassName = L"MessageProbe" };
    if (!RegisterClassW(&cls)) return 1;
    HWND hwnd = CreateWindowW(cls.lpszClassName, L"", 0, 0, 0, 0, 0, HWND_MESSAGE,
                              NULL, cls.hInstance, NULL);
    if (!hwnd) return 2;
    if (!PostMessageW(hwnd, WM_APP, 19, 23)) return 3;
    MSG msg;
    if (!PeekMessageW(&msg, hwnd, WM_APP, WM_APP, PM_REMOVE)) return 4;
    if (DispatchMessageW(&msg) != 42) return 5;
    if (PeekMessageW(&msg, hwnd, WM_APP, WM_APP, PM_REMOVE)) return 6;
    // spec: NAT-BODY-12
    BYTE keys[256] = {0};
    keys['A'] = 0xff;
    if (!SetKeyboardState(keys) || GetKeyState('A') != (SHORT)0xff81) return 8;
    keys['A'] = 1;
    if (!SetKeyboardState(keys) || GetKeyState('A') != 1) return 9;
    return DestroyWindow(hwnd) ? 0 : 7;
}
