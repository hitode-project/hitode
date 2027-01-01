/* A PE32+ DXGI surface lent to Wine GDI, including an interrupted GetDC. */
#define COBJMACROS
#include <windows.h>
#include <d3d11.h>

static void *compatible;

static LONG CALLBACK leave_gdi(EXCEPTION_POINTERS *fault)
{
    if (fault->ExceptionRecord->ExceptionCode == STATUS_GUARD_PAGE_VIOLATION &&
        fault->ExceptionRecord->ExceptionAddress == compatible)
        TerminateThread(GetCurrentThread(), 42);
    return EXCEPTION_CONTINUE_SEARCH;
}

static DWORD WINAPI interrupted(void *arg)
{
    IDXGISurface1 *surface = arg;
    HDC dc;
    DWORD previous;
    /* Stop on the first instruction of the guest call, after the loan began. */
    if (!VirtualProtect(compatible, 1, PAGE_EXECUTE_READ | PAGE_GUARD, &previous)) return 1;
    IDXGISurface1_GetDC(surface, TRUE, &dc);
    return 2;
}

int main(void)
{
    ID3D11Device *device;
    ID3D11DeviceContext *context;
    ID3D11Texture2D *texture, *staging;
    IDXGISurface1 *surface;
    D3D_FEATURE_LEVEL level = D3D_FEATURE_LEVEL_11_0;
    D3D11_TEXTURE2D_DESC desc = {
        .Width = 8, .Height = 8, .MipLevels = 1, .ArraySize = 1,
        .Format = DXGI_FORMAT_B8G8R8A8_UNORM, .SampleDesc = {1, 0},
        .BindFlags = D3D11_BIND_RENDER_TARGET, .MiscFlags = D3D11_RESOURCE_MISC_GDI_COMPATIBLE,
    };
    if (FAILED(D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, 0, &level, 1,
                                 D3D11_SDK_VERSION, &device, NULL, &context))) return 1;
    if (FAILED(ID3D11Device_CreateTexture2D(device, &desc, NULL, &texture))) return 2;
    if (FAILED(ID3D11Texture2D_QueryInterface(texture, &IID_IDXGISurface1, (void **)&surface))) return 3;

    compatible = (void *)GetProcAddress(GetModuleHandleW(L"gdi32.dll"), "CreateCompatibleDC");
    void *handler = AddVectoredExceptionHandler(1, leave_gdi);
    if (!compatible || !handler) return 4;
    HANDLE worker = CreateThread(NULL, 0, interrupted, surface, 0, NULL);
    DWORD code;
    if (!worker || WaitForSingleObject(worker, 10000) != WAIT_OBJECT_0) return 5;
    if (!GetExitCodeThread(worker, &code) || code != 42) return 6;
    CloseHandle(worker);
    RemoveVectoredExceptionHandler(handler);

    HDC dc = (HDC)(UINT_PTR)-1;
    if (FAILED(IDXGISurface1_GetDC(surface, TRUE, &dc)) || !dc || (UINT_PTR)dc >> 32) return 7;
    if (SetPixel(dc, 6, 3, RGB(123, 45, 67)) != RGB(123, 45, 67)) return 8;
    if (FAILED(IDXGISurface1_ReleaseDC(surface, NULL)) || GetObjectType(dc)) return 9;
    if (FAILED(IDXGISurface1_GetDC(surface, FALSE, &dc))) return 10;
    if (GetPixel(dc, 6, 3) != RGB(123, 45, 67)) return 11;
    if (FAILED(IDXGISurface1_ReleaseDC(surface, NULL))) return 12;

    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    desc.BindFlags = desc.MiscFlags = 0;
    if (FAILED(ID3D11Device_CreateTexture2D(device, &desc, NULL, &staging))) return 13;
    ID3D11DeviceContext_CopyResource(context, (ID3D11Resource *)staging, (ID3D11Resource *)texture);
    D3D11_MAPPED_SUBRESOURCE locked;
    if (FAILED(ID3D11DeviceContext_Map(context, (ID3D11Resource *)staging, 0,
                                       D3D11_MAP_READ, 0, &locked))) return 14;
    if ((((DWORD *)((BYTE *)locked.pData + 3 * locked.RowPitch))[6] & 0xffffff) != 0x7b2d43) return 15;
    ID3D11DeviceContext_Unmap(context, (ID3D11Resource *)staging, 0);
    ID3D11Texture2D_Release(staging);
    IDXGISurface1_Release(surface);
    if (ID3D11Texture2D_Release(texture)) return 16;
    ID3D11DeviceContext_Release(context);
    ID3D11Device_Release(device);
    return 0;
}
