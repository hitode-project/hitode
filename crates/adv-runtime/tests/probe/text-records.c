/* Authored text record oracle (WINE-UNIX-8): no sample input.
 * Measures without drawing, then draws known lines into a DIB through
 * TextOutW, Shift_JIS ExtTextOutA, a two-line DrawTextW and glyph indices,
 * and fetches one glyph, then has DirectWrite rasterize one glyph of
 * cff.otf. The guest then paints over the line "D" in the DIB's own pixels,
 * which no host call sees. It moves that text: BitBlt to a window, after
 * an unrelated blit that holds no text, AlphaBlend to a second DIB and
 * GetDIBits to a 24-bit buffer, and draws one line straight onto the window.
 * It fills part of the copied text and blits the plain DIB over another.
 * Last the guest copies the DIB's top rows into a third DIB with its own
 * code, 8 pixels right and 2 down, and blits that one.
 * Writes text-records.bin (see `struct out`) and waits for the host.
 * Build: i686-w64-mingw32-gcc -O2 -Wall text-records.c -o text-records.exe -ldwrite -lole32 -luuid -lgdi32 -luser32 */
#define COBJMACROS
#include <windows.h>
#include <initguid.h>
#include <dwrite.h>
#include <dsound.h>
#include "text-phase.h"

static BYTE glyph[8192];
static BYTE converted[160 * 96 * 3];

struct out
{
    DWORD glyph, glyph_bytes;
    DWORD first_index, second_index;
    DWORD hwnd, converted;
    DWORD dwrite_glyph;
};

/* DirectWrite's glyph index for U+3042 in cff.otf, rasterized once. */
static DWORD dwrite_glyph(void)
{
    IDWriteFactory *factory;
    IDWriteFontFile *file;
    IDWriteFontFace *face;
    IDWriteGlyphRunAnalysis *analysis;
    WCHAR path[MAX_PATH];
    GetFullPathNameW(L"cff.otf", MAX_PATH, path, 0);
    if (FAILED(DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED, &IID_IDWriteFactory,
                                   (IUnknown **)&factory)) ||
        FAILED(IDWriteFactory_CreateFontFileReference(factory, path, 0, &file)) ||
        FAILED(IDWriteFactory_CreateFontFace(factory, DWRITE_FONT_FACE_TYPE_CFF, 1, &file, 0,
                                             DWRITE_FONT_SIMULATIONS_NONE, &face)))
        ExitProcess(8);
    UINT32 character = 0x3042;
    UINT16 glyph = 0;
    if (FAILED(IDWriteFontFace_GetGlyphIndices(face, &character, 1, &glyph)) || !glyph)
        ExitProcess(8);
    FLOAT advance = 24;
    DWRITE_GLYPH_RUN run = {face, 24, 1, &glyph, &advance, 0, FALSE, 0};
    if (FAILED(IDWriteFactory_CreateGlyphRunAnalysis(factory, &run, 1.0f, 0,
                                                     DWRITE_RENDERING_MODE_ALIASED,
                                                     DWRITE_MEASURING_MODE_NATURAL, 0, 0,
                                                     &analysis)))
        ExitProcess(8);
    RECT bounds;
    static BYTE alpha[64 * 64];
    if (FAILED(IDWriteGlyphRunAnalysis_GetAlphaTextureBounds(analysis, DWRITE_TEXTURE_ALIASED_1x1,
                                                             &bounds)) ||
        (bounds.right - bounds.left) * (bounds.bottom - bounds.top) > (LONG)sizeof alpha ||
        FAILED(IDWriteGlyphRunAnalysis_CreateAlphaTexture(analysis, DWRITE_TEXTURE_ALIASED_1x1,
                                                          &bounds, alpha, sizeof alpha)))
        ExitProcess(8);
    return glyph;
}

