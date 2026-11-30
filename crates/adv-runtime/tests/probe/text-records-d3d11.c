/* Authored text record oracle (WINE-UNIX-8) for Direct3D 11: GDI draws "Hi"
 * into a 64 x 32 DIB, UpdateSubresource puts the DIB's bits in a texture,
 * CopySubresourceRegion puts the texture at (8, 4) on a 128 x 64 back
 * buffer, the swap chain presents, and the back buffer is read back through
 * a staging texture. Exits with 0 when every call succeeds.
 * Build: i686-w64-mingw32-gcc -O2 -Wall text-records-d3d11.c -o text-records-d3d11.exe -ld3d11 -ldxgi -luuid -lgdi32 -luser32 */
#define COBJMACROS
#include <windows.h>
#include <initguid.h>
#include <d3d11.h>
#include <d3dcompiler.h>
#include <stdio.h>
#include <string.h>

static D3D11_TEXTURE2D_DESC texture(UINT width, UINT height, D3D11_USAGE usage, UINT bind,
                                    UINT access)
{
    D3D11_TEXTURE2D_DESC desc = {0};
    desc.Width = width;
    desc.Height = height;
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Usage = usage;
    desc.BindFlags = bind;
    desc.CPUAccessFlags = access;
    return desc;
}

void set_caption(const WCHAR *line, const WCHAR **model, const RECT *rect);
void write_color(const WCHAR *line, const WCHAR **model, const RECT *rect, DWORD *pixels);
__asm__(".text\n"
        ".globl _set_caption\n"
        "_set_caption:\n"
        "  movl 4(%esp), %eax\n"
        "  movl 8(%esp), %edx\n"
        "  movl 12(%esp), %ecx\n"
        "  movl %eax, (%edx)\n"
        "  ret\n"
        ".globl _write_color\n"
        "_write_color:\n"
        "  pushl %ebx\n"
        "  pushl %esi\n"
        "  pushl %edi\n"
        "  movl 16(%esp), %esi\n"
        "  movl 20(%esp), %ebx\n"
        "  movl 24(%esp), %edi\n"
        "  movl 28(%esp), %edx\n"
        "  movzwl (%esi), %eax\n"
        "  leal 0xffff0000(%eax), %ecx\n"
        "  movl %ecx, (%edx)\n"
        "  popl %edi\n"
        "  popl %esi\n"
        "  popl %ebx\n"
        "  ret\n");

struct reveal_shader {
    ID3D11VertexShader *vertex;
    ID3D11PixelShader *pixel;
    ID3D11RenderTargetView *target;
    ID3D11ShaderResourceView *line;
    ID3D11Buffer *limit;
    ID3D11Texture2D *readback;
    ID3D11InputLayout *layout;
};

