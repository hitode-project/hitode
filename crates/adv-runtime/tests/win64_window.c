/* A visible window painted by win32u and driven through the display fd. */
#include <windows.h>

#ifdef PROBE_D3D9
#include <d3d9.h>

/* With `keep` the device goes on showing the frame. */
static int present(HWND hwnd, D3DCOLOR color, BOOL keep)
{
    IDirect3D9 *api = Direct3DCreate9(D3D_SDK_VERSION);
    IDirect3DDevice9 *device;
    D3DPRESENT_PARAMETERS params = {
        .BackBufferWidth = 320, .BackBufferHeight = 200,
        .BackBufferFormat = D3DFMT_X8R8G8B8, .BackBufferCount = 1,
        .SwapEffect = D3DSWAPEFFECT_DISCARD, .hDeviceWindow = hwnd,
        .Windowed = TRUE, .PresentationInterval = D3DPRESENT_INTERVAL_IMMEDIATE,
    };
    if (!keep) params.Flags = D3DPRESENTFLAG_LOCKABLE_BACKBUFFER;
    if (!api) return 11;
    if (FAILED(IDirect3D9_CreateDevice(api, 0, D3DDEVTYPE_HAL, hwnd,
               D3DCREATE_SOFTWARE_VERTEXPROCESSING, &params, &device))) return 12;
    if (FAILED(IDirect3DDevice9_Clear(device, 0, NULL, D3DCLEAR_TARGET, color, 1, 0))) return 13;
    if (!keep) {
        IDirect3DSurface9 *back;
        HDC dc = (HDC)(UINT_PTR)-1;
        if (FAILED(IDirect3DDevice9_GetBackBuffer(device, 0, 0, D3DBACKBUFFER_TYPE_MONO, &back))) return 21;
        if (FAILED(IDirect3DSurface9_GetDC(back, &dc)) || !dc || (UINT_PTR)dc >> 32) return 22;
        if (GetPixel(dc, 37, 19) != RGB(165, 29, 103)) return 23;
        if (SetPixel(dc, 37, 19, RGB(17, 93, 221)) != RGB(17, 93, 221)) return 24;
        RECT fill = { 100, 60, 144, 104 };
        SetBkColor(dc, RGB(23, 171, 83));
        if (!ExtTextOutW(dc, 102, 62, ETO_OPAQUE, &fill, L"A", 1, NULL) ||
            GetPixel(dc, 100, 60) != RGB(23, 171, 83)) return 32;
        if (FAILED(IDirect3DSurface9_ReleaseDC(back, dc))) return 25;
        if (GetObjectType(dc)) return 26;
        IDirect3DSurface9_Release(back);
    }
    if (FAILED(IDirect3DDevice9_Present(device, NULL, NULL, NULL, NULL))) return 14;
    if (keep) return 0;
    IDirect3DDevice9_Release(device);
    IDirect3D9_Release(api);
    return 0;
}

/* Direct3D draws both windows before anything else does, one over the other. */
static int unpainted(void)
{
    WNDCLASSW cls = { .lpfnWndProc = DefWindowProcW, .hInstance = GetModuleHandleW(NULL),
                      .lpszClassName = L"Unpainted" };
    if (!RegisterClassW(&cls)) return 1;
    HWND base = CreateWindowW(cls.lpszClassName, L"Base", WS_POPUP | WS_VISIBLE,
                              20, 30, 320, 200, NULL, NULL, cls.hInstance, NULL);
    int result = present(base, D3DCOLOR_XRGB(165, 29, 103), TRUE);
    if (result) return result;
    HWND over = CreateWindowW(cls.lpszClassName, L"Over", WS_POPUP | WS_VISIBLE,
                              60, 60, 100, 80, base, NULL, cls.hInstance, NULL);
    result = present(over, D3DCOLOR_XRGB(12, 200, 90), TRUE);
    return result ? 20 + result : 0;
}
#endif

