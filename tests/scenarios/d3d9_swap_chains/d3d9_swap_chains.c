/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 d3d9_swap_chains.c -o d3d9_swap_chains.exe -ld3d9 */
/* A second window shows its own swap chain. The results are those of Windows 11. */
#define COBJMACROS
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <initguid.h>
#include <d3d9.h>

#define CHECK(code, condition) do { if (!(condition)) return (code); } while (0)

static IDirect3DDevice9 *device;

static int shows(IDirect3DSwapChain9 *chain, unsigned width, unsigned height, DWORD first, DWORD last) {
    IDirect3DSurface9 *read = NULL;
    D3DLOCKED_RECT lock;
    int matches;
    if (FAILED(IDirect3DDevice9_CreateOffscreenPlainSurface(device, width, height, D3DFMT_A8R8G8B8,
                                                            D3DPOOL_SYSTEMMEM, &read, NULL)))
        return 0;
    matches = SUCCEEDED(IDirect3DSwapChain9_GetFrontBufferData(chain, read)) &&
              SUCCEEDED(IDirect3DSurface9_LockRect(read, &lock, NULL, D3DLOCK_READONLY));
    if (matches) {
        const DWORD *row = (const DWORD *)((const BYTE *)lock.pBits + (height - 1) * lock.Pitch);
        matches = *(const DWORD *)lock.pBits == first && row[width - 1] == last;
        IDirect3DSurface9_UnlockRect(read);
    }
    IDirect3DSurface9_Release(read);
    return matches;
}

static HRESULT fill(IDirect3DSurface9 *target, const D3DRECT *rect, DWORD color) {
    HRESULT hr = IDirect3DDevice9_SetRenderTarget(device, 0, target);
    return FAILED(hr) ? hr : IDirect3DDevice9_Clear(device, rect ? 1 : 0, rect, D3DCLEAR_TARGET, color, 1, 0);
}

static D3DPRESENT_PARAMETERS parameters(HWND window, D3DSWAPEFFECT effect) {
    D3DPRESENT_PARAMETERS p = {0};
    p.SwapEffect = effect;
    p.Windowed = TRUE;
    p.hDeviceWindow = window;
    p.PresentationInterval = D3DPRESENT_INTERVAL_IMMEDIATE;
    return p;
}