static BOOL configure_shader(ID3D11Device *device, ID3D11Texture2D *back, ID3D11Texture2D *drawing,
                             struct reveal_shader *shader, BOOL atlas)
{
    static const char vertex[] =
        "float4 main(uint id:SV_VertexID):SV_Position {"
        "return float4(id==1?3.0:-1.0,id==2?-3.0:1.0,0.0,1.0);}";
    static const char pixel[] =
        "Texture2D<float4> glyphs:register(t0); cbuffer Reveal:register(b0){float4 limit;};"
        "float4 main(float4 p:SV_Position):SV_Target {"
        "if(p.x>=limit.x) discard; return glyphs.Load(int3(int2(p.xy)-int2(8,34),0));}";
    static const char atlas_vertex[] =
        "struct Output { float4 position:SV_Position; float2 texel:TEXCOORD; };"
        "Output main(uint code:COLOR, float2 position:POSITION, float2 texel:TEXCOORD) {"
        "Output o; uint unit=code&65535; uint tile=unit==12290?4:(unit-12354)/2;"
        "o.position=float4(position,0,1); o.texel=float2(texel.x+8*tile,texel.y); return o;}";
    static const char atlas_pixel[] =
        "Texture2D<float4> glyphs:register(t0);"
        "float4 main(float2 texel:TEXCOORD):SV_Target {return glyphs.Load(int3(int2(texel),0));}";
    const char *vertex_code = atlas ? atlas_vertex : vertex;
    const char *pixel_code = atlas ? atlas_pixel : pixel;
    HMODULE module = LoadLibraryW(L"d3dcompiler_47.dll");
    if (!module) return FALSE;
    __typeof__(&D3DCompile) compile = (void *)GetProcAddress(module, "D3DCompile");
    ID3DBlob *vs, *ps;
    if (!compile || FAILED(compile(vertex_code, strlen(vertex_code), NULL, NULL, NULL, "main", "vs_4_0",
                                    0, 0, &vs, NULL)) ||
        FAILED(compile(pixel_code, strlen(pixel_code), NULL, NULL, NULL, "main", "ps_4_0",
                       0, 0, &ps, NULL))) return FALSE;
    D3D11_BUFFER_DESC constant = {0};
    constant.ByteWidth = 16;
    constant.Usage = D3D11_USAGE_DEFAULT;
    constant.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    D3D11_TEXTURE2D_DESC staging = texture(128, 64, D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ);
    BOOL okay = SUCCEEDED(ID3D11Device_CreateVertexShader(device,
        ID3D10Blob_GetBufferPointer(vs), ID3D10Blob_GetBufferSize(vs), NULL, &shader->vertex)) &&
        SUCCEEDED(ID3D11Device_CreatePixelShader(device,
        ID3D10Blob_GetBufferPointer(ps), ID3D10Blob_GetBufferSize(ps), NULL, &shader->pixel)) &&
        SUCCEEDED(ID3D11Device_CreateRenderTargetView(device, (ID3D11Resource *)back, NULL,
                                                     &shader->target)) &&
        SUCCEEDED(ID3D11Device_CreateShaderResourceView(device, (ID3D11Resource *)drawing, NULL,
                                                       &shader->line)) &&
        SUCCEEDED(ID3D11Device_CreateTexture2D(device, &staging, NULL, &shader->readback));
    if (okay && atlas) {
        const D3D11_INPUT_ELEMENT_DESC layout[] = {
            {"COLOR", 0, DXGI_FORMAT_R32_UINT, 0, 0, D3D11_INPUT_PER_VERTEX_DATA, 0},
            {"POSITION", 0, DXGI_FORMAT_R32G32_FLOAT, 0, 4, D3D11_INPUT_PER_VERTEX_DATA, 0},
            {"TEXCOORD", 0, DXGI_FORMAT_R32G32_FLOAT, 0, 12, D3D11_INPUT_PER_VERTEX_DATA, 0},
        };
        okay = SUCCEEDED(ID3D11Device_CreateInputLayout(device, layout, ARRAYSIZE(layout),
            ID3D10Blob_GetBufferPointer(vs), ID3D10Blob_GetBufferSize(vs), &shader->layout));
    } else if (okay) {
        okay = SUCCEEDED(ID3D11Device_CreateBuffer(device, &constant, NULL, &shader->limit));
    }
    ID3D10Blob_Release(ps);
    ID3D10Blob_Release(vs);
    return okay;
}

