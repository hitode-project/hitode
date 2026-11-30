/* Authored text record oracle (WINE-UNIX-8) for Direct3D 9: GDI draws "Hi"
 * into a managed texture through its surface's DC, a pre-transformed quad
 * draws the texture unscaled at (8, 4) on a 128 x 64 back buffer, the device
 * presents, and GetRenderTargetData reads the back buffer back into system
 * memory. Exits with 0 when every call succeeds.
 * Build: i686-w64-mingw32-gcc -O2 -Wall text-records-d3d9.c -o text-records-d3d9.exe -ld3d9 -lgdi32 -luser32 */
#define COBJMACROS
#include <windows.h>
#include <d3d9.h>
#include <d3dx9core.h>

struct vertex
{
    float x, y, z, rhw, u, v;
};

struct color_vertex {
    float x, y, z, rhw;
    D3DCOLOR color;
    float u, v;
};

struct dialogue {
    const WCHAR *line;
};

void assign_dialogue(const WCHAR *line, struct dialogue *model, const RECT *rect);
void first_color(const WCHAR *line, struct dialogue *model, const RECT *rect, struct color_vertex *out);
__asm__(".text\n"
        ".globl _assign_dialogue\n"
        "_assign_dialogue:\n"
        "  movl 4(%esp), %eax\n"
        "  movl 8(%esp), %edx\n"
        "  movl 12(%esp), %ecx\n"
        "  movl %eax, (%edx)\n"
        "  ret\n"
        ".globl _first_color\n"
        "_first_color:\n"
        "  pushl %ebx\n"
        "  pushl %esi\n"
        "  pushl %edi\n"
        "  movl 16(%esp), %esi\n"
        "  movl 20(%esp), %ebx\n"
        "  movl 24(%esp), %edi\n"
        "  movl 28(%esp), %edx\n"
        "  movzwl (%esi), %eax\n"
        "  leal 0xffff0000(%eax), %ecx\n"
        "  movl %ecx, 16(%edx)\n"
        "  popl %edi\n"
        "  popl %esi\n"
        "  popl %ebx\n"
        "  ret\n");

