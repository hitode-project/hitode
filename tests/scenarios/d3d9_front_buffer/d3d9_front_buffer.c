/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 d3d9_front_buffer.c -o d3d9_front_buffer.exe -ld3d9 */
/* Both readers see only submitted frames. The unused X byte of a draw
 * must read back opaque even if its diffuse alpha was fractional. */
#define COBJMACROS
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d9.h>

static int front(IDirect3DDevice9 *d, IDirect3DSwapChain9 *chain, IDirect3DSurface9 *read,
                 DWORD left, DWORD right) {
    D3DLOCKED_RECT lock;
    HRESULT hr = chain ? IDirect3DSwapChain9_GetFrontBufferData(chain, read)
                       : IDirect3DDevice9_GetFrontBufferData(d, 0, read);
    if (FAILED(hr) || FAILED(IDirect3DSurface9_LockRect(read, &lock, NULL, D3DLOCK_READONLY))) return 0;
    const DWORD *row = (const DWORD *)lock.pBits;
    int matches = row[0] == left && row[319] == left && row[320] == right && row[639] == right;
    return SUCCEEDED(IDirect3DSurface9_UnlockRect(read)) && matches;
}

int main(void) {
    HWND window = CreateWindowA("STATIC", "front buffer", WS_POPUP, 0, 0, 640, 480, NULL, NULL,
                                GetModuleHandleA(NULL), NULL);
    IDirect3D9 *factory = Direct3DCreate9(D3D_SDK_VERSION);
    IDirect3DDevice9 *d = NULL;
    const struct { D3DSWAPEFFECT effect; D3DFORMAT format; } cases[] = {
        {D3DSWAPEFFECT_DISCARD, D3DFMT_X8R8G8B8},
        {D3DSWAPEFFECT_FLIP, D3DFMT_X8R8G8B8},
        {D3DSWAPEFFECT_COPY, D3DFMT_X8R8G8B8},
        {D3DSWAPEFFECT_DISCARD, D3DFMT_A8R8G8B8},
    };
    const DWORD green = 0xff00bb00, blue = 0xff0000cc;
    const RECT right = {320, 0, 640, 480};
    if (!window || !factory) return 1;
    for (unsigned i = 0; i < sizeof(cases) / sizeof(cases[0]); ++i) {
        const DWORD red = cases[i].format == D3DFMT_X8R8G8B8 ? 0xffaa0000 : 0x40aa0000;
        IDirect3DSwapChain9 *chain = NULL;
        IDirect3DSurface9 *read = NULL;
        D3DPRESENT_PARAMETERS p = {0};
        p.BackBufferWidth = 640;
        p.BackBufferHeight = 480;
        p.BackBufferFormat = cases[i].format;
        p.BackBufferCount = 1;
        p.SwapEffect = cases[i].effect;
        p.Windowed = TRUE;
        p.hDeviceWindow = window;
        p.PresentationInterval = D3DPRESENT_INTERVAL_IMMEDIATE;
        if (d ? FAILED(IDirect3DDevice9_Reset(d, &p))
              : FAILED(IDirect3D9_CreateDevice(factory, 0, D3DDEVTYPE_HAL, window,
                        D3DCREATE_SOFTWARE_VERTEXPROCESSING | D3DCREATE_FPU_PRESERVE, &p, &d))) return 2;
        if (FAILED(IDirect3DDevice9_GetSwapChain(d, 0, &chain)) ||
            FAILED(IDirect3DDevice9_CreateOffscreenPlainSurface(d, 640, 480, D3DFMT_A8R8G8B8,
                                                               D3DPOOL_SYSTEMMEM, &read, NULL))) return 3;
        const struct { float x, y, z, w; DWORD color; } quad[] = {
            {-1, -1, 0, 1, 0x40aa0000}, {641, -1, 0, 1, 0x40aa0000},
            {-1, 481, 0, 1, 0x40aa0000}, {641, 481, 0, 1, 0x40aa0000},
        };
        if (FAILED(IDirect3DDevice9_SetFVF(d, D3DFVF_XYZRHW | D3DFVF_DIFFUSE)) ||
            FAILED(IDirect3DDevice9_SetRenderState(d, D3DRS_CULLMODE, D3DCULL_NONE)) ||
            FAILED(IDirect3DDevice9_BeginScene(d)) ||
            FAILED(IDirect3DDevice9_DrawPrimitiveUP(d, D3DPT_TRIANGLESTRIP, 2, quad, sizeof(*quad))) ||
            FAILED(IDirect3DDevice9_EndScene(d)) ||
            FAILED(IDirect3DDevice9_Present(d, NULL, NULL, NULL, NULL)) ||
            FAILED(IDirect3DDevice9_Clear(d, 0, NULL, D3DCLEAR_TARGET, green, 1, 0)) ||
            !front(d, NULL, read, red, red) || !front(d, chain, read, red, red) ||
            FAILED(IDirect3DDevice9_Present(d, NULL, &right, NULL, NULL)) ||
            !front(d, chain, read, red, green)) return 10 + i;
        /* A full frame supersedes the previous composition. */
        if (FAILED(IDirect3DDevice9_Clear(d, 0, NULL, D3DCLEAR_TARGET, blue, 1, 0)) ||
            FAILED(IDirect3DDevice9_Present(d, NULL, NULL, NULL, NULL)) ||
            FAILED(IDirect3DDevice9_Clear(d, 0, NULL, D3DCLEAR_TARGET, green, 1, 0)) ||
            FAILED(IDirect3DDevice9_Present(d, &right, &right, NULL, NULL)) ||
            !front(d, NULL, read, blue, green)) return 20 + i;
        IDirect3DSurface9_Release(read);
        IDirect3DSwapChain9_Release(chain);
    }
    IDirect3DDevice9_Release(d);
    IDirect3D9_Release(factory);
    return 0;
}
