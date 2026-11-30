/* Authored text probe oracle (EXEC-PROBE-1, WINE-UNIX-15).
 * `show` loads the submitted string's address right after its marker.
 * `present` marks the first logical display frame for each sentence.
 * With the authored font present, learn a layout call and its text setter.
 * Neither marker requires input. Exits with 0.
 * Build: i686-w64-mingw32-gcc -O2 -Wall text-probes.c -o text-probes.exe -lgdi32 -luser32 */
#define COBJMACROS
#include <windows.h>
#include <d3d9.h>

__asm__(".section .rdata,\"dr\"\n"
        ".globl _embedded_font, _embedded_font_end\n"
        "_embedded_font:\n"
        ".incbin \"../fixtures/text-engine.ttf\"\n"
        "_embedded_font_end:\n"
        ".text\n"
        ".globl _show\n"
        "_show:\n"
        "  movl $0x5aa5a55a, %ecx\n"
        "  movl 4(%esp), %eax\n"
        "  ret\n"
        ".globl _show_name\n"
        "_show_name:\n"
        "  movl $0x5aa5a55c, %ecx\n"
        "  movl 4(%esp), %eax\n"
        "  ret\n"
        ".globl _present\n"
        "_present:\n"
        "  movl $0x5aa5a55b, %ecx\n"
        "  ret\n"
        ".globl _layout_lookup\n"
        "_layout_lookup:\n"
        "  pushl %edi\n"
        "  pushl %ebx\n"
        "  pushl %esi\n"
        "  movl 16(%esp), %esi\n"
        "  movl 24(%esp), %ebx\n"
        "  movl 28(%esp), %edi\n"
        "  movzwl (%esi), %eax\n"
        "  movl 20(%esp), %edx\n"
        "  movzwl (%edx), %ecx\n"
        "  rorw $8, %cx\n"
        "  cmpw %ax, %cx\n"
        "  setae %al\n"
        "  movzbl %al, %eax\n"
        "  popl %esi\n"
        "  popl %ebx\n"
        "  popl %edi\n"
        "  ret\n"
        ".globl _set_line\n"
        "_set_line:\n"
        "  movl 4(%esp), %eax\n"
        "  movl 8(%esp), %edx\n"
        "  movl 12(%esp), %ecx\n"
        "  movl %eax, (%edx)\n"
        "  ret\n");
int show(const char *text);
int show_name(const char *text);
void present(void);
int layout_lookup(const WCHAR *text, const BYTE *end_code, const WCHAR **object, const RECT *position);
void set_line(const WCHAR *text, const WCHAR **object, const RECT *position);
extern const BYTE embedded_font[], embedded_font_end[];

static WORD big_half(const BYTE *bytes)
{
    return ((WORD)bytes[0] << 8) | bytes[1];
}

static DWORD big_word(const BYTE *bytes)
{
    return ((DWORD)bytes[0] << 24) | ((DWORD)bytes[1] << 16) | ((DWORD)bytes[2] << 8) | bytes[3];
}

static const BYTE *font_table(const BYTE *font, DWORD tag, DWORD *size)
{
    DWORD tables = big_half(font + 4);
    for (DWORD i = 0; i < tables; ++i) {
        const BYTE *table = font + 12 + i * 16;
        if (big_word(table) == tag) {
            if (size) *size = big_word(table + 12);
            return font + big_word(table + 8);
        }
    }
    return NULL;
}

static const BYTE *font_end_code(const BYTE *font, BOOL prewarm)
{
    DWORD size;
    const BYTE *cmap = font_table(font, 0x636d6170, &size);
    if (!cmap) return NULL;
    if (prewarm) {
        static BYTE cache[4096];
        if (size > sizeof cache) return NULL;
        BYTE *destination = cache;
        __asm__ volatile ("cld; rep movsb" : "+S" (cmap), "+D" (destination), "+c" (size) : : "memory");
        cmap = cache;
    }
    const BYTE *format4 = cmap + big_word(cmap + 8);
    /* The parser reads the format before the string exists. */
    return *(volatile const BYTE *)(format4 + 1) == 4 ? format4 + 16 : NULL;
}

static WORD glyph_index(const BYTE *map, WCHAR unit)
{
    unsigned segments = big_half(map + 6) / 2;
    const BYTE *end = map + 14;
    const BYTE *start = end + 2 * segments + 2;
    const BYTE *delta = start + 2 * segments;
    const BYTE *offset = delta + 2 * segments;
    for (unsigned i = 0; i < 2 * segments; i += 2) {
        if (unit > big_half(end + i)) continue;
        WORD base = big_half(start + i), range = big_half(offset + i);
        if (unit < base) return 0;
        WORD index = range ? big_half(offset + i + range + 2 * (unit - base)) : unit;
        return index ? index + big_half(delta + i) : 0;
    }
    return 0;
}

