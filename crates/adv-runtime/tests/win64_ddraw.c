/* Legacy DirectDraw needs a cooperative level even for offscreen surfaces. */
#define COBJMACROS
#include <windows.h>
#include <ddraw.h>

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
    if (IDirectDraw_CreateSurface(dd, &desc, &surface, NULL) != DDERR_NOCOOPERATIVELEVELSET)
        return 10;
    if (IDirectDraw_SetCooperativeLevel(dd, NULL, DDSCL_NORMAL)) return 11;
    if (IDirectDraw_CreateSurface(dd, &desc, &surface, 0) || !surface) {
        return 3;
    }
    ZeroMemory(&desc, sizeof(desc));
    desc.dwSize = sizeof(desc);
    if (IDirectDrawSurface_Lock(surface, &src_rect, &desc, DDLOCK_WAIT, 0) || !desc.lpSurface) {
        return 4;
    }
    ((DWORD *)desc.lpSurface)[0] = 0xff39a572;
    if (IDirectDrawSurface_Unlock(surface, desc.lpSurface)) return 12;
    HDC dc = (HDC)(UINT_PTR)-1;
    if (IDirectDrawSurface_GetDC(surface, &dc) || !dc || (UINT_PTR)dc >> 32) return 14;
    HDC other;
    if (IDirectDrawSurface_GetDC(surface, &other) != DDERR_DCALREADYCREATED) return 18;
    if (IDirectDrawSurface_Lock(surface, NULL, &desc, DDLOCK_WAIT, 0) != DDERR_SURFACEBUSY) return 19;
    offscreen(&desc, 9, 7);
    if (IDirectDraw_CreateSurface(dd, &desc, &dest, 0) || !dest) return 5;
    if (IDirectDrawSurface_ReleaseDC(dest, dc) != DDERR_INVALIDPARAMS) return 20;
    if (GetPixel(dc, 3, 2) != RGB(0x39, 0xa5, 0x72)) return 15;
    if (SetPixel(dc, 3, 2, RGB(0x78, 0x12, 0xef)) == CLR_INVALID) return 16;
    if (IDirectDrawSurface_ReleaseDC(surface, dc) || GetObjectType(dc)) return 17;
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
    if ((((DWORD *)((BYTE *)desc.lpSurface + 4 * desc.lPitch))[5] & 0x00ffffff) != 0x007812ef) {
        return 8;
    }
    if (IDirectDrawSurface_Unlock(dest, desc.lpSurface)) return 13;
    /* The last owner can drop a surface without returning its DC. */
    if (IDirectDrawSurface_GetDC(dest, &other)) return 21;
    if (SetPixel(other, 1, 1, RGB(99, 21, 2)) == CLR_INVALID) return 22;
    if (IDirectDrawSurface_Release(dest)) return 23;
    offscreen(&desc, 9, 7);
    if (IDirectDraw_CreateSurface(dd, &desc, &dest, 0)) return 24;
    if (IDirectDrawSurface_GetDC(dest, &dc) || GetObjectType(other)) return 25;
    if (SetPixel(dc, 1, 1, RGB(7, 17, 27)) == CLR_INVALID) return 26;
    if (IDirectDrawSurface_ReleaseDC(dest, dc)) return 27;
    if (IDirectDrawSurface_Lock(dest, NULL, &desc, DDLOCK_WAIT, 0)) return 28;
    if ((((DWORD *)((BYTE *)desc.lpSurface + desc.lPitch))[1] & 0xffffff) != 0x07111b) return 29;
    if (IDirectDrawSurface_Unlock(dest, desc.lpSurface)) return 30;
    IDirectDrawSurface_Release(dest);
    IDirectDrawSurface_Release(surface);
    IDirectDraw_Release(dd);
    file = CreateFileA("wine64-ddraw.txt", GENERIC_WRITE, 0, 0, CREATE_ALWAYS,
                       FILE_ATTRIBUTE_NORMAL, 0);
    if (file != INVALID_HANDLE_VALUE) {
        WriteFile(file, "dd", 2, &written, 0);
        CloseHandle(file);
    }
    return written == 2 ? 0 : 1;
}
