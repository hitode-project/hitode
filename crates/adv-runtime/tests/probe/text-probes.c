/* Authored text probe oracle (EXEC-PROBE-1, WINE-UNIX-15).
 * `show` loads the submitted string's address right after its marker.
 * `present` marks the first logical display frame for each sentence.
 * With the authored font present, learn a layout call and its text setter.
 * Neither marker requires input. Exits with 0.
 * Build: i686-w64-mingw32-gcc -O2 -Wall text-probes.c -o text-probes.exe -lgdi32 -luser32 */
#include <windows.h>

__asm__(".text\n"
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

static DWORD big_word(const BYTE *bytes)
{
    return ((DWORD)bytes[0] << 24) | ((DWORD)bytes[1] << 16) | ((DWORD)bytes[2] << 8) | bytes[3];
}

static const BYTE *font_end_code(const BYTE *bytes)
{
    DWORD tables = (bytes[4] << 8) | bytes[5];
    for (DWORD i = 0; i < tables; ++i) {
        const BYTE *table = bytes + 12 + i * 16;
        if (big_word(table) == 0x636d6170) {
            const BYTE *cmap = bytes + big_word(table + 8);
            const BYTE *format4 = cmap + big_word(cmap + 8);
            /* The parser reads the format before the string exists. */
            if (*(volatile const BYTE *)(format4 + 1) == 4) return format4 + 16;
        }
    }
    return NULL;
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
    const BYTE *end = font_end_code(bytes);
    static const WCHAR line[] = L"\x3042\x304a\x3002";
    static const RECT position = {80, 4, 110, 20};
    return end && layout_lookup(line, end, NULL, &position) ? 0 : 9;
}

static int font_case(HANDLE file)
{
    static BYTE bytes[4096];
    DWORD size;
    if (!ReadFile(file, bytes, sizeof bytes, &size, NULL) || size == sizeof bytes) return 1;
    CloseHandle(file);
    const BYTE *end = font_end_code(bytes);
    if (!end) return 3;
    static const WCHAR line[] = L"\x3042\x3044\x3002";
    static const WCHAR second[] = L"\x3042\x3046\x3002";
    static const WCHAR third[] = L"\x3042\x3048\x3002";
    static const WCHAR *object;
    static const RECT positions[] = {{4, 4, 34, 20}, {4, 24, 34, 40}, {4, 44, 34, 60}};
    set_line(line, &object, &positions[0]);
    if (!layout_lookup(object, end, &object, &positions[0])) return 4;
    BOOL draw = GetFileAttributesA("text-hook-guest-only") == INVALID_FILE_ATTRIBUTES;
    HWND window = NULL;
    HDC dc = NULL;
    if (draw) {
        window = CreateWindowExW(0, L"STATIC", L"", WS_POPUP | WS_VISIBLE,
                                 0, 0, 200, 120, NULL, NULL, NULL, NULL);
        dc = GetDC(window);
        if (!window || !dc || !TextOutW(dc, 4, 4, object, 3)) return 5;
    }
    set_line(second, &object, &positions[1]);
    if (!layout_lookup(object, end, &object, &positions[1]) ||
        (draw && !TextOutW(dc, 4, 24, object, 3))) return 6;
    Sleep(1);
    set_line(third, &object, &positions[2]);
    if (!layout_lookup(object, end, &object, &positions[2]) ||
        (draw && !TextOutW(dc, 4, 44, object, 3))) return 7;
    if (draw) {
        GdiFlush();
        ReleaseDC(window, dc);
        DestroyWindow(window);
    }
    return fresh_font_lookup();
}

int main(void)
{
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
