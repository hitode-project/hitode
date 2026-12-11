/* The Direct3D 8 probe: a windowed COPY_VSYNC device clears its back buffer
 * green, CopyRects uploads a red image surface into it, an FVF quad draws
 * blue, and the frame is presented. Between them a state block restores
 * D3DRS_ZBIAS, and a vertex shader handle binds and reads back. It prints
 * each result and exits with 0 only when every call succeeded.
 * Build: i686-w64-mingw32-gcc -O1 -o d3d8.exe d3d8.c -ld3d8 -luser32 */
#define COBJMACROS
#include <windows.h>
#include <d3d8.h>
#include <stdio.h>

#define WIDTH 64
#define HEIGHT 32

struct vertex
{
    float x, y, z, rhw;
    DWORD color;
};

static HRESULT upload(IDirect3DDevice8 *device, IDirect3DSurface8 *back)
{
    IDirect3DSurface8 *image;
    D3DLOCKED_RECT locked;
    POINT point = {8, 8};
    HRESULT result;
    int x, y;

    result = IDirect3DDevice8_CreateImageSurface(device, 16, 16, D3DFMT_X8R8G8B8, &image);
    if (FAILED(result)) return result;
    result = IDirect3DSurface8_LockRect(image, &locked, NULL, 0);
    if (SUCCEEDED(result))
    {
        for (y = 0; y < 16; y++)
            for (x = 0; x < 16; x++)
                ((DWORD *)((BYTE *)locked.pBits + y * locked.Pitch))[x] = 0xffff0000;
        IDirect3DSurface8_UnlockRect(image);
        result = IDirect3DDevice8_CopyRects(device, image, NULL, 0, back, &point);
    }
    IDirect3DSurface8_Release(image);
    return result;
}

static DWORD zbias(IDirect3DDevice8 *device)
{
    DWORD block, value = 0xdead;
    if (FAILED(IDirect3DDevice8_SetRenderState(device, D3DRS_ZBIAS, 3)) ||
        FAILED(IDirect3DDevice8_CreateStateBlock(device, D3DSBT_ALL, &block)))
        return value;
    IDirect3DDevice8_SetRenderState(device, D3DRS_ZBIAS, 0);
    IDirect3DDevice8_ApplyStateBlock(device, block);
    IDirect3DDevice8_GetRenderState(device, D3DRS_ZBIAS, &value);
    IDirect3DDevice8_DeleteStateBlock(device, block);
    IDirect3DDevice8_SetRenderState(device, D3DRS_ZBIAS, 0);
    return value;
}

static int shader(IDirect3DDevice8 *device)
{
    DWORD declaration[] = {
        D3DVSD_STREAM(0), D3DVSD_REG(D3DVSDE_POSITION, D3DVSDT_FLOAT4),
        D3DVSD_REG(D3DVSDE_DIFFUSE, D3DVSDT_D3DCOLOR), D3DVSD_END(),
    };
    DWORD handle, bound = 0;
    if (FAILED(IDirect3DDevice8_CreateVertexShader(device, declaration, NULL, &handle, 0)) ||
        FAILED(IDirect3DDevice8_SetVertexShader(device, handle)) ||
        FAILED(IDirect3DDevice8_GetVertexShader(device, &bound)) || bound != handle)
        return 0;
    IDirect3DDevice8_SetVertexShader(device, D3DFVF_XYZRHW | D3DFVF_DIFFUSE);
    IDirect3DDevice8_GetVertexShader(device, &bound);
    return SUCCEEDED(IDirect3DDevice8_DeleteVertexShader(device, handle)) &&
           bound == (D3DFVF_XYZRHW | D3DFVF_DIFFUSE);
}

int main(void)
{
    struct vertex quad[] = {
        {40, 8, 0, 1, 0xff0000ff},
        {56, 8, 0, 1, 0xff0000ff},
        {40, 24, 0, 1, 0xff0000ff},
        {56, 24, 0, 1, 0xff0000ff},
    };
    D3DPRESENT_PARAMETERS params = {0};
    IDirect3DSurface8 *back;
    IDirect3DDevice8 *device;
    IDirect3D8 *d3d;
    HRESULT created, cleared, copied = E_FAIL, drawn = E_FAIL, presented;
    DWORD bias;
    int handles;
    HWND window;

    if (!(d3d = Direct3DCreate8(D3D_SDK_VERSION))) return 2;
    window = CreateWindowExW(0, L"static", L"probe", WS_POPUP | WS_VISIBLE, 0, 0, WIDTH, HEIGHT,
                             NULL, NULL, NULL, NULL);
    params.Windowed = TRUE;
    params.SwapEffect = D3DSWAPEFFECT_COPY_VSYNC;
    params.BackBufferWidth = WIDTH;
    params.BackBufferHeight = HEIGHT;
    params.BackBufferFormat = D3DFMT_X8R8G8B8;
    params.hDeviceWindow = window;
    created = IDirect3D8_CreateDevice(d3d, D3DADAPTER_DEFAULT, D3DDEVTYPE_HAL, window,
                                      D3DCREATE_SOFTWARE_VERTEXPROCESSING, &params, &device);
    if (FAILED(created))
    {
        printf("created=%#lx\n", created);
        return 3;
    }
    cleared = IDirect3DDevice8_Clear(device, 0, NULL, D3DCLEAR_TARGET, 0xff00ff00, 1.0f, 0);
    if (SUCCEEDED(IDirect3DDevice8_GetBackBuffer(device, 0, D3DBACKBUFFER_TYPE_MONO, &back)))
    {
        copied = upload(device, back);
        IDirect3DSurface8_Release(back);
    }
    bias = zbias(device);
    handles = shader(device);
    IDirect3DDevice8_SetRenderState(device, D3DRS_LIGHTING, FALSE);
    if (SUCCEEDED(IDirect3DDevice8_BeginScene(device)))
    {
        drawn = IDirect3DDevice8_DrawPrimitiveUP(device, D3DPT_TRIANGLESTRIP, 2, quad,
                                                 sizeof(*quad));
        IDirect3DDevice8_EndScene(device);
    }
    presented = IDirect3DDevice8_Present(device, NULL, NULL, NULL, NULL);

    IDirect3DDevice8_Release(device);
    IDirect3D8_Release(d3d);
    DestroyWindow(window);

    printf("cleared=%#lx copied=%#lx zbias=%lu handles=%d drawn=%#lx presented=%#lx\n", cleared,
           copied, bias, handles, drawn, presented);
    fflush(stdout);
    return !(cleared == D3D_OK && copied == D3D_OK && bias == 3 && handles && drawn == D3D_OK &&
             presented == D3D_OK);
}