static int indexed_text(HDC dc, HFONT font)
{
    struct { BITMAPINFOHEADER header; RGBQUAD palette[256]; } info = {
        .header = { .biSize = sizeof(BITMAPINFOHEADER), .biWidth = 32, .biHeight = -32,
                    .biPlanes = 1, .biBitCount = 8 },
        .palette = { [7] = { 255, 255, 255, 0 } }
    };
    HDC memory = CreateCompatibleDC(dc);
    BYTE *bits;
    HBITMAP bitmap = CreateDIBSection(dc, (BITMAPINFO *)&info, DIB_RGB_COLORS,
                                      (void **)&bits, NULL, 0);
    if (!bitmap || !memory) return 33;
    HGDIOBJ old_bitmap = SelectObject(memory, bitmap);
    HGDIOBJ old_font = SelectObject(memory, font);
    SetTextColor(memory, RGB(255, 255, 255));
    SetBkColor(memory, RGB(0, 0, 0));
    memset(bits, 19, 32 * 32);
    RECT clip = { 0, 0, 30, 32 };
    if (!ExtTextOutW(memory, 0, 0, ETO_IGNORELANGUAGE | ETO_CLIPPED | ETO_OPAQUE,
                     &clip, L"A", 1, NULL) || !GdiFlush()) return 34;
    int ink = 0;
    for (int i = 0; i < 32 * 32; i++) {
        if (i % 32 >= 30) {
            if (bits[i] != 19) return 35;
        } else if (bits[i] == 7) ink++;
        else if (bits[i]) return 36;
    }
    WORD glyphs[2];
    INT steps[] = { 15, 3, 14, 0 };
    SetTextAlign(memory, TA_BASELINE);
    if (GetGlyphIndicesW(memory, L"AB", 2, glyphs, 0) != 2 ||
        !ExtTextOutW(memory, 1, 25, ETO_GLYPH_INDEX | ETO_PDY, NULL, glyphs, 2, steps) ||
        !GdiFlush()) return 43;
    /* A transform and an application clip must reach Wine together with lpDx. */
    memset(bits, 19, 32 * 32);
    SetBkColor(memory, RGB(255, 255, 255));
    if (!SetViewportOrgEx(memory, 9, 5, NULL) ||
        IntersectClipRect(memory, 2, 2, 8, 9) == ERROR ||
        !ExtTextOutW(memory, 0, 25, ETO_OPAQUE, &clip, L"A", 1, steps) ||
        !GdiFlush()) return 44;
    if (bits[7 * 32 + 11] != 7 || bits[7 * 32 + 10] != 19 || bits[5 * 32 + 9] != 19)
        return 45;
    SelectObject(memory, old_font);
    SelectObject(memory, old_bitmap);
    DeleteObject(bitmap);
    DeleteDC(memory);
    return ink && ink < 30 * 32 ? 0 : 37;
}

// spec: WINE-IN-2 NT-FILE-3
static unsigned received;
static HANDLE mouse, keyboard;

static int register_input(HWND hwnd)
{
    RAWINPUTDEVICE devices[] = {{1, 2, 0, hwnd}, {1, 6, 0, hwnd}};
    RAWINPUTDEVICELIST list[8];
    UINT count = ARRAYSIZE(list);
    if (!RegisterRawInputDevices(devices, 2, sizeof(*devices))) return 19;
    count = GetRawInputDeviceList(list, &count, sizeof(*list));
    if (count == (UINT)-1) return 20;
    for (UINT i = 0; i < count; ++i) {
        if (list[i].dwType == RIM_TYPEMOUSE) mouse = list[i].hDevice;
        if (list[i].dwType == RIM_TYPEKEYBOARD) keyboard = list[i].hDevice;
    }
    if (!mouse || !keyboard || mouse == keyboard) return 21;
    if (IsMouseInPointerEnabled()) return 38;
    if (!EnableMouseInPointer(TRUE)) return 39;
    if (!IsMouseInPointerEnabled()) return 40;
    SetLastError(0);
    if (EnableMouseInPointer(FALSE) || GetLastError() != ERROR_ACCESS_DENIED) return 41;
    if (!EnableMouseInPointer(TRUE)) return 42;
    return 0;
}

static int CALLBACK count_font(const LOGFONTW *font, const TEXTMETRICW *metrics,
                               DWORD type, LPARAM param)
{
    const ENUMLOGFONTEXW *entry = (const ENUMLOGFONTEXW *)font;
    if (!font->lfFaceName[0] || !entry->elfScript[0] || metrics->tmHeight <= 0 ||
        type != TRUETYPE_FONTTYPE || font->lfCharSet != SHIFTJIS_CHARSET) return 0;
    return ++*(int *)param < 2;
}

