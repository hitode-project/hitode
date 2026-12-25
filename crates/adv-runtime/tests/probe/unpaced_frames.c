/* Draws whole frames for 300 ms, changing the picture every 50 ms.
 * The parent peeks between frames and its child yields explicitly.
 * Both yield after a missed refresh and then poll without drawing.
 * Build: i686-w64-mingw32-gcc -O1 -o unpaced_frames.exe unpaced_frames.c -lgdi32 -lddraw -ldxguid */
#include <windows.h>
#include <ddraw.h>
#include <stdio.h>

static HRESULT show(IDirectDrawSurface7 *primary, IDirectDrawSurface7 *picture, DDBLTFX *fill)
{
    RECT all = {0, 0, 64, 32};
    HRESULT hr = IDirectDrawSurface7_Blt(picture, NULL, NULL, NULL, DDBLT_COLORFILL | DDBLT_WAIT, fill);
    return hr ? hr : IDirectDrawSurface7_Blt(primary, &all, picture, NULL, DDBLT_WAIT, NULL);
}

int main(int argc, char **argv)
{
    HWND window = CreateWindowW(L"static", L"frames", WS_POPUP | WS_VISIBLE, 0, 0, 64, 32, 0, 0, 0, 0);
    DDSURFACEDESC2 desc = {sizeof(desc)};
    DDBLTFX fill = {sizeof(fill)};
    IDirectDraw7 *draw;
    IDirectDrawSurface7 *primary, *picture;
    DWORD start, frames = 0, code = 0;
    LARGE_INTEGER unit, before, after;
    LONGLONG late = MAXLONGLONG;
    MSG message;

    if (DirectDrawCreateEx(NULL, (void **)&draw, &IID_IDirectDraw7, NULL)) return 1;
    if (IDirectDraw7_SetCooperativeLevel(draw, window, DDSCL_NORMAL)) return 2;
    desc.dwFlags = DDSD_CAPS;
    desc.ddsCaps.dwCaps = DDSCAPS_PRIMARYSURFACE;
    if (IDirectDraw7_CreateSurface(draw, &desc, &primary, NULL)) return 3;
    desc.dwFlags = DDSD_CAPS | DDSD_WIDTH | DDSD_HEIGHT;
    desc.dwWidth = 64;
    desc.dwHeight = 32;
    desc.ddsCaps.dwCaps = DDSCAPS_OFFSCREENPLAIN | DDSCAPS_SYSTEMMEMORY;
    if (IDirectDraw7_CreateSurface(draw, &desc, &picture, NULL)) return 7;
    while (PeekMessageW(&message, NULL, 0, 0, PM_REMOVE)) DispatchMessageW(&message);
    for (start = GetTickCount(); GetTickCount() - start < 300; ++frames)
    {
        fill.dwFillColor = (GetTickCount() - start) / 50 * 0x010101;
        if (show(primary, picture, &fill)) return 4;
        if (argc == 1) PeekMessageW(&message, NULL, 0, 0, PM_REMOVE);
        else Sleep(0);
    }
    QueryPerformanceFrequency(&unit);
    for (int i = 0; i < 5; ++i)
    {
        if (show(primary, picture, &fill)) return 5;
        Sleep(40);
        QueryPerformanceCounter(&before);
        if (argc == 1) PeekMessageW(&message, NULL, 0, 0, PM_REMOVE);
        else Sleep(0);
        QueryPerformanceCounter(&after);
        late = min(late, (after.QuadPart - before.QuadPart) * 1000000 / unit.QuadPart);
    }
    if (!SetTimer(window, 1, 600000, NULL)) return 8;
    start = GetTickCount();
    for (unsigned i = 0; i < 8; ++i)
    {
        while (PeekMessageW(&message, NULL, 0, 0, PM_REMOVE)) DispatchMessageW(&message);
        GetForegroundWindow();
    }
    printf("%lu %lu %lu\n", frames, (DWORD)late, GetTickCount() - start);
    KillTimer(window, 1);
    fflush(stdout);
    if (argc == 1)
    {
        STARTUPINFOA startup = {sizeof(startup)};
        PROCESS_INFORMATION process;
        char line[MAX_PATH + 8];
        sprintf(line, "\"%s\" child", argv[0]);
        if (!CreateProcessA(NULL, line, NULL, NULL, TRUE, 0, NULL, NULL, &startup, &process)) return 6;
        WaitForSingleObject(process.hProcess, INFINITE);
        GetExitCodeProcess(process.hProcess, &code);
    }
    return code;
}
