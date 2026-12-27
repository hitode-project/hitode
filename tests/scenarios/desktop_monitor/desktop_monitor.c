/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 desktop_monitor.c -o desktop_monitor.exe -lgdi32 -luser32 */
#include <windows.h>

static BOOL CALLBACK count_monitor(HMONITOR monitor, HDC dc, LPRECT bounds, LPARAM data)
{
    const RECT screen = {0, 0, 2560, 1440};
    if (!EqualRect(bounds, &screen))
        return FALSE;
    ++*(int *)data;
    return TRUE;
}

int main(void)
{
    int count = 0;
    HDC dc = GetDC(NULL);
    if (!dc)
        return 1;
    BOOL ok = EnumDisplayMonitors(dc, NULL, count_monitor, (LPARAM)&count);
    ReleaseDC(NULL, dc);
    return ok && count == 1 ? 0 : 2;
}