static HDC dib_dc(int width, int height, DWORD **bits)
{
    BITMAPINFO info = {0};
    void *pixels;
    HDC dc = CreateCompatibleDC(0);
    info.bmiHeader.biSize = sizeof info.bmiHeader;
    info.bmiHeader.biWidth = width;
    info.bmiHeader.biHeight = -height;
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    HBITMAP bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &pixels, 0, 0);
    if (!dc || !bitmap) ExitProcess(1);
    SelectObject(dc, bitmap);
    if (bits) *bits = pixels;
    return dc;
}

static __attribute__((noinline)) void show_recall_rows(HDC dc, const WCHAR *const *rows, int x)
{
    for (unsigned i = 0; i < 2; ++i)
        if (!TextOutW(dc, x, 15 + 24 * i, rows[i], lstrlenW(rows[i]))) ExitProcess(42);
}

static void show_recall_frame(HDC visible, HDC drawing, unsigned frame)
{
    if (!BitBlt(visible, 0, 0, 360, 140, drawing, 0, 0, SRCCOPY)) ExitProcess(43);
    GdiFlush();
    text_phase_frame(frame);
    if (!PatBlt(drawing, 0, 0, 360, 140, WHITENESS)) ExitProcess(44);
}

static int recall_case(BOOL append_on_page)
{
    HWND window = CreateWindowExW(0, L"STATIC", L"", WS_POPUP | WS_VISIBLE,
                                  0, 0, 360, 140, NULL, NULL, NULL, NULL);
    HDC visible = GetDC(window), drawing = dib_dc(360, 140, NULL);
    if (!window || !visible) return 45;
    const WCHAR *script[] = {L"The first sentence stays in recall.", L"The second sentence follows it."};
    const WCHAR *dictionary[] = {L"Dictionary entry for the first word.",
                                  L"Dictionary entry for the second word."};
    const WCHAR *history[2];
    if (!PatBlt(drawing, 0, 0, 360, 140, WHITENESS)) return 44;
    for (unsigned i = 0; i < 2; ++i) {
        if (!TextOutW(drawing, 12, 100, script[i], lstrlenW(script[i]))) return 42;
        if (!append_on_page) history[i] = script[i];
        /* The host posts Page Down before it releases this frame. */
        show_recall_frame(visible, drawing, i + 1);
        if (append_on_page) history[i] = script[i];
    }
    show_recall_rows(drawing, history, 20);
    show_recall_frame(visible, drawing, 3);
    for (unsigned i = 0; i < 2; ++i) {
        if (!TextOutW(drawing, 12, 18, dictionary[i], lstrlenW(dictionary[i]))) return 42;
        show_recall_frame(visible, drawing, i + 4);
    }
    show_recall_rows(drawing, dictionary, 20);
    show_recall_frame(visible, drawing, 6);
    ReleaseDC(window, visible);
    DeleteDC(drawing);
    DestroyWindow(window);
    return 0;
}

static int host_case(BOOL paragraph, BOOL blocks)
{
    HWND window = CreateWindowExW(0, L"STATIC", L"", WS_POPUP | WS_VISIBLE,
                                  0, 0, 300, 140, NULL, NULL, NULL, NULL);
    if (!window) return 1;
    HDC dc = GetDC(window);
    if (!dc) return 2;
    HFONT font = CreateFontW(-14, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, 0, 0,
                             ANTIALIASED_QUALITY, 0, L"Arial");
    SelectObject(dc, font);
    SetBkMode(dc, TRANSPARENT);
    if (blocks && !TextOutW(dc, 180, 18, L"Side note", 9)) return 31;
    if (!TextOutW(dc, 14, 70, L"Aki", 3)) return 3;
    const WCHAR *body = blocks
        ? L"This is " L"\xfff9\x672c\xfffa\x307b\x3093\xfffb" L" in the main block."
        : L"The whole synthetic sentence spans one submission.";
    for (int offset = 0; offset < 2; offset++) {
        if (paragraph) {
            RECT rect = {14 + offset, 88 + offset, 205 + offset, 139};
            if (!DrawTextW(dc, body, -1, &rect, DT_WORDBREAK)) return 4;
        } else {
            if (!TextOutW(dc, 14 + offset, 88 + offset, body, lstrlenW(body))) return 5;
        }
    }
    GdiFlush();
    text_phase_frame(1);
    Sleep(1);
    ReleaseDC(window, dc);
    DeleteObject(font);
    DestroyWindow(window);
    return 0;
}