static IDirect3DTexture9 *load_atlas(IDirect3DDevice9 *device)
{
    DWORD pixels[64 * 8], size;
    HANDLE file = CreateFileW(L"text-atlas.bgra", GENERIC_READ, FILE_SHARE_READ, NULL,
                              OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (file == INVALID_HANDLE_VALUE) return NULL;
    BOOL loaded = ReadFile(file, pixels, sizeof pixels, &size, NULL);
    CloseHandle(file);
    if (!loaded || size != sizeof pixels) return NULL;
    IDirect3DTexture9 *atlas;
    IDirect3DSurface9 *source, *surface;
    HDC dc;
    if (FAILED(IDirect3DDevice9_CreateTexture(device, 64, 8, 1, 0, D3DFMT_X8R8G8B8,
                                              D3DPOOL_DEFAULT, &atlas, NULL)) ||
        FAILED(IDirect3DTexture9_GetSurfaceLevel(atlas, 0, &surface)) ||
        FAILED(IDirect3DDevice9_CreateOffscreenPlainSurface(device, 64, 8, D3DFMT_X8R8G8B8,
                                                            D3DPOOL_SYSTEMMEM, &source, NULL)) ||
        FAILED(IDirect3DSurface9_GetDC(source, &dc))) return NULL;
    BITMAPINFO info = {0};
    info.bmiHeader.biSize = sizeof info.bmiHeader;
    info.bmiHeader.biWidth = 64;
    info.bmiHeader.biHeight = -8;
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    BOOL uploaded = SetDIBitsToDevice(dc, 0, 0, 64, 8, 0, 0, 0, 8, pixels, &info, DIB_RGB_COLORS);
    HRESULT released = IDirect3DSurface9_ReleaseDC(source, dc);
    BOOL copied = uploaded && SUCCEEDED(released) &&
        SUCCEEDED(IDirect3DDevice9_UpdateSurface(device, source, NULL, surface, NULL));
    IDirect3DSurface9_Release(source);
    IDirect3DSurface9_Release(surface);
    if (!copied) {
        IDirect3DTexture9_Release(atlas);
        return NULL;
    }
    return atlas;
}

enum vertex_mode { ATLAS, SPRITES, CURSOR, TILES };

static int vertex_case(IDirect3DDevice9 *device, enum vertex_mode mode)
{
    BOOL cursor = mode == CURSOR;
    IDirect3DTexture9 *atlas = cursor ? NULL : load_atlas(device);
    if (!cursor && !atlas) return 19;
    IDirect3DVertexBuffer9 *buffer;
    const UINT fvf = D3DFVF_XYZRHW | D3DFVF_DIFFUSE | (atlas ? D3DFVF_TEX1 : 0);
    const UINT glyphs = 3;
    const UINT stride = sizeof(struct color_vertex);
    if (FAILED(IDirect3DDevice9_CreateVertexBuffer(device, 4 * glyphs * stride,
                                                   D3DUSAGE_DYNAMIC | D3DUSAGE_WRITEONLY, fvf,
                                                   D3DPOOL_DEFAULT, &buffer, NULL))) return 14;
    static struct dialogue model;
    static const WCHAR *lines[] = {L"\x3042\x3044\x3002", L"\x3042\x3046\x3002", L"\x3042\x3048\x3002"};
    static const RECT rect = {8, 34, 68, 54};
    /* This rendering mode carries tile IDs only and never constructs a string. */
    static const BYTE tiles[] = {3, 1, 4};
    UINT lines_to_draw = mode == TILES ? 1 : ARRAYSIZE(lines);
    for (UINT i = 0; i < lines_to_draw; ++i) {
        if (mode != TILES) assign_dialogue(lines[i], &model, &rect);
        WCHAR message[3] = {0};
        for (UINT frame = 0; frame < glyphs; ++frame) {
            if (cursor) message[frame] = *model.line;
            struct color_vertex *verts;
            if (FAILED(IDirect3DVertexBuffer9_Lock(buffer, 0, 0, (void **)&verts, D3DLOCK_DISCARD)))
                return 15;
            if (mode != TILES) first_color(model.line, &model, &rect, verts);
            for (UINT glyph = 0; glyph < glyphs; ++glyph) {
                float x = rect.left + 20 * glyph - 0.5f, y = rect.top - 0.5f;
                WCHAR unit = mode == TILES ? 0 : cursor ? message[glyph] : model.line[glyph];
                D3DCOLOR color = mode != TILES && !cursor && !glyph ? verts[0].color : 0xffff0000u | unit;
                unsigned tile = mode == TILES ? tiles[glyph] : !atlas ? 0 : unit == 0x3002 ? 4 : (unit - 0x3042) / 2;
                float u = (float)tile / 8.0f;
                verts[4 * glyph]     = (struct color_vertex){x,      y,      0, 1, color, u,        0};
                verts[4 * glyph + 1] = (struct color_vertex){x + 15, y,      0, 1, color, u + 0.125f, 0};
                verts[4 * glyph + 2] = (struct color_vertex){x,      y + 16, 0, 1, color, u,        1};
                verts[4 * glyph + 3] = (struct color_vertex){x + 15, y + 16, 0, 1, color, u + 0.125f, 1};
            }
            if (FAILED(IDirect3DVertexBuffer9_Unlock(buffer)) ||
                FAILED(IDirect3DDevice9_Clear(device, 0, NULL, D3DCLEAR_TARGET, 0, 1, 0)) ||
                FAILED(IDirect3DDevice9_BeginScene(device)) ||
                FAILED(IDirect3DDevice9_SetFVF(device, fvf)) ||
                FAILED(IDirect3DDevice9_SetTexture(device, 0, (IDirect3DBaseTexture9 *)atlas)) ||
                FAILED(IDirect3DDevice9_SetStreamSource(device, 0, buffer, 0, stride))) return 16;
            UINT revealed = cursor ? frame + 1 : frame == 0 ? 1 : glyphs;
            for (UINT draw = 0; draw < revealed; ++draw) {
                UINT glyph = mode == SPRITES ? revealed - draw - 1 : draw;
                if (FAILED(IDirect3DDevice9_DrawPrimitive(device, D3DPT_TRIANGLESTRIP, 4 * glyph, 2)))
                    return 17;
            }
            if (FAILED(IDirect3DDevice9_EndScene(device)) ||
                FAILED(IDirect3DDevice9_Present(device, NULL, NULL, NULL, NULL))) return 18;
            if (cursor && frame + 1 < glyphs) ++model.line;
            Sleep(1);
        }
    }
    IDirect3DVertexBuffer9_Release(buffer);
    if (atlas) IDirect3DTexture9_Release(atlas);
    return 0;
}

static int font_case(IDirect3DDevice9 *device)
{
    HMODULE d3dx = LoadLibraryW(L"d3dx9_43.dll");
    if (!d3dx) return 7;
    __typeof__(&D3DXCreateFontW) create_font = (void *)GetProcAddress(d3dx, "D3DXCreateFontW");
    ID3DXFont *font;
    if (!create_font || FAILED(create_font(device, 14, 0, FW_NORMAL, 1, FALSE, DEFAULT_CHARSET,
                                           OUT_DEFAULT_PRECIS, DEFAULT_QUALITY, 0, L"Arial", &font)))
        return 8;
    RECT measure = {2, 30, 126, 62};
    if (!ID3DXFont_DrawTextW(font, NULL, L"Measure only", -1, &measure, DT_CALCRECT, ~0u)) return 9;
    RECT rect = {2, 30, 126, 62};
    const WCHAR text[] = L"A synthetic sentence.unused";
    if (FAILED(IDirect3DDevice9_BeginScene(device)) ||
        !ID3DXFont_DrawTextW(font, NULL, text, 21, &rect, DT_LEFT, ~0u) ||
        FAILED(IDirect3DDevice9_EndScene(device)) ||
        FAILED(IDirect3DDevice9_Present(device, NULL, NULL, NULL, NULL)))
        return 10;
    ID3DXFont_Release(font);
    return 0;
}

static int audit_locks(IDirect3DDevice9 *device)
{
    IDirect3DTexture9 *texture;
    IDirect3DSurface9 *surface;
    IDirect3DVertexBuffer9 *vertex;
    IDirect3DIndexBuffer9 *index;
    D3DLOCKED_RECT locked;
    void *bytes;
    if (FAILED(IDirect3DDevice9_CreateTexture(device, 16, 16, 1, 0, D3DFMT_DXT1,
                                              D3DPOOL_MANAGED, &texture, NULL)) ||
        FAILED(IDirect3DTexture9_LockRect(texture, 0, &locked, NULL, 0)) ||
        FAILED(IDirect3DTexture9_UnlockRect(texture, 0)) ||
        FAILED(IDirect3DTexture9_GetSurfaceLevel(texture, 0, &surface)) ||
        FAILED(IDirect3DSurface9_LockRect(surface, &locked, NULL, 0)) ||
        FAILED(IDirect3DSurface9_UnlockRect(surface))) return 20;
    if (FAILED(IDirect3DDevice9_CreateVertexBuffer(device, 64, D3DUSAGE_WRITEONLY, 0,
                                                   D3DPOOL_DEFAULT, &vertex, NULL)) ||
        FAILED(IDirect3DVertexBuffer9_Lock(vertex, 0, 0, &bytes, 0)) ||
        FAILED(IDirect3DVertexBuffer9_Unlock(vertex))) return 21;
    if (FAILED(IDirect3DDevice9_CreateIndexBuffer(device, 16, D3DUSAGE_WRITEONLY,
                                                  D3DFMT_INDEX16, D3DPOOL_DEFAULT, &index, NULL)) ||
        FAILED(IDirect3DIndexBuffer9_Lock(index, 0, 0, &bytes, 0)) ||
        FAILED(IDirect3DIndexBuffer9_Unlock(index))) return 22;
    IDirect3DIndexBuffer9_Release(index);
    IDirect3DVertexBuffer9_Release(vertex);
    IDirect3DSurface9_Release(surface);
    IDirect3DTexture9_Release(texture);
    return 0;
}

int main(void)
{
    IDirect3D9 *d3d = Direct3DCreate9(D3D_SDK_VERSION);
    if (!d3d) return 1;
    HWND window = CreateWindowExW(0, L"static", L"", WS_POPUP | WS_VISIBLE, 0, 0, 128, 64, NULL,
                                  NULL, NULL, NULL);
    D3DPRESENT_PARAMETERS params = {0};
    params.Windowed = TRUE;
    params.SwapEffect = D3DSWAPEFFECT_DISCARD;
    params.BackBufferWidth = 128;
    params.BackBufferHeight = 64;
    params.BackBufferFormat = D3DFMT_X8R8G8B8;
    params.hDeviceWindow = window;
    IDirect3DDevice9 *device;
    if (FAILED(IDirect3D9_CreateDevice(d3d, D3DADAPTER_DEFAULT, D3DDEVTYPE_HAL, window,
                                       D3DCREATE_SOFTWARE_VERTEXPROCESSING, &params, &device)))
        return 2;
    if (GetFileAttributesA("text-hook-host-d3dx") != INVALID_FILE_ATTRIBUTES) return font_case(device);
    if (GetFileAttributesA("text-hook-host-audit-d3d9") != INVALID_FILE_ATTRIBUTES) return audit_locks(device);
    if (GetFileAttributesA("text-hook-host-vertex") != INVALID_FILE_ATTRIBUTES) return vertex_case(device, ATLAS);
    if (GetFileAttributesA("text-hook-host-sprites") != INVALID_FILE_ATTRIBUTES) return vertex_case(device, SPRITES);
    if (GetFileAttributesA("text-hook-host-cursor") != INVALID_FILE_ATTRIBUTES) return vertex_case(device, CURSOR);
    if (GetFileAttributesA("text-hook-host-tiles") != INVALID_FILE_ATTRIBUTES) return vertex_case(device, TILES);

    IDirect3DTexture9 *texture;
    IDirect3DSurface9 *level;
    HDC dc;
    if (FAILED(IDirect3DDevice9_CreateTexture(device, 64, 32, 1, 0, D3DFMT_X8R8G8B8,
                                              D3DPOOL_MANAGED, &texture, NULL)) ||
        FAILED(IDirect3DTexture9_GetSurfaceLevel(texture, 0, &level)) ||
        FAILED(IDirect3DSurface9_GetDC(level, &dc)))
        return 3;
    RECT rect = {0, 0, 64, 32};
    FillRect(dc, &rect, GetStockObject(BLACK_BRUSH));
    SetTextColor(dc, RGB(255, 255, 255));
    SetBkMode(dc, TRANSPARENT);
    if (!TextOutW(dc, 4, 4, L"Hi", 2) || FAILED(IDirect3DSurface9_ReleaseDC(level, dc))) return 4;

    /* Texel centres at pixel centres: the quad maps the texture 1:1. */
    struct vertex quad[4] = {
        {8 - 0.5f, 4 - 0.5f, 0, 1, 0, 0},
        {72 - 0.5f, 4 - 0.5f, 0, 1, 1, 0},
        {8 - 0.5f, 36 - 0.5f, 0, 1, 0, 1},
        {72 - 0.5f, 36 - 0.5f, 0, 1, 1, 1},
    };
    if (FAILED(IDirect3DDevice9_Clear(device, 0, NULL, D3DCLEAR_TARGET, 0, 1, 0)) ||
        FAILED(IDirect3DDevice9_BeginScene(device)) ||
        FAILED(IDirect3DDevice9_SetFVF(device, D3DFVF_XYZRHW | D3DFVF_TEX1)) ||
        FAILED(IDirect3DDevice9_SetTexture(device, 0, (IDirect3DBaseTexture9 *)texture)) ||
        FAILED(IDirect3DDevice9_DrawPrimitiveUP(device, D3DPT_TRIANGLESTRIP, 2, quad,
                                                sizeof quad[0])) ||
        FAILED(IDirect3DDevice9_EndScene(device)) ||
        FAILED(IDirect3DDevice9_Present(device, NULL, NULL, NULL, NULL)))
        return 5;

    IDirect3DSurface9 *back, *copy;
    D3DLOCKED_RECT locked;
    if (FAILED(IDirect3DDevice9_GetBackBuffer(device, 0, 0, D3DBACKBUFFER_TYPE_MONO, &back)) ||
        FAILED(IDirect3DDevice9_CreateOffscreenPlainSurface(device, 128, 64, D3DFMT_X8R8G8B8,
                                                            D3DPOOL_SYSTEMMEM, &copy, NULL)) ||
        FAILED(IDirect3DDevice9_GetRenderTargetData(device, back, copy)) ||
        FAILED(IDirect3DSurface9_LockRect(copy, &locked, NULL, D3DLOCK_READONLY)))
        return 6;
    IDirect3DSurface9_UnlockRect(copy);
    return 0;
}
