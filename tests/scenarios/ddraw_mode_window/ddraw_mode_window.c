/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 ddraw_mode_window.c -o ddraw_mode_window.exe -lddraw -lgdi32 -luser32 */
#define COBJMACROS
#include <windows.h>
#include <ddraw.h>

int main(void)
{
    HINSTANCE instance = GetModuleHandleA(NULL);
    WNDCLASSA wc = {.hInstance = instance, .lpszClassName = "Canvas", .lpfnWndProc = DefWindowProcA};
    RegisterClassA(&wc);
    HWND window = CreateWindowA("Canvas", "", WS_POPUP | WS_VISIBLE, 40, 60, 360, 240,
                                NULL, NULL, instance, NULL);
    IDirectDraw *draw;
    if (!window || FAILED(DirectDrawCreate(NULL, &draw, NULL)))
        return 1;
    ShowWindow(window, SW_HIDE);
    if (FAILED(IDirectDraw_SetCooperativeLevel(draw, window, DDSCL_EXCLUSIVE | DDSCL_FULLSCREEN)))
        return 2;
    /* The application draws with GDI, without creating a primary surface. */
    if (FAILED(IDirectDraw_SetDisplayMode(draw, 800, 600, 32)))
        return 3;
    RECT rect, mode = {0, 0, 800, 600};
    if (!GetWindowRect(window, &rect) || !EqualRect(&rect, &mode))
        return 4;
    if (!GetClientRect(window, &rect) || !EqualRect(&rect, &mode))
        return 5;
    ShowWindow(window, SW_SHOW);
    HDC dc = GetDC(window);
    PatBlt(dc, 0, 0, 800, 500, WHITENESS);
    if (GetPixel(dc, 10, 10) != RGB(255, 255, 255) || GetPixel(dc, 10, 550) != RGB(0, 0, 0))
        return 6;
    ReleaseDC(window, dc);
    IDirectDraw_SetCooperativeLevel(draw, window, DDSCL_NORMAL);
    IDirectDraw_Release(draw);
    return 0;
}