static void bind_shader(ID3D11DeviceContext *context, const struct reveal_shader *shader, RECT rect)
{
    const FLOAT background[4] = {0};
    D3D11_VIEWPORT viewport = {rect.left, rect.top, rect.right - rect.left, rect.bottom - rect.top, 0, 1};
    ID3D11DeviceContext_ClearRenderTargetView(context, shader->target, background);
    ID3D11DeviceContext_OMSetRenderTargets(context, 1, &shader->target, NULL);
    ID3D11DeviceContext_RSSetViewports(context, 1, &viewport);
    ID3D11DeviceContext_IASetPrimitiveTopology(context, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    ID3D11DeviceContext_VSSetShader(context, shader->vertex, NULL, 0);
    ID3D11DeviceContext_PSSetShader(context, shader->pixel, NULL, 0);
    ID3D11DeviceContext_PSSetShaderResources(context, 0, 1, &shader->line);
}

static BOOL visible_cells(ID3D11DeviceContext *context, ID3D11Texture2D *back,
                          const struct reveal_shader *shader, unsigned frame, RECT rect)
{
    ID3D11DeviceContext_CopyResource(context, (ID3D11Resource *)shader->readback,
                                     (ID3D11Resource *)back);
    D3D11_MAPPED_SUBRESOURCE mapped;
    HRESULT result = ID3D11DeviceContext_Map(context, (ID3D11Resource *)shader->readback, 0,
                                             D3D11_MAP_READ, 0, &mapped);
    if (FAILED(result)) {
        printf("Reveal readback failed: %#lx\n", (unsigned long)result);
        return FALSE;
    }
    unsigned ink[3] = {0};
    for (int y = rect.top; y < rect.bottom; ++y) {
        const DWORD *row = (const DWORD *)((const BYTE *)mapped.pData + mapped.RowPitch * y);
        for (int x = 0; x < 60; ++x) ink[x / 20] += !!(row[rect.left + x] & 0xffffff);
    }
    ID3D11DeviceContext_Unmap(context, (ID3D11Resource *)shader->readback, 0);
    BOOL visible = ink[0] && (!!ink[1] == !!frame) && (!!ink[2] == !!frame);
    if (!visible) printf("Reveal frame %u: %u, %u, %u ink pixels\n", frame, ink[0], ink[1], ink[2]);
    return visible;
}

static BOOL load_atlas(DWORD *atlas)
{
    HANDLE file = CreateFileW(L"text-atlas.bgra", GENERIC_READ, FILE_SHARE_READ, NULL,
                              OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (file == INVALID_HANDLE_VALUE) return FALSE;
    const DWORD expected = 64 * 8 * sizeof(*atlas);
    DWORD size;
    BOOL loaded = ReadFile(file, atlas, expected, &size, NULL);
    CloseHandle(file);
    return loaded && size == expected;
}

static void release_shader(struct reveal_shader *shader)
{
    if (shader->limit) ID3D11Buffer_Release(shader->limit);
    if (shader->layout) ID3D11InputLayout_Release(shader->layout);
    ID3D11Texture2D_Release(shader->readback);
    ID3D11ShaderResourceView_Release(shader->line);
    ID3D11RenderTargetView_Release(shader->target);
    ID3D11PixelShader_Release(shader->pixel);
    ID3D11VertexShader_Release(shader->vertex);
}

static __attribute__((noinline, noclone)) BOOL upload_heap(
    ID3D11DeviceContext *context, ID3D11Resource *drawing, const void *heap,
    unsigned pitch, unsigned words)
{
    D3D11_MAPPED_SUBRESOURCE mapped;
    if (FAILED(ID3D11DeviceContext_Map(context, drawing, 0,
                                       D3D11_MAP_WRITE_DISCARD, 0, &mapped))) return FALSE;
    if (mapped.RowPitch != pitch) return FALSE;
    void *destination = mapped.pData;
    __asm__ volatile ("cld; rep movsl" : "+S" (heap), "+D" (destination), "+c" (words) : : "memory");
    ID3D11DeviceContext_Unmap(context, drawing, 0);
    return TRUE;
}

static const WCHAR *const captions[] = {
    L"\x3042\x3044\x3002", L"\x3042\x3046\x3002", L"\x3042\x3048\x3002",
};
static const RECT rect = {8, 34, 72, 54};

static int texture_case(ID3D11Device *device, ID3D11DeviceContext *context, IDXGISwapChain *swap,
                        BOOL shader_reveal, BOOL heap_surface)
{
    ID3D11Texture2D *drawing, *back;
    D3D11_TEXTURE2D_DESC desc = texture(64, 20, D3D11_USAGE_DYNAMIC, D3D11_BIND_SHADER_RESOURCE,
                                       D3D11_CPU_ACCESS_WRITE);
    if (FAILED(ID3D11Device_CreateTexture2D(device, &desc, NULL, &drawing)) ||
        FAILED(IDXGISwapChain_GetBuffer(swap, 0, &IID_ID3D11Texture2D, (void **)&back))) return 7;
    DWORD *heap = NULL;
    if (heap_surface) {
        heap = HeapAlloc(GetProcessHeap(), HEAP_ZERO_MEMORY, 64 * 20 * sizeof(*heap));
        if (!heap || !upload_heap(context, (ID3D11Resource *)drawing, heap,
                                  64 * sizeof(*heap), 64 * 20)) return 14;
    }
    struct reveal_shader shader = {0};
    DWORD atlas[64 * 8];
    if (shader_reveal && !configure_shader(device, back, drawing, &shader, FALSE)) return 10;
    if (!load_atlas(atlas)) return 12;
    static const WCHAR *model;
    for (unsigned i = 0; i < ARRAYSIZE(captions); ++i) {
        set_caption(captions[i], &model, &rect);
        for (unsigned frame = 0; frame < 2; ++frame) {
            if (!shader_reveal || !frame) {
                D3D11_MAPPED_SUBRESOURCE mapped;
                if (!heap_surface && FAILED(ID3D11DeviceContext_Map(context, (ID3D11Resource *)drawing, 0,
                                                   D3D11_MAP_WRITE_DISCARD, 0, &mapped))) return 8;
                DWORD *pixels = heap_surface ? heap : mapped.pData;
                unsigned pitch = heap_surface ? 64 * sizeof(DWORD) : mapped.RowPitch;
                write_color(model, &model, &rect, pixels);
                unsigned revealed = frame == 0 ? 1 : 3;
                for (unsigned y = 0; y < 20; ++y) {
                    DWORD *row = (DWORD *)((BYTE *)pixels + pitch * y);
                    for (unsigned x = 0; x < 64; ++x) {
                        unsigned cell = x / 20;
                        unsigned column = x % 20;
                        WCHAR unit = cell < 3 ? model[cell] : 0x3002;
                        unsigned tile = unit == 0x3002 ? 4 : (unit - 0x3042) / 2;
                        BOOL shown = shader_reveal ? cell < 3 : cell < revealed;
                        row[x] = shown && column < 8 && y < 8 ? atlas[y * 64 + tile * 8 + column] : 0xff000000u;
                    }
                }
                if (heap_surface) {
                    if (!upload_heap(context, (ID3D11Resource *)drawing, heap,
                                     64 * sizeof(*heap), 64 * 20)) return 15;
                } else {
                    ID3D11DeviceContext_Unmap(context, (ID3D11Resource *)drawing, 0);
                }
            }
            if (shader_reveal) {
                const FLOAT limit[4] = {frame ? rect.right : rect.left + 20};
                bind_shader(context, &shader, rect);
                ID3D11DeviceContext_PSSetConstantBuffers(context, 0, 1, &shader.limit);
                ID3D11DeviceContext_UpdateSubresource(context, (ID3D11Resource *)shader.limit, 0,
                                                      NULL, limit, 0, 0);
                ID3D11DeviceContext_Draw(context, 3, 0);
                if (!visible_cells(context, back, &shader, frame, rect)) return 13;
            } else {
                ID3D11DeviceContext_CopySubresourceRegion(context, (ID3D11Resource *)back, 0,
                                                          rect.left, rect.top, 0,
                                                          (ID3D11Resource *)drawing, 0, NULL);
            }
            if (FAILED(IDXGISwapChain_Present(swap, 0, 0))) return 9;
            Sleep(1);
        }
    }
    if (heap) HeapFree(GetProcessHeap(), 0, heap);
    if (shader_reveal) release_shader(&shader);
    ID3D11Texture2D_Release(drawing);
    ID3D11Texture2D_Release(back);
    return 0;
}

struct atlas_vertex {
    DWORD code;
    float x, y, u, v;
};

static int atlas_case(ID3D11Device *device, ID3D11DeviceContext *context, IDXGISwapChain *swap,
                      BOOL heap_vertices)
{
    DWORD pixels[64 * 8];
    if (!load_atlas(pixels)) return 16;
    D3D11_SUBRESOURCE_DATA initial = {pixels, 64 * sizeof(*pixels), sizeof pixels};
    D3D11_TEXTURE2D_DESC desc = texture(64, 8, D3D11_USAGE_IMMUTABLE,
                                       D3D11_BIND_SHADER_RESOURCE, 0);
    ID3D11Texture2D *atlas, *back;
    struct reveal_shader shader = {0};
    D3D11_BUFFER_DESC buffer = {0};
    buffer.ByteWidth = 18 * sizeof(struct atlas_vertex);
    buffer.Usage = D3D11_USAGE_DYNAMIC;
    buffer.BindFlags = D3D11_BIND_VERTEX_BUFFER;
    buffer.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
    ID3D11Buffer *vertices;
    if (FAILED(ID3D11Device_CreateTexture2D(device, &desc, &initial, &atlas)) ||
        FAILED(IDXGISwapChain_GetBuffer(swap, 0, &IID_ID3D11Texture2D, (void **)&back)) ||
        !configure_shader(device, back, atlas, &shader, TRUE) ||
        FAILED(ID3D11Device_CreateBuffer(device, &buffer, NULL, &vertices))) return 17;
    struct atlas_vertex *heap = NULL;
    if (heap_vertices) {
        heap = HeapAlloc(GetProcessHeap(), HEAP_ZERO_MEMORY, buffer.ByteWidth);
        if (!heap || !upload_heap(context, (ID3D11Resource *)vertices, heap,
                                  buffer.ByteWidth, buffer.ByteWidth / sizeof(DWORD))) return 18;
    }
    static const unsigned corners[6][2] = {{0, 0}, {8, 0}, {0, 8}, {0, 8}, {8, 0}, {8, 8}};
    static const WCHAR *model;
    for (unsigned line = 0; line < ARRAYSIZE(captions); ++line) {
        set_caption(captions[line], &model, &rect);
        for (unsigned frame = 0; frame < 2; ++frame) {
            D3D11_MAPPED_SUBRESOURCE mapped;
            if (!heap_vertices &&
                FAILED(ID3D11DeviceContext_Map(context, (ID3D11Resource *)vertices, 0,
                                               D3D11_MAP_WRITE_DISCARD, 0, &mapped))) return 19;
            struct atlas_vertex *target = heap_vertices ? heap : mapped.pData;
            write_color(model, &model, &rect, &target[0].code);
            for (unsigned glyph = 0; glyph < 3; ++glyph) {
                for (unsigned vertex = 0; vertex < 6; ++vertex) {
                    unsigned x = corners[vertex][0], y = corners[vertex][1];
                    unsigned index = glyph * 6 + vertex;
                    target[index] = (struct atlas_vertex){index ? model[glyph] : target[0].code,
                        (20 * glyph + x) / 32.0f - 1.0f, 1.0f - y / 10.0f, x, y};
                }
            }
            if (heap_vertices) {
                if (!upload_heap(context, (ID3D11Resource *)vertices, heap,
                                 buffer.ByteWidth, buffer.ByteWidth / sizeof(DWORD))) return 20;
            } else {
                ID3D11DeviceContext_Unmap(context, (ID3D11Resource *)vertices, 0);
            }
            const UINT stride = sizeof(struct atlas_vertex), offset = 0;
            bind_shader(context, &shader, rect);
            ID3D11DeviceContext_IASetInputLayout(context, shader.layout);
            ID3D11DeviceContext_IASetVertexBuffers(context, 0, 1, &vertices, &stride, &offset);
            ID3D11DeviceContext_Draw(context, frame ? 18 : 6, 0);
            if (!visible_cells(context, back, &shader, frame, rect) ||
                FAILED(IDXGISwapChain_Present(swap, 0, 0))) return 21;
            Sleep(1);
        }
    }
    if (heap) HeapFree(GetProcessHeap(), 0, heap);
    ID3D11Buffer_Release(vertices);
    release_shader(&shader);
    ID3D11Texture2D_Release(atlas);
    ID3D11Texture2D_Release(back);
    return 0;
}

int main(void)
{
    HWND window = CreateWindowExW(0, L"static", L"", WS_POPUP | WS_VISIBLE, 0, 0, 128, 64, NULL,
                                  NULL, NULL, NULL);
    BITMAPINFO info = {0};
    info.bmiHeader.biSize = sizeof info.bmiHeader;
    info.bmiHeader.biWidth = 64;
    info.bmiHeader.biHeight = -32;
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    void *bits;
    HDC dc = CreateCompatibleDC(0);
    HBITMAP bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &bits, 0, 0);
    if (!window || !dc || !bitmap) return 1;
    SelectObject(dc, bitmap);
    SetTextColor(dc, RGB(255, 255, 255));
    SetBkMode(dc, TRANSPARENT);
    BOOL shader_reveal = GetFileAttributesA("text-hook-host-shader") != INVALID_FILE_ATTRIBUTES;
    BOOL heap_surface = GetFileAttributesA("text-hook-host-heap") != INVALID_FILE_ATTRIBUTES;
    BOOL vertex_atlas = GetFileAttributesA("text-hook-host-atlas11") != INVALID_FILE_ATTRIBUTES;
    BOOL heap_vertices = GetFileAttributesA("text-hook-host-heap-vertices") != INVALID_FILE_ATTRIBUTES;
    BOOL dynamic = shader_reveal || heap_surface ||
        vertex_atlas || heap_vertices ||
        GetFileAttributesA("text-hook-host-texture") != INVALID_FILE_ATTRIBUTES;
    if (!dynamic && !TextOutW(dc, 4, 4, L"Hi", 2)) return 1;
    GdiFlush();

    DXGI_SWAP_CHAIN_DESC chain = {0};
    chain.BufferDesc.Width = 128;
    chain.BufferDesc.Height = 64;
    chain.BufferDesc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    chain.SampleDesc.Count = 1;
    chain.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    chain.BufferCount = 1;
    chain.OutputWindow = window;
    chain.Windowed = TRUE;
    chain.SwapEffect = DXGI_SWAP_EFFECT_DISCARD;
    IDXGISwapChain *swap;
    ID3D11Device *device;
    ID3D11DeviceContext *context;
    if (FAILED(D3D11CreateDeviceAndSwapChain(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, 0, NULL, 0,
                                             D3D11_SDK_VERSION, &chain, &swap, &device, NULL,
                                             &context)))
        return 2;
    if (vertex_atlas || heap_vertices) return atlas_case(device, context, swap, heap_vertices);
    if (dynamic) return texture_case(device, context, swap, shader_reveal, heap_surface);

    D3D11_TEXTURE2D_DESC desc = texture(64, 32, D3D11_USAGE_DEFAULT, D3D11_BIND_SHADER_RESOURCE, 0);
    ID3D11Texture2D *text, *back, *staging;
    if (FAILED(ID3D11Device_CreateTexture2D(device, &desc, NULL, &text)) ||
        FAILED(IDXGISwapChain_GetBuffer(swap, 0, &IID_ID3D11Texture2D, (void **)&back)))
        return 3;
    ID3D11DeviceContext_UpdateSubresource(context, (ID3D11Resource *)text, 0, NULL, bits, 64 * 4,
                                          0);
    ID3D11DeviceContext_CopySubresourceRegion(context, (ID3D11Resource *)back, 0, 8, 4, 0,
                                              (ID3D11Resource *)text, 0, NULL);
    if (FAILED(IDXGISwapChain_Present(swap, 0, 0))) return 4;

    desc = texture(128, 64, D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ);
    D3D11_MAPPED_SUBRESOURCE mapped;
    if (FAILED(ID3D11Device_CreateTexture2D(device, &desc, NULL, &staging))) return 5;
    ID3D11DeviceContext_CopyResource(context, (ID3D11Resource *)staging, (ID3D11Resource *)back);
    if (FAILED(ID3D11DeviceContext_Map(context, (ID3D11Resource *)staging, 0, D3D11_MAP_READ, 0,
                                       &mapped)))
        return 6;
    ID3D11DeviceContext_Unmap(context, (ID3D11Resource *)staging, 0);
    return 0;
}
