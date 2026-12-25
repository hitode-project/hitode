/* Authored x86 engine, H-Code and GDI subtitle sources. Present a frame,
 * publish the test function location and wait for the host to set its H-Code.
 * Build: i686-w64-mingw32-gcc -O2 -Wall -fno-omit-frame-pointer -fno-optimize-sibling-calls subtitles.c -o subtitles.exe -lgdi32 -loleaut32 */
#include <windows.h>

static volatile DWORD ready;
static volatile WCHAR result;

__declspec(dllexport) void __cdecl show(const WCHAR *text, int stream)
{
    result = text[stream];
}

static void (__cdecl *volatile draw)(const WCHAR *, int) = show;

typedef int (__attribute__((thiscall)) *Reader)(void *, const char *, void *, unsigned long);

// The upstream dynamic reader uses the parent frame and its next call.
__attribute__((noinline,noclone)) static void outline(HDC dc)
{
    GLYPHMETRICS metrics;
    MAT2 matrix = {{0, 1}, {0, 0}, {0, 0}, {0, 1}};
    GetGlyphOutlineW(dc, 0x3044, GGO_METRICS, &metrics, 0, NULL, &matrix);
}

__attribute__((noinline,noclone)) static void measure(HDC dc)
{
    outline(dc);
}

__attribute__((noinline,noclone,fastcall)) static void emit(unsigned unused, unsigned ch)
{
    result = ch;
}

int main(void)
{
    Reader reader = NULL;
    WCHAR path[MAX_PATH + 13];
    if (!GetModuleFileNameW(NULL, path, MAX_PATH)) return 4;
    wcscpy(wcsrchr(path, L'\\') + 1, L"resident.dll");
    if (GetFileAttributesW(path) != INVALID_FILE_ATTRIBUTES) {
        HMODULE module = LoadLibraryW(path);
        if (!module) return 5;
        reader = (Reader)GetProcAddress(module, "print_text");
        if (!reader) return 6;
    }

    HWND window = CreateWindowW(L"STATIC", L"", WS_POPUP | WS_VISIBLE,
                                0, 0, 320, 200, NULL, NULL, NULL, NULL);
    if (!window) return 8;
    UpdateWindow(window);
    GdiFlush();

    DWORD sites[] = {(DWORD)show - (DWORD)GetModuleHandleW(NULL), (DWORD)&ready};
    DWORD size;
    if (!WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), sites, sizeof sites, &size, NULL))
        return 1;
    while (!ready) Sleep(1);

    BSTR value = SysAllocString(L"\x3072\x3068\x3067");
    if (!value) return 3;
    SysFreeString(value);
    if (reader) {
        int self, data;
        if (!reader(&self, "\x82\xa0\x82\xa2\x82\xa4", &data, 6)) return 7;
    }

    HDC dc = CreateCompatibleDC(NULL);
    if (GetFileAttributesW(L"igs_sample.exe") != INVALID_FILE_ATTRIBUTES) {
        measure(dc);
        emit(0, 0x3042);
    }
    if (GetFileAttributesW(L"RIO.INI") != INVALID_FILE_ATTRIBUTES) {
        static const char line[] = "\x82\xa0\x82\xa2_r\x82\xa4\x82\xa6\x82\xa8";
        SIZE extent;
        GetTextExtentPoint32A(dc, line, sizeof line - 1, &extent);
    }
    HBITMAP bmp = CreateBitmap(256, 64, 1, 32, NULL);
    SelectObject(dc, bmp);
    if (!TextOutW(dc, 0, 0, L"\x3053\x3093\x306b\x3061\x306f", 5))
        return 2;
    draw(L"\x65e5\x672c\x8a9e", 0);
    draw(L"\x65e5\x672c\x8a9e", 0);
    draw(L"\x304b\x306a", 1);

    while (ready == 1) Sleep(1);
    draw(L"\x3042", 0);
    draw(L"\x3044", 0);
    while (ready == 2) Sleep(1);
    draw(L"after", 0);
    return 0;
}
