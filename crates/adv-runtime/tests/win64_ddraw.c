/* Win64 Wine DirectDraw probe. Build:
 *   win64_ddraw.exe
 * Copies a colored offscreen pixel before writing wine64-ddraw.txt. The PE is hashed;
 * its Windows exit is not frozen until those exact bytes run once on native
 * Windows x64.
 */
#define COBJMACROS
#include <windows.h>
#include <ddraw.h>
#include <stddef.h>

_Static_assert(sizeof(DDSURFACEDESC) == 120 && sizeof(DDSURFACEDESC2) == 136, "x64 descriptor sizes");
_Static_assert(offsetof(DDSURFACEDESC, lpSurface) == 40 && offsetof(DDSURFACEDESC, ddpfPixelFormat) == 80, "x64 descriptor fields");

static void offscreen(DDSURFACEDESC *desc, DWORD w, DWORD h) {
    ZeroMemory(desc, sizeof(*desc));
    desc->dwSize = sizeof(*desc);
    desc->dwFlags = DDSD_CAPS | DDSD_WIDTH | DDSD_HEIGHT | DDSD_PIXELFORMAT;
    desc->dwWidth = w;
    desc->dwHeight = h;
    desc->ddsCaps.dwCaps = DDSCAPS_OFFSCREENPLAIN | DDSCAPS_SYSTEMMEMORY;
    desc->ddpfPixelFormat.dwSize = sizeof(desc->ddpfPixelFormat);
    desc->ddpfPixelFormat.dwFlags = DDPF_RGB;
    desc->ddpfPixelFormat.dwRGBBitCount = 32;
    desc->ddpfPixelFormat.dwRBitMask = 0x00ff0000;
    desc->ddpfPixelFormat.dwGBitMask = 0x0000ff00;
    desc->ddpfPixelFormat.dwBBitMask = 0x000000ff;
}

int main(void) {
    IDirectDraw *dd = 0;
    IDirectDrawSurface *surface = 0, *dest = 0;
    RECT src_rect = {3, 2, 4, 3}, dst_rect = {5, 4, 6, 5};
    DDSURFACEDESC desc;
    HANDLE file;
    DWORD written = 0;
    if (DirectDrawCreate(0, &dd, 0) || !dd) {
        return 2;
    }
    offscreen(&desc, 64, 64);
    if (IDirectDraw_CreateSurface(dd, &desc, &surface, 0) || !surface) {
        return 3;
    }
    ZeroMemory(&desc, sizeof(desc));
    desc.dwSize = sizeof(desc);
    if (IDirectDrawSurface_Lock(surface, &src_rect, &desc, DDLOCK_WAIT, 0) || !desc.lpSurface) {
        return 4;
    }
    ((DWORD *)desc.lpSurface)[0] = 0xff39a572;
    IDirectDrawSurface_Unlock(surface, desc.lpSurface);
    offscreen(&desc, 9, 7);
    if (IDirectDraw_CreateSurface(dd, &desc, &dest, 0) || !dest) {
        return 5;
    }
    ZeroMemory(&desc, sizeof(desc));
    desc.dwSize = sizeof(desc);
    if (IDirectDrawSurface_GetSurfaceDesc(dest, &desc) || desc.dwWidth != 9 ||
        desc.dwHeight != 7 || desc.lpSurface) {
        return 9;
    }
    if (IDirectDrawSurface_Blt(dest, &dst_rect, surface, &src_rect, DDBLT_WAIT, 0)) {
        return 6;
    }
    ZeroMemory(&desc, sizeof(desc));
    desc.dwSize = sizeof(desc);
    if (IDirectDrawSurface_Lock(dest, 0, &desc, DDLOCK_WAIT, 0) || !desc.lpSurface) {
        return 7;
    }
    if ((((DWORD *)((BYTE *)desc.lpSurface + 4 * desc.lPitch))[5] & 0x00ffffff) != 0x0039a572) {
        return 8;
    }
    IDirectDrawSurface_Unlock(dest, desc.lpSurface);
    file = CreateFileA("wine64-ddraw.txt", GENERIC_WRITE, 0, 0, CREATE_ALWAYS,
                       FILE_ATTRIBUTE_NORMAL, 0);
    if (file != INVALID_HANDLE_VALUE) {
        WriteFile(file, "dd", 2, &written, 0);
        CloseHandle(file);
    }
    return written == 2 ? 0 : 1;
}
