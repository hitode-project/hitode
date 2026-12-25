/* Draws whole frames for 300 ms with only a yield between them. The picture
 * changes every 50 ms.
 * Build: i686-w64-mingw32-gcc -O1 -o unpaced_frames.exe unpaced_frames.c -lgdi32 -lddraw -ldxguid */
#include <windows.h>
#include <ddraw.h>
#include <stdio.h>

int main(void)
{
    HWND window = CreateWindowW(L"static", L"frames", WS_POPUP | WS_VISIBLE, 0, 0, 64, 32, 0, 0, 0, 0);
    DDSURFACEDESC2 desc = {sizeof(desc)};
    DDBLTFX fill = {sizeof(fill)};
    IDirectDraw7 *draw;
    IDirectDrawSurface7 *primary;
    DWORD start, frames = 0;
    MSG message;

    if (DirectDrawCreateEx(NULL, (void **)&draw, &IID_IDirectDraw7, NULL)) return 1;
    if (IDirectDraw7_SetCooperativeLevel(draw, window, DDSCL_NORMAL)) return 2;
    desc.dwFlags = DDSD_CAPS;
    desc.ddsCaps.dwCaps = DDSCAPS_PRIMARYSURFACE;
    if (IDirectDraw7_CreateSurface(draw, &desc, &primary, NULL)) return 3;
    while (PeekMessageW(&message, NULL, 0, 0, PM_REMOVE)) DispatchMessageW(&message);
    for (start = GetTickCount(); GetTickCount() - start < 300; ++frames)
    {
        fill.dwFillColor = (GetTickCount() - start) / 50 * 0x010101;
        if (IDirectDrawSurface7_Blt(primary, NULL, NULL, NULL, DDBLT_COLORFILL | DDBLT_WAIT, &fill)) return 4;
        PeekMessageW(&message, NULL, 0, 0, PM_NOREMOVE);
        Sleep(0);
    }
    printf("frames=%lu\n", frames);
    return 0;
}
