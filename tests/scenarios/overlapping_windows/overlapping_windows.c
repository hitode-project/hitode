/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 overlapping_windows.c -o overlapping_windows.exe -lgdi32 -luser32 */
#include <windows.h>

static HWND show(HWND owner)
{
    HWND window = CreateWindowA("STATIC", "", WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                                100, 100, 400, 300, owner, NULL, GetModuleHandleA(NULL), NULL);
    HDC dc = GetDC(window);
    PatBlt(dc, 0, 0, 400, 300, BLACKNESS);
    ReleaseDC(window, dc);
    GdiFlush();
    return window;
}

int main(void)
{
    HWND back = show(NULL);
    HWND front = show(back);
    MSG msg;
    RECT a, b;
    /* Pump the driver's deferred moves. An identical frame must stay aligned. */
    while (PeekMessageA(&msg, NULL, 0, 0, PM_REMOVE))
        DispatchMessageA(&msg);
    if (!GetWindowRect(back, &a) || !GetWindowRect(front, &b))
        return 1;
    return EqualRect(&a, &b) ? 0 : 2;
}