static LRESULT CALLBACK proc(HWND hwnd, UINT msg, WPARAM w, LPARAM l)
{
    switch (msg) {
    case WM_NCCREATE:
        if (((CREATESTRUCTW *)l)->style != (WS_POPUP | WS_VISIBLE)) ExitProcess(7);
        break;
    case WM_PAINT: {
        PAINTSTRUCT paint;
        HDC dc = BeginPaint(hwnd, &paint);
        RECT rect;
        GetClientRect(hwnd, &rect);
        HBRUSH brush = CreateSolidBrush(RGB(42, 87, 133));
        FillRect(dc, &rect, brush);
        DeleteObject(brush);
        EndPaint(hwnd, &paint);
        return 0;
    }
    case WM_INPUT: {
        RAWINPUT input;
        UINT size = sizeof(input);
        if (GetRawInputData((HRAWINPUT)l, RID_INPUT, &input, &size, sizeof(input.header)) == (UINT)-1)
            ExitProcess(22);
        if (input.header.dwType == RIM_TYPEKEYBOARD && input.header.hDevice == keyboard &&
            input.data.keyboard.MakeCode == 0x1d) received |= 16;
        if (input.header.dwType == RIM_TYPEMOUSE && input.header.hDevice == mouse &&
            (input.data.mouse.usButtonFlags & RI_MOUSE_LEFT_BUTTON_DOWN)) received |= 32;
        break;
    }
    case WM_KEYDOWN:
        if (w == VK_CONTROL) received |= 1;
        break;
    case WM_CHAR:
        if (w == L'Z') received |= 2;
        break;
    case WM_LBUTTONDOWN:
        received |= 4;
        break;
    case WM_LBUTTONUP:
        received |= 8;
        break;
    case WM_POINTERUPDATE: {
        POINTER_INPUT_TYPE type = 0;
        UINT flags = HIWORD(w);
        if (LOWORD(w) == 1 && GetPointerType(1, &type) && type == PT_MOUSE &&
            (flags & POINTER_MESSAGE_FLAG_INRANGE) &&
            (short)LOWORD(l) == 33 && (short)HIWORD(l) == 47)
            received |= 64;
        break;
    }
    case WM_POINTERDOWN: {
        UINT flags = HIWORD(w);
        if (LOWORD(w) == 1 &&
            (flags & (POINTER_MESSAGE_FLAG_INRANGE | POINTER_MESSAGE_FLAG_INCONTACT |
                      POINTER_MESSAGE_FLAG_FIRSTBUTTON)) ==
            (POINTER_MESSAGE_FLAG_INRANGE | POINTER_MESSAGE_FLAG_INCONTACT |
             POINTER_MESSAGE_FLAG_FIRSTBUTTON) &&
            (short)LOWORD(l) == 33 && (short)HIWORD(l) == 47)
            received |= 128;
        break;
    }
    case WM_POINTERUP: {
        UINT flags = HIWORD(w);
        if (LOWORD(w) == 1 && (flags & POINTER_MESSAGE_FLAG_INRANGE) &&
            !(flags & (POINTER_MESSAGE_FLAG_INCONTACT | POINTER_MESSAGE_FLAG_FIRSTBUTTON)) &&
            (short)LOWORD(l) == 33 && (short)HIWORD(l) == 47)
            received |= 256;
        break;
    }
    case WM_POINTERWHEEL:
        if (LOWORD(w) == 1 && (short)HIWORD(w) == 120 &&
            (short)LOWORD(l) == 33 && (short)HIWORD(l) == 47)
            received |= 512;
        break;
    }
    if (received == 1023) PostQuitMessage(0);
    return DefWindowProcW(hwnd, msg, w, l);
}