int main(void) {
    static const D3DSWAPEFFECT effects[] = {D3DSWAPEFFECT_DISCARD, D3DSWAPEFFECT_COPY, D3DSWAPEFFECT_FLIP};
    static const D3DRECT corner = {0, 0, 8, 8};
    HINSTANCE module = GetModuleHandleA(NULL);
    HWND main_window = CreateWindowA("STATIC", "main", WS_POPUP, 0, 0, 320, 240, NULL, NULL, module, NULL);
    HWND window = CreateWindowA("STATIC", "second", WS_POPUP, 0, 0, 200, 100, NULL, NULL, module, NULL);
    HWND empty = CreateWindowA("STATIC", "empty", WS_POPUP, 0, 0, 0, 0, NULL, NULL, module, NULL);
    IDirect3D9 *factory = Direct3DCreate9(D3D_SDK_VERSION);
    D3DPRESENT_PARAMETERS main_parameters = parameters(main_window, D3DSWAPEFFECT_DISCARD), p;
    IDirect3DSwapChain9 *implicit = NULL, *chain = NULL, *container = NULL;
    IDirect3DSurface9 *main_back = NULL, *back = NULL;

    CHECK(1, main_window && window && empty && factory);
    CHECK(2, SUCCEEDED(IDirect3D9_CreateDevice(factory, 0, D3DDEVTYPE_HAL, main_window,
        D3DCREATE_SOFTWARE_VERTEXPROCESSING | D3DCREATE_FPU_PRESERVE, &main_parameters, &device)));
    CHECK(3, SUCCEEDED(IDirect3DDevice9_GetSwapChain(device, 0, &implicit)));

    p = parameters(empty, D3DSWAPEFFECT_COPY);
    CHECK(10, IDirect3DDevice9_CreateAdditionalSwapChain(device, &p, &chain) == E_INVALIDARG);
    p = parameters((HWND)0xdead, D3DSWAPEFFECT_COPY);
    CHECK(11, IDirect3DDevice9_CreateAdditionalSwapChain(device, &p, &chain) == D3DERR_INVALIDCALL);
    p = parameters(window, D3DSWAPEFFECT_COPY);
    p.Windowed = FALSE;
    CHECK(12, IDirect3DDevice9_CreateAdditionalSwapChain(device, &p, &chain) == D3DERR_INVALIDCALL);

    for (unsigned i = 0; i < sizeof(effects) / sizeof(effects[0]); ++i) {
        int code = 20 + 20 * (int)i;
        p = parameters(window, effects[i]);
        p.Flags = D3DPRESENTFLAG_VIDEO;
        CHECK(code, SUCCEEDED(IDirect3DDevice9_CreateAdditionalSwapChain(device, &p, &chain)));
        CHECK(code + 1, p.BackBufferWidth == 200 && p.BackBufferHeight == 100 &&
                        p.BackBufferFormat == D3DFMT_X8R8G8B8 && p.BackBufferCount == 1);
        CHECK(code + 2, IDirect3DDevice9_GetNumberOfSwapChains(device) == 1);
        CHECK(code + 3, SUCCEEDED(IDirect3DSwapChain9_GetBackBuffer(chain, 0, D3DBACKBUFFER_TYPE_MONO, &back)));
        CHECK(code + 4, SUCCEEDED(IDirect3DSurface9_GetContainer(back, &IID_IDirect3DSwapChain9, (void **)&container)) &&
                        container == chain);
        IDirect3DSwapChain9_Release(container);
        CHECK(code + 5, SUCCEEDED(IDirect3DDevice9_GetBackBuffer(device, 0, 0, D3DBACKBUFFER_TYPE_MONO, &main_back)));

        /* Both windows draw in one frame, and each shows only its own drawing. */
        for (DWORD n = 0; n < 4; ++n) {
            DWORD color = 0xff000040 + n * 0x10, second = 0xff400000 + (n << 20);
            CHECK(code + 6, SUCCEEDED(fill(main_back, NULL, color)) && SUCCEEDED(fill(back, NULL, second)));
            CHECK(code + 7, SUCCEEDED(IDirect3DSwapChain9_Present(chain, NULL, NULL, NULL, NULL, 0)));
            CHECK(code + 8, SUCCEEDED(fill(main_back, &corner, 0xff00ff00)));
            CHECK(code + 9, SUCCEEDED(IDirect3DDevice9_Present(device, NULL, NULL, NULL, NULL)));
            CHECK(code + 10, shows(chain, 200, 100, second, second));
            CHECK(code + 11, shows(implicit, 320, 240, 0xff00ff00, color));
        }

        CHECK(code + 12, SUCCEEDED(IDirect3DDevice9_BeginScene(device)) &&
                         SUCCEEDED(IDirect3DSwapChain9_Present(chain, NULL, NULL, NULL, NULL, 0)) &&
                         SUCCEEDED(IDirect3DDevice9_EndScene(device)));
        for (DWORD flags = 1; flags <= 0x10; flags <<= 1) {
            HRESULT expected = flags == 4 || flags == 8 ? D3DERR_INVALIDCALL : D3D_OK;
            HRESULT hr;
            do hr = IDirect3DSwapChain9_Present(chain, NULL, NULL, NULL, NULL, flags);
            while (hr == D3DERR_WASSTILLDRAWING);
            CHECK(code + 13, hr == expected);
        }
        IDirect3DSurface9_Release(main_back);
        CHECK(code + 14, IDirect3DDevice9_Reset(device, &main_parameters) == D3DERR_INVALIDCALL);

        /* The back buffer outlives its chain. */
        CHECK(code + 15, IDirect3DSwapChain9_Release(chain) == 0);
        CHECK(code + 16, SUCCEEDED(IDirect3DDevice9_ColorFill(device, back, NULL, 0xff123456)));
        CHECK(code + 17, IDirect3DSurface9_Release(back) == 0);
        IDirect3DSwapChain9_Release(implicit);
        CHECK(code + 18, SUCCEEDED(IDirect3DDevice9_Reset(device, &main_parameters)));
        CHECK(code + 19, SUCCEEDED(IDirect3DDevice9_GetSwapChain(device, 0, &implicit)));
    }
    IDirect3DSwapChain9_Release(implicit);
    IDirect3DDevice9_Release(device);
    IDirect3D9_Release(factory);
    return 0;
}
