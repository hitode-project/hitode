/* Authored Direct3D 9 fx_2_0 effect compiler probe: calls D3DXCreateEffect on
 * an ASCII HLSL effect using sampler_state initializers (Texture parameter
 * reference + filter/address states) and a technique pass with compiled
 * vertex/pixel shaders and numeric render states, then draws a textured quad
 * and presents it.
 * Build: i686-w64-mingw32-gcc -O1 -Wall -o d3d9_fx20.exe d3d9_fx20.c -ld3d9 -luser32 */
#define COBJMACROS
#include <windows.h>
#include <d3d9.h>
#include <stdio.h>
#include <string.h>

#define WIDTH 64
#define HEIGHT 64

typedef const char *D3DXHANDLE;

typedef struct ID3DXBuffer ID3DXBuffer;
typedef struct ID3DXBufferVtbl {
    HRESULT (WINAPI *QueryInterface)(ID3DXBuffer *, REFIID, void **);
    ULONG (WINAPI *AddRef)(ID3DXBuffer *);
    ULONG (WINAPI *Release)(ID3DXBuffer *);
    void *(WINAPI *GetBufferPointer)(ID3DXBuffer *);
    DWORD (WINAPI *GetBufferSize)(ID3DXBuffer *);
} ID3DXBufferVtbl;
struct ID3DXBuffer { const ID3DXBufferVtbl *lpVtbl; };

typedef struct ID3DXEffect ID3DXEffect;
typedef struct ID3DXEffectVtbl {
    void *base[68];
} ID3DXEffectVtbl;
struct ID3DXEffect { const ID3DXEffectVtbl *lpVtbl; };

typedef HRESULT (WINAPI *PFN_D3DXCreateEffect)(
    IDirect3DDevice9 *device, const void *src, UINT len,
    const void *defines, void *include, DWORD flags, void *pool,
    ID3DXEffect **effect, ID3DXBuffer **errors);

typedef ULONG (WINAPI *PFN_Release)(void *);
typedef D3DXHANDLE (WINAPI *PFN_GetTechnique)(ID3DXEffect *, UINT);
typedef HRESULT (WINAPI *PFN_SetVector)(ID3DXEffect *, D3DXHANDLE, const float *);
typedef HRESULT (WINAPI *PFN_SetTexture)(ID3DXEffect *, D3DXHANDLE, IDirect3DBaseTexture9 *);
typedef HRESULT (WINAPI *PFN_SetTechnique)(ID3DXEffect *, D3DXHANDLE);
typedef HRESULT (WINAPI *PFN_Begin)(ID3DXEffect *, UINT *, DWORD);
typedef HRESULT (WINAPI *PFN_BeginPass)(ID3DXEffect *, UINT);
typedef HRESULT (WINAPI *PFN_EndPass)(ID3DXEffect *);
typedef HRESULT (WINAPI *PFN_End)(ID3DXEffect *);

static const char FX_SOURCE[] =
    "float4x4 World = float4x4(1,0,0,0, 0,1,0,0, 0,0,1,0, 0,0,0,1);\n"
    "texture2D Tex0;\n"
    "float4 Tint = float4(1.0, 1.0, 1.0, 1.0);\n"
    "float Scale = 1.0;\n"
    "sampler2D Samp0 = sampler_state {\n"
    "    Texture = <Tex0>;\n"
    "    MinFilter = POINT;\n"
    "    MagFilter = POINT;\n"
    "    AddressU = CLAMP;\n"
    "    AddressV = CLAMP;\n"
    "};\n"
    "struct VSIn { float4 pos : POSITION; float2 uv : TEXCOORD0; };\n"
    "struct VSOut { float4 pos : POSITION; float2 uv : TEXCOORD0; };\n"
    "VSOut VS0(VSIn i) {\n"
    "    VSOut o;\n"
    "    o.pos = mul(i.pos, World);\n"
    "    o.uv = i.uv;\n"
    "    return o;\n"
    "}\n"
    "VSOut VS1(VSIn i) {\n"
    "    VSOut o;\n"
    "    o.pos = mul(i.pos, World);\n"
    "    o.uv = i.uv;\n"
    "    return o;\n"
    "}\n"
    "float4 PS0(VSOut i) : COLOR {\n"
    "    return tex2D(Samp0, i.uv) * Tint * Scale;\n"
    "}\n"
    "float4 PS1(VSOut i) : COLOR {\n"
    "    return tex2D(Samp0, i.uv) * Tint * Scale;\n"
    "}\n"
    "technique Main {\n"
    "    pass P0 {\n"
    "        AlphaBlendEnable = FALSE;\n"
    "        ZEnable = FALSE;\n"
    "        VertexShader = compile vs_2_0 VS0();\n"
    "        PixelShader = compile ps_2_0 PS0();\n"
    "    }\n"
    "    pass P1 {\n"
    "        AlphaBlendEnable = FALSE;\n"
    "        ZEnable = FALSE;\n"
    "        VertexShader = compile vs_2_0 VS1();\n"
    "        PixelShader = compile ps_2_0 PS1();\n"
    "    }\n"
    "}\n";

struct Vertex {
    float x, y, z, uv0, uv1;
};