struct font_display {
    HMODULE module;
    HWND window;
    IDirect3D9 *d3d;
    IDirect3DDevice9 *device;
    IDirect3DSurface9 *stage, *back;
};

static BOOL rasterize_line(struct font_display *display, const BYTE *font,
                           const WCHAR *text, const RECT *rect)
{
    const BYTE *cmap = font_table(font, 0x636d6170, NULL);
    const BYTE *map = cmap + big_word(cmap + 8);
    const BYTE *loca = font_table(font, 0x6c6f6361, NULL);
    const BYTE *glyf = font_table(font, 0x676c7966, NULL);
    DWORD pixels[16][48] = {{0}};
    for (unsigned index = 0; index < 3; ++index) {
        const BYTE *outline = glyf + 2 * big_half(loca + 2 * glyph_index(map, text[index]));
        if (big_half(outline) != 1) return FALSE;
        /* Each authored outline is an axis-aligned rectangle in 64 units. */
        for (unsigned y = big_half(outline + 4) / 4; y < big_half(outline + 8) / 4; ++y)
            for (unsigned x = big_half(outline + 2) / 4; x < big_half(outline + 6) / 4; ++x)
                pixels[15 - y][16 * index + x] = 0xffffffff;
    }
    D3DLOCKED_RECT locked;
    if (FAILED(IDirect3DSurface9_LockRect(display->stage, &locked, NULL, 0))) return FALSE;
    for (unsigned y = 0; y < ARRAYSIZE(pixels); ++y)
        memcpy((BYTE *)locked.pBits + y * locked.Pitch, pixels[y], sizeof pixels[y]);
    POINT origin = {rect->left, rect->top};
    return SUCCEEDED(IDirect3DSurface9_UnlockRect(display->stage)) &&
           SUCCEEDED(IDirect3DDevice9_UpdateSurface(display->device, display->stage, NULL,
                                                   display->back, &origin)) &&
           SUCCEEDED(IDirect3DDevice9_Present(display->device, NULL, NULL, NULL, NULL));
}