static int control_case(void)
{
    HWND window = CreateWindowExW(0, L"STATIC", L"", WS_POPUP | WS_VISIBLE,
                                  0, 0, 300, 140, NULL, NULL, NULL, NULL);
    HWND label = CreateWindowExW(0, L"STATIC", L"", WS_CHILD | WS_VISIBLE,
                                 12, 96, 200, 28, window, NULL, NULL, NULL);
    if (!window || !label) return 29;
    if (!SetWindowTextW(window, L"Window title") ||
        !SetWindowTextW(label, L"A sentence in a native control.")) return 30;
    UpdateWindow(label);
    text_phase_frame(1);
    Sleep(1);
    return 0;
}

unsigned first_sample(const WCHAR *text, const BYTE *alpha, const RECT *rect);
void submit_glyphs(const WCHAR *text, BYTE *command, const RECT *rect);
__asm__(".text\n"
        ".globl _first_sample\n"
        "_first_sample:\n"
        "  pushl %esi\n"
        "  pushl %edi\n"
        "  movl 12(%esp), %esi\n"
        "  movl 16(%esp), %edx\n"
        "  movl 20(%esp), %edi\n"
        "  movzbl (%edx), %eax\n"
        "  popl %edi\n"
        "  popl %esi\n"
        "  ret\n"
        ".globl _submit_glyphs\n"
        "_submit_glyphs:\n"
        "  movl 4(%esp), %eax\n"
        "  movl 8(%esp), %edx\n"
        "  movl 12(%esp), %ecx\n"
        "  movb $4, 8(%edx)\n"
        "  ret\n");

static void paint_glyph_line(unsigned glyphs, const BYTE *alpha, DWORD *pixels, const RECT *rect,
                             const GLYPHMETRICS *metrics, unsigned sample)
{
    const unsigned stride = (metrics->gmBlackBoxX + 3) & ~3u;
    for (unsigned i = 0; i < glyphs; ++i) {
        for (unsigned y = 0; y < metrics->gmBlackBoxY; ++y) {
            for (unsigned x = 0; x < metrics->gmBlackBoxX; ++x) {
                unsigned coverage = x || y ? alpha[y * stride + x] : sample;
                if (coverage) pixels[(rect->top + y) * 160 + rect->left + i * 19 + x] = ~0u;
            }
        }
    }
}

struct render_queue {
    HANDLE ready, done;
    BYTE *command;
    DWORD *pixels;
    HDC drawing, visible;
    RECT rect;
    GLYPHMETRICS metrics;
};

static DWORD WINAPI render_commands(void *arg)
{
    const struct render_queue *queue = arg;
    for (int frame = -1; frame < 3; ++frame) {
        if (WaitForSingleObject(queue->ready, INFINITE) != WAIT_OBJECT_0) return 32;
        BYTE sample = *(volatile BYTE *)queue->command;
        if (frame >= 0) {
            PatBlt(queue->drawing, 0, 0, 160, 96, BLACKNESS);
            paint_glyph_line(queue->command[8], queue->command, queue->pixels, &queue->rect,
                             &queue->metrics, sample);
            if (!BitBlt(queue->visible, 0, 0, 160, 96, queue->drawing, 0, 0, SRCCOPY)) return 33;
            GdiFlush();
            text_phase_frame(frame + 1);
        }
        SetEvent(queue->done);
    }
    return 0;
}