int main(void)
{
    HMODULE d3dx = LoadLibraryA("d3dx9_43.dll");
    if (!d3dx) { printf("no_d3dx\n"); return 2; }
    PFN_D3DXCreateEffect create_effect =
        (PFN_D3DXCreateEffect)(void *)GetProcAddress(d3dx, "D3DXCreateEffect");
    if (!create_effect) { printf("no_entry\n"); return 3; }

    IDirect3D9 *d3d = Direct3DCreate9(D3D_SDK_VERSION);
    if (!d3d) { printf("no_d3d\n"); return 4; }
    HWND window = CreateWindowExW(0, L"static", L"fx20", WS_POPUP | WS_VISIBLE,
                                  0, 0, WIDTH, HEIGHT, NULL, NULL, NULL, NULL);
    D3DPRESENT_PARAMETERS params;
    memset(&params, 0, sizeof(params));
    params.Windowed = TRUE;
    params.SwapEffect = D3DSWAPEFFECT_DISCARD;
    params.BackBufferWidth = WIDTH;
    params.BackBufferHeight = HEIGHT;
    params.BackBufferFormat = D3DFMT_X8R8G8B8;
    params.hDeviceWindow = window;

    IDirect3DDevice9 *device = NULL;
    HRESULT hr = IDirect3D9_CreateDevice(
        d3d, D3DADAPTER_DEFAULT, D3DDEVTYPE_HAL, window,
        D3DCREATE_HARDWARE_VERTEXPROCESSING, &params, &device);
    if (FAILED(hr)) { printf("device=%#lx\n", (unsigned long)hr); return 5; }

    IDirect3DTexture9 *tex = NULL;
    hr = IDirect3DDevice9_CreateTexture(device, 2, 2, 1, 0, D3DFMT_A8R8G8B8, D3DPOOL_MANAGED, &tex, NULL);
    if (FAILED(hr)) { printf("tex=%#lx\n", (unsigned long)hr); return 6; }
    D3DLOCKED_RECT lr;
    hr = IDirect3DTexture9_LockRect(tex, 0, &lr, NULL, 0);
    if (FAILED(hr)) { printf("lock=%#lx\n", (unsigned long)hr); return 7; }
    for (int y = 0; y < 2; ++y) {
        DWORD *row = (DWORD *)((BYTE *)lr.pBits + y * lr.Pitch);
        row[0] = 0xff00ff00u; /* pure green */
        row[1] = 0xff00ff00u;
    }
    IDirect3DTexture9_UnlockRect(tex, 0);

    ID3DXEffect *effect = NULL;
    ID3DXBuffer *errors = NULL;
    hr = create_effect(device, FX_SOURCE, (UINT)strlen(FX_SOURCE),
                       NULL, NULL, 0, NULL, &effect, &errors);
    if (FAILED(hr)) {
        const char *msg = errors ? (const char *)errors->lpVtbl->GetBufferPointer(errors) : "";
        printf("effect=%#lx msg=%s\n", (unsigned long)hr, msg);
        if (errors) errors->lpVtbl->Release(errors);
        return 8;
    }
    if (errors) errors->lpVtbl->Release(errors);

    void *const *vt = effect->lpVtbl->base;
    D3DXHANDLE tech = ((PFN_GetTechnique)vt[12])(effect, 0);
    if (!tech) { printf("no_tech\n"); return 9; }

    /* Green texture * (1, 1, 1, 1) -> green (0, 255, 0). */
    const float tint[4] = {1.0f, 1.0f, 1.0f, 1.0f};
    hr = ((PFN_SetTexture)vt[52])(effect, "Tex0", (IDirect3DBaseTexture9 *)tex);
    if (FAILED(hr)) { printf("set_tex=%#lx\n", (unsigned long)hr); return 10; }
    hr = ((PFN_SetVector)vt[34])(effect, "Tint", tint);
    if (FAILED(hr)) { printf("set_vec=%#lx\n", (unsigned long)hr); return 11; }
    hr = ((PFN_SetTechnique)vt[58])(effect, tech);
    if (FAILED(hr)) { printf("set_tech=%#lx\n", (unsigned long)hr); return 12; }

    IDirect3DDevice9_Clear(device, 0, NULL, D3DCLEAR_TARGET, 0xff0000ffu, 1.0f, 0);
    IDirect3DDevice9_BeginScene(device);
    IDirect3DDevice9_SetFVF(device, D3DFVF_XYZ | D3DFVF_TEX1);

    UINT passes = 0;
    hr = ((PFN_Begin)vt[63])(effect, &passes, 0);
    if (FAILED(hr) || passes != 2) { printf("begin=%#lx passes=%u\n", (unsigned long)hr, passes); return 13; }
    hr = ((PFN_BeginPass)vt[64])(effect, 1);
    if (FAILED(hr)) { printf("begin_pass=%#lx\n", (unsigned long)hr); return 14; }

    static const struct Vertex quad[4] = {
        {-1.0f,  1.0f, 0.5f, 0.0f, 0.0f},
        { 1.0f,  1.0f, 0.5f, 1.0f, 0.0f},
        {-1.0f, -1.0f, 0.5f, 0.0f, 1.0f},
        { 1.0f, -1.0f, 0.5f, 1.0f, 1.0f},
    };
    hr = IDirect3DDevice9_DrawPrimitiveUP(device, D3DPT_TRIANGLESTRIP, 2, quad, sizeof(struct Vertex));
    if (FAILED(hr)) { printf("draw=%#lx\n", (unsigned long)hr); return 15; }

    ((PFN_EndPass)vt[66])(effect);
    ((PFN_End)vt[67])(effect);
    IDirect3DDevice9_EndScene(device);
    hr = IDirect3DDevice9_Present(device, NULL, NULL, NULL, NULL);
    if (FAILED(hr)) { printf("present=%#lx\n", (unsigned long)hr); return 16; }

    ((PFN_Release)vt[2])(effect);
    IDirect3DTexture9_Release(tex);
    IDirect3DDevice9_Release(device);
    IDirect3D9_Release(d3d);
    DestroyWindow(window);
    printf("fx20=ok passes=%u\n", passes);
    return 0;
}