int main(int argc, char **argv)
{
#ifdef PROBE_D3D9
    if (argc == 2 && !strcmp(argv[1], "unpainted")) return unpainted();
#endif
    /* After launcher handoff, keep a windowless helper alive past WM_QUIT. */
    if (argc == 3) {
        WCHAR path[MAX_PATH], command[] = L"window.exe hidden";
        STARTUPINFOW startup = { .cb = sizeof(startup) };
        PROCESS_INFORMATION helper;
        GetModuleFileNameW(NULL, path, MAX_PATH);
        wcscpy(wcsrchr(path, L'\\') + 1, L"window.exe");
        if (!CreateProcessW(path, command, NULL, NULL, FALSE, 0, NULL, NULL, &startup, &helper))
            return 1000 + GetLastError();
        CloseHandle(helper.hThread);
        CloseHandle(helper.hProcess);
    }
    WNDCLASSW cls = { .lpfnWndProc = proc, .hInstance = GetModuleHandleW(NULL),
                      .lpszClassName = L"WindowProbe" };
    if (!RegisterClassW(&cls)) return 1;
    HWND hwnd = CreateWindowW(cls.lpszClassName, L"Window", WS_POPUP | WS_VISIBLE,
                              20, 30, 320, 200, NULL, NULL, cls.hInstance, NULL);
    if (!hwnd) return 2;
    if (!GetModuleHandleW(L"wineadv.drv")) return 3;
    if (!IsWindowVisible(hwnd)) return 5;
    if (!LoadLibraryW(L"wineadvaudio.drv")) return 6;
    HDC dc = GetDC(hwnd);
    LOGFONTW query = { .lfCharSet = SHIFTJIS_CHARSET };
    int count = 0;
    EnumFontFamiliesExW(dc, &query, count_font, (LPARAM)&count, 0);
    if (!count) return 27;
    wcscpy(query.lfFaceName, L"MS Gothic");
    count = 0;
    EnumFontFamiliesExW(dc, &query, count_font, (LPARAM)&count, 0);
    if (!count) return 28;
    HFONT font = CreateFontW(-24, 0, 0, 0, FW_NORMAL, FALSE, FALSE, FALSE, SHIFTJIS_CHARSET,
                             OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, DEFAULT_QUALITY,
                             DEFAULT_PITCH, L"MS Gothic");
    HGDIOBJ previous = SelectObject(dc, font);
    TEXTMETRICW tm;
    SIZE size;
    WCHAR face[LF_FACESIZE];
    WORD glyphs[2];
    if (!GetTextMetricsW(dc, &tm) || tm.tmHeight <= 0) return 8;
    if (!GetTextExtentPoint32W(dc, L"\x6f22\x5b57", 2, &size) || size.cx <= 0 || size.cy <= 0) return 9;
    if (!GetTextFaceW(dc, LF_FACESIZE, face) || !face[0]) return 10;
    if (GetGlyphIndicesW(dc, L"\x6f22\x5b57", 2, glyphs, 0) != 2) return 15;
    MAT2 identity = { .eM11.value = 1, .eM22.value = 1 };
    GLYPHMETRICS gm;
    BYTE pixels[4096] = {0};
    DWORD bytes = GetGlyphOutlineW(dc, L'A', GGO_BITMAP, &gm, 0, NULL, &identity);
    if (!bytes || bytes > sizeof(pixels) || !gm.gmBlackBoxX || !gm.gmBlackBoxY) return 29;
    if (GetGlyphOutlineW(dc, L'A', GGO_BITMAP, &gm, bytes, pixels, &identity) != bytes) return 30;
    DWORD i = 0;
    while (i < bytes && !pixels[i]) i++;
    if (i == bytes) return 31;
    int result = indexed_text(dc, font);
    if (result) return result;
    if (!ExtTextOutW(dc, 5, 6, ETO_IGNORELANGUAGE, NULL, L"W", 1, NULL)) return 46;
    SetTextCharacterExtra(dc, 3);
    SIZE spaced;
    if (!GetTextExtentPoint32W(dc, L"\x6f22\x5b57", 2, &spaced) || spaced.cx != size.cx + 6) return 16;
    SetTextCharacterExtra(dc, 0);
    if (!GetTextExtentPoint32W(dc, L"A B C", 5, &size)) return 17;
    SetTextJustification(dc, 7, 2);
    if (!GetTextExtentPoint32W(dc, L"A B C", 5, &spaced) || spaced.cx != size.cx + 7) return 18;
    SetTextJustification(dc, 0, 0);
    SelectObject(dc, previous);
    DeleteObject(font);
    ReleaseDC(hwnd, dc);
    int error = register_input(hwnd);
    if (error) return error;
    UpdateWindow(hwnd);
    MSG msg;
    while (GetMessageW(&msg, NULL, 0, 0) > 0) {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    if (received != 1023) return 4;
#ifdef PROBE_D3D9
    return present(hwnd, D3DCOLOR_XRGB(165, 29, 103), FALSE);
#else
    return 0;
#endif
}