static int glyph_case(BOOL prewarm, BOOL threaded)
{
    if (!AddFontResourceExW(L"cff.otf", FR_PRIVATE, NULL)) return 24;
    HDC dc = CreateCompatibleDC(NULL);
    HFONT font = CreateFontW(-18, 0, 0, 0, FW_NORMAL, 0, 0, 0, SHIFTJIS_CHARSET, 0, 0,
                             ANTIALIASED_QUALITY, 0, L"ADV Japanese CFF Fixture");
    if (!dc || !font || !SelectObject(dc, font)) return 25;
    DWORD *pixels;
    HDC drawing = dib_dc(160, 96, &pixels);
    HWND window = CreateWindowExW(0, L"STATIC", L"", WS_POPUP | WS_VISIBLE,
                                  0, 0, 160, 96, NULL, NULL, NULL, NULL);
    HDC visible = GetDC(window);
    if (!window || !visible) return 27;
    GLYPHMETRICS metrics;
    MAT2 identity = {{0, 1}, {0, 0}, {0, 0}, {0, 1}};
    DWORD bytes = GetGlyphOutlineW(dc, 0x3042, GGO_GRAY8_BITMAP, &metrics, sizeof glyph, glyph,
                                   &identity);
    if (bytes == GDI_ERROR || !bytes || !metrics.gmBlackBoxX || !metrics.gmBlackBoxY) return 26;
    static BYTE cache[8192];
    if (prewarm) {
        const BYTE *source = glyph;
        BYTE *destination = cache;
        DWORD count = bytes;
        __asm__ volatile ("cld; rep movsb" : "+S" (source), "+D" (destination), "+c" (count) : : "memory");
    }
    const WCHAR *lines[] = {L"\x3042\x3043\x3042\x3043", L"\x3042\x3042\x3043\x3042",
                            L"\x3043\x3042\x3043\x3042"};
    const RECT rect = {4, 55, 80, 75};
    if (threaded) {
        struct render_queue queue = {
            CreateEventW(NULL, FALSE, FALSE, NULL), CreateEventW(NULL, FALSE, FALSE, NULL),
            cache, pixels, drawing, visible, rect, metrics,
        };
        if (!queue.ready || !queue.done) return 34;
        HANDLE renderer = CreateThread(NULL, 0, render_commands, &queue, 0, NULL);
        if (!renderer) return 35;
        for (int step = -1; step < (int)ARRAYSIZE(lines); ++step) {
            if (step >= 0) submit_glyphs(lines[step], cache, &rect);
            if (!SetEvent(queue.ready) || WaitForSingleObject(queue.done, 5000) != WAIT_OBJECT_0)
                return 36;
        }
        DWORD result;
        if (WaitForSingleObject(renderer, 5000) != WAIT_OBJECT_0 ||
            !GetExitCodeThread(renderer, &result)) return 37;
        CloseHandle(renderer);
        CloseHandle(queue.ready);
        CloseHandle(queue.done);
        return result;
    }
    const BYTE *alpha = prewarm ? cache : glyph;
    for (unsigned i = 0; i < ARRAYSIZE(lines); ++i) {
        PatBlt(drawing, 0, 0, 160, 96, BLACKNESS);
        unsigned coverage = first_sample(lines[i], alpha, &rect);
        paint_glyph_line(lstrlenW(lines[i]), alpha, pixels, &rect, &metrics, coverage);
        if (!BitBlt(visible, 0, 0, 160, 96, drawing, 0, 0, SRCCOPY)) return 28;
        GdiFlush();
        text_phase_frame(i + 1);
        Sleep(1);
    }
    return 0;
}