static int fresh_font_lookup(void)
{
    HANDLE file = CreateFileA("text-hook-new-font.otf", GENERIC_READ, FILE_SHARE_READ, NULL,
                              OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (file == INVALID_HANDLE_VALUE) return 0;
    static BYTE bytes[4096];
    DWORD size;
    if (!ReadFile(file, bytes, sizeof bytes, &size, NULL) || size == sizeof bytes) return 8;
    CloseHandle(file);
    const BYTE *end = font_end_code(bytes, FALSE);
    static const WCHAR line[] = L"\x3042\x304a\x3002";
    static const RECT position = {80, 4, 110, 20};
    return end && layout_lookup(line, end, NULL, &position) ? 0 : 9;
}

static int render_case(const BYTE *bytes, struct font_display *display)
{
    BOOL prewarm = GetFileAttributesA("text-hook-host-cmap-prewarm") != INVALID_FILE_ATTRIBUTES;
    const BYTE *end = font_end_code(bytes, prewarm);
    if (!end) return 3;
    static const WCHAR line[] = L"\x3042\x3044\x3002";
    static const WCHAR second[] = L"\x3042\x3046\x3002";
    static const WCHAR third[] = L"\x3042\x3048\x3002";
    static const WCHAR *object;
    static const RECT positions[] = {{4, 4, 34, 20}, {4, 24, 34, 40}, {4, 44, 34, 60}};
    set_line(line, &object, &positions[0]);
    if (!layout_lookup(object, end, &object, &positions[0])) return 4;
    BOOL draw = !display && GetFileAttributesA("text-hook-guest-only") == INVALID_FILE_ATTRIBUTES;
    HWND window = NULL;
    HDC dc = NULL;
    if (draw) {
        window = CreateWindowExW(0, L"STATIC", L"", WS_POPUP | WS_VISIBLE,
                                 0, 0, 200, 120, NULL, NULL, NULL, NULL);
        dc = GetDC(window);
        if (!window || !dc) return 5;
    }
    const WCHAR *lines[] = {line, second, third};
    for (unsigned i = 0; i < ARRAYSIZE(lines); ++i) {
        if (i != 0) {
            set_line(lines[i], &object, &positions[i]);
            if (!layout_lookup(object, end, &object, &positions[i])) return 6;
        }
        if (display && !rasterize_line(display, bytes, object, &positions[i])) return 7;
        if (draw && !TextOutW(dc, 4, positions[i].top, object, 3)) return 7;
        if (i == 1 || display) Sleep(1);
    }
    if (draw) {
        GdiFlush();
        ReleaseDC(window, dc);
        DestroyWindow(window);
    }
    return fresh_font_lookup();
}

static int display_font(const BYTE *font, BOOL scan);

static int font_case(HANDLE file)
{
    static BYTE bytes[4096];
    DWORD size;
    if (!ReadFile(file, bytes, sizeof bytes, &size, NULL) || size == sizeof bytes) return 1;
    CloseHandle(file);
    if (GetFileAttributesA("text-hook-host-cmap-prewarm") != INVALID_FILE_ATTRIBUTES)
        return display_font(bytes, FALSE);
    return render_case(bytes, NULL);
}

static int display_font(const BYTE *font, BOOL scan)
{
    struct font_display display = {0};
    display.module = LoadLibraryW(L"d3d9.dll");
    if (!display.module) return 13;
    __typeof__(&Direct3DCreate9) create = (void *)GetProcAddress(display.module, "Direct3DCreate9");
    display.d3d = create ? create(D3D_SDK_VERSION) : NULL;
    display.window = CreateWindowExW(0, L"STATIC", L"", WS_POPUP | WS_VISIBLE,
                                    0, 0, 128, 64, NULL, NULL, NULL, NULL);
    D3DPRESENT_PARAMETERS params = {0};
    params.Windowed = TRUE;
    params.SwapEffect = D3DSWAPEFFECT_DISCARD;
    params.hDeviceWindow = display.window;
    if (!display.d3d || !display.window ||
        FAILED(IDirect3D9_CreateDevice(display.d3d, 0, D3DDEVTYPE_HAL, display.window,
                                       D3DCREATE_SOFTWARE_VERTEXPROCESSING, &params, &display.device)))
        return 13;
    if (scan) {
        IDirect3DVertexBuffer9 *buffer;
        void *mapped;
        if (FAILED(IDirect3DDevice9_CreateVertexBuffer(display.device, 64, D3DUSAGE_WRITEONLY, 0,
                                                   D3DPOOL_DEFAULT, &buffer, NULL)) ||
            FAILED(IDirect3DVertexBuffer9_Lock(buffer, 0, 0, &mapped, 0)) ||
            FAILED(IDirect3DVertexBuffer9_Unlock(buffer))) return 13;
        IDirect3DVertexBuffer9_Release(buffer);
    }
    D3DSURFACE_DESC desc;
    if (FAILED(IDirect3DDevice9_GetBackBuffer(display.device, 0, 0,
                                             D3DBACKBUFFER_TYPE_MONO, &display.back)) ||
        FAILED(IDirect3DSurface9_GetDesc(display.back, &desc)) ||
        FAILED(IDirect3DDevice9_CreateOffscreenPlainSurface(display.device, 48, 16, desc.Format,
                                                           D3DPOOL_SYSTEMMEM, &display.stage, NULL)))
        return 15;
    int result = render_case(font, &display);
    IDirect3DSurface9_Release(display.stage);
    IDirect3DSurface9_Release(display.back);
    IDirect3DDevice9_Release(display.device);
    IDirect3D9_Release(display.d3d);
    DestroyWindow(display.window);
    FreeLibrary(display.module);
    return result;
}

static int compressed_font_case(HANDLE file)
{
    static BYTE packed[8192];
    DWORD size;
    if (!ReadFile(file, packed, sizeof packed, &size, NULL) || size % 2 || size == sizeof packed)
        return 10;
    CloseHandle(file);
    BYTE *font = VirtualAlloc(NULL, 4096, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    if (!font) return 11;
    unsigned expanded = 0;
    for (unsigned i = 0; i < size; i += 2) {
        if (expanded + packed[i] > 4096) return 12;
        memset(font + expanded, packed[i + 1], packed[i]);
        expanded += packed[i];
    }
    return display_font(font, TRUE);
}

int main(void)
{
    if (GetFileAttributesA("text-hook-host-embedded") != INVALID_FILE_ATTRIBUTES) {
        BYTE *font = VirtualAlloc(NULL, 4096, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
        if (!font) return 14;
        memcpy(font, embedded_font, embedded_font_end - embedded_font);
        return display_font(font, TRUE);
    }
    HANDLE packed = CreateFileA("text-hook-font.rle", GENERIC_READ, FILE_SHARE_READ, NULL,
                               OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (packed != INVALID_HANDLE_VALUE) return compressed_font_case(packed);
    HANDLE font = CreateFileA("text-hook-font.otf", GENERIC_READ, FILE_SHARE_READ, NULL,
                              OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (font != INVALID_HANDLE_VALUE) return font_case(font);
    Sleep(1);
    show("Hi");
    show_name("Aki");
    present();
    show("there");
    present();
    return 0;
}