static int audit_gdi_and_audio(void)
{
    BYTE bytes[4096];
    DWORD length, fonts;
    HANDLE file = CreateFileW(L"cff.otf", GENERIC_READ, FILE_SHARE_READ, NULL,
                              OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (file == INVALID_HANDLE_VALUE || !ReadFile(file, bytes, sizeof bytes, &length, NULL)) return 46;
    CloseHandle(file);
    HANDLE memory_font = AddFontMemResourceEx(bytes, length, NULL, &fonts);
    if (!memory_font || !fonts) return 47;
    RemoveFontMemResourceEx(memory_font);

    HWND window = CreateWindowExW(0, L"STATIC", L"", WS_POPUP | WS_VISIBLE,
                                  0, 0, 160, 96, NULL, NULL, NULL, NULL);
    HMODULE library = LoadLibraryW(L"dsound.dll");
    __typeof__(&DirectSoundCreate) create = library ? (void *)GetProcAddress(library, "DirectSoundCreate") : NULL;
    IDirectSound *device;
    IDirectSoundBuffer *voice;
    WAVEFORMATEX format = {WAVE_FORMAT_PCM, 1, 1000, 1000, 1, 8, 0};
    DSBUFFERDESC desc = {0};
    desc.dwSize = sizeof desc;
    desc.dwBufferBytes = 1000;
    desc.lpwfxFormat = &format;
    if (!create || !window || FAILED(create(NULL, &device, NULL)) ||
        FAILED(IDirectSound_SetCooperativeLevel(device, window, DSSCL_NORMAL)) ||
        FAILED(IDirectSound_CreateSoundBuffer(device, &desc, &voice, NULL)) ||
        FAILED(IDirectSoundBuffer_Play(voice, 0, 0, 0)) || FAILED(IDirectSoundBuffer_Stop(voice))) return 48;
    IDirectSoundBuffer_Release(voice);
    IDirectSound_Release(device);
    FreeLibrary(library);
    DestroyWindow(window);

    int out = host_case(TRUE, FALSE);
    return out ? out : glyph_case(FALSE, FALSE);
}

int main(void)
{
    if (GetFileAttributesA("text-hook-host-audit-gdi") != INVALID_FILE_ATTRIBUTES) return audit_gdi_and_audio();
    if (GetFileAttributesA("text-hook-host-recall-display") != INVALID_FILE_ATTRIBUTES) return recall_case(FALSE);
    if (GetFileAttributesA("text-hook-host-recall-page") != INVALID_FILE_ATTRIBUTES) return recall_case(TRUE);
    if (GetFileAttributesA("text-hook-host-out") != INVALID_FILE_ATTRIBUTES) return host_case(FALSE, FALSE);
    if (GetFileAttributesA("text-hook-host-draw") != INVALID_FILE_ATTRIBUTES) return host_case(TRUE, FALSE);
    if (GetFileAttributesA("text-hook-host-blocks") != INVALID_FILE_ATTRIBUTES) return host_case(TRUE, TRUE);
    if (GetFileAttributesA("text-hook-host-control") != INVALID_FILE_ATTRIBUTES) return control_case();
    if (GetFileAttributesA("text-hook-host-glyph") != INVALID_FILE_ATTRIBUTES) return glyph_case(FALSE, FALSE);
    if (GetFileAttributesA("text-hook-host-glyph-copy") != INVALID_FILE_ATTRIBUTES) return glyph_case(TRUE, FALSE);
    if (GetFileAttributesA("text-hook-host-glyph-queue") != INVALID_FILE_ATTRIBUTES) return glyph_case(TRUE, TRUE);
    struct out out;
    DWORD *pixels;
    HDC dc = dib_dc(160, 96, &pixels);
    /* Black text on white, so each glyph's pixels differ from its ground. */
    if (!PatBlt(dc, 0, 0, 160, 96, WHITENESS)) ExitProcess(1);
    HFONT font = CreateFontW(-16, 0, 0, 0, 400, 0, 0, 0, SHIFTJIS_CHARSET, 0, 0,
                             ANTIALIASED_QUALITY, 0, L"MS Gothic");
    if (!font) ExitProcess(1);
    SelectObject(dc, font);
    SetBkMode(dc, TRANSPARENT);

    SIZE size;
    if (!GetTextExtentPoint32W(dc, L"\x3042Z", 2, &size)) ExitProcess(1);
    if (!TextOutW(dc, 2, 2, L"\x3042" L"A", 2)) ExitProcess(1);
    if (!ExtTextOutA(dc, 2, 20, 0, 0, "\x82\xa0" "B", 3, 0)) ExitProcess(1);
    RECT rect = {2, 38, 158, 94};
    if (!DrawTextW(dc, L"C\r\nD", -1, &rect, 0)) ExitProcess(1);
    WORD indices[2];
    /* The two characters share a glyph in the fixture's cmap. */
    WORD aliases[2];
    if (GetGlyphIndicesW(dc, L"\x3042\x3043", 2, aliases, GGI_MARK_NONEXISTING_GLYPHS) != 2 ||
        aliases[0] == 0xffff || aliases[0] != aliases[1])
        ExitProcess(1);
    if (GetGlyphIndicesW(dc, L"\x3042 ", 2, indices, GGI_MARK_NONEXISTING_GLYPHS) != 2 ||
        indices[0] != aliases[0] || indices[1] == 0xffff)
        ExitProcess(1);
    if (!ExtTextOutW(dc, 80, 2, ETO_GLYPH_INDEX, 0, (LPCWSTR)indices, 2, 0)) ExitProcess(1);
    GLYPHMETRICS metrics;
    MAT2 identity = {{0, 1}, {0, 0}, {0, 0}, {0, 1}};
    DWORD bytes = GetGlyphOutlineW(dc, 0x3042, GGO_GRAY8_BITMAP, &metrics, sizeof glyph, glyph,
                                   &identity);
    if (bytes == GDI_ERROR || !bytes) ExitProcess(1);
    out.dwrite_glyph = dwrite_glyph();

    WNDCLASSA cls = {0};
    cls.lpfnWndProc = DefWindowProcA;
    cls.hInstance = GetModuleHandleA(NULL);
    cls.lpszClassName = "text-records";
    if (!RegisterClassA(&cls)) ExitProcess(3);
    HWND hwnd = CreateWindowExA(0, cls.lpszClassName, "text-records", WS_POPUP | WS_VISIBLE, 0, 0,
                                200, 120, NULL, NULL, cls.hInstance, NULL);
    if (!hwnd) ExitProcess(3);
    HDC window = GetDC(hwnd);
    HDC plain = dib_dc(32, 16, 0);
    if (!window || !BitBlt(window, 0, 100, 32, 16, plain, 0, 0, SRCCOPY)) ExitProcess(4);
    if (!BitBlt(window, 10, 4, 160, 96, dc, 0, 0, SRCCOPY)) ExitProcess(4);
    HDC blended = dib_dc(64, 32, 0);
    BLENDFUNCTION half = {AC_SRC_OVER, 0, 128, 0};
    if (!GdiAlphaBlend(blended, 0, 0, 64, 32, dc, 2, 2, 64, 32, half)) ExitProcess(5);
    BITMAPINFO info = {0};
    info.bmiHeader.biSize = sizeof info.bmiHeader;
    info.bmiHeader.biWidth = 160;
    info.bmiHeader.biHeight = -96;
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 24;
    HBITMAP bitmap = GetCurrentObject(dc, OBJ_BITMAP);
    if (GetDIBits(dc, bitmap, 0, 96, converted, &info, DIB_RGB_COLORS) != 96) ExitProcess(6);
    SelectObject(window, font);
    SetBkMode(window, TRANSPARENT);
    if (!TextOutW(window, 4, 104, L"E", 1)) ExitProcess(7);
    RECT filled = {10, 4, 40, 20};
    if (!FillRect(window, &filled, GetStockObject(WHITE_BRUSH))) ExitProcess(8);
    if (!BitBlt(window, 40, 4, 32, 16, plain, 0, 0, SRCCOPY)) ExitProcess(8);
    out.glyph = (DWORD)(UINT_PTR)glyph;
    out.glyph_bytes = bytes;
    out.first_index = indices[0];
    out.second_index = indices[1];
    out.hwnd = (DWORD)(UINT_PTR)hwnd;
    out.converted = (DWORD)(UINT_PTR)converted;
    HANDLE file = CreateFileA("text-records.bin", GENERIC_WRITE, 0, 0, CREATE_ALWAYS, 0, 0);
    DWORD written;
    if (file == INVALID_HANDLE_VALUE || !WriteFile(file, &out, sizeof out, &written, 0) ||
        written != sizeof out)
        ExitProcess(2);
    CloseHandle(file);
    /* Keep the window, and so its surface, until the host has looked. */
    Sleep(INFINITE);
    return 0;
}
