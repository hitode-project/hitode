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
        "  pushl %ebx\n"
        "  pushl %esi\n"
        "  movl 12(%esp), %esi\n"
        "  movl 20(%esp), %ebx\n"
        "  movzwl (%esi), %eax\n"
        "  movl 16(%esp), %edx\n"
        "  movzwl (%edx), %ecx\n"
        "  rorw $8, %cx\n"
        "  cmpw %ax, %cx\n"
        "  setae %al\n"
        "  movzbl %al, %eax\n"
        "  popl %esi\n"
        "  popl %ebx\n"
        "  ret\n"
        ".globl _set_line\n"
        "_set_line:\n"
        "  movl 4(%esp), %eax\n"
        "  movl 8(%esp), %edx\n"
        "  movl %eax, (%edx)\n"
        "  ret\n");
int show(const char *text);
int show_name(const char *text);
void present(void);
int layout_lookup(const WCHAR *text, const BYTE *end_code, const WCHAR **object);
void set_line(const WCHAR *text, const WCHAR **object);

static DWORD big_word(const BYTE *bytes)
{
    return ((DWORD)bytes[0] << 24) | ((DWORD)bytes[1] << 16) | ((DWORD)bytes[2] << 8) | bytes[3];
}

static int font_case(HANDLE file)
{
    static BYTE bytes[4096];
    DWORD size;
    if (!ReadFile(file, bytes, sizeof bytes, &size, NULL) || size == sizeof bytes) return 1;
    CloseHandle(file);
    const BYTE *cmap = NULL;
    DWORD tables = (bytes[4] << 8) | bytes[5];
    for (DWORD i = 0; i < tables; ++i) {
        const BYTE *table = bytes + 12 + i * 16;
        if (big_word(table) == 0x636d6170) cmap = bytes + big_word(table + 8);
    }
    if (!cmap) return 3;
    const BYTE *format4 = cmap + big_word(cmap + 8);
    /* The parser reads the format before any string is live. */
    if (*(volatile const BYTE *)(format4 + 1) != 4) return 2;
    static const WCHAR line[] = L"\x3042\x3044\x3002";
    static const WCHAR second[] = L"\x3042\x3046\x3002";
    static const WCHAR third[] = L"\x3042\x3048\x3002";
    static const WCHAR *object;
    set_line(line, &object);
    if (!layout_lookup(object, format4 + 16, &object)) return 4;
    HWND window = CreateWindowExW(0, L"STATIC", L"", WS_POPUP | WS_VISIBLE,
                                  0, 0, 200, 120, NULL, NULL, NULL, NULL);
    HDC dc = GetDC(window);
    if (!window || !dc || !TextOutW(dc, 4, 4, object, 3)) return 5;
    set_line(second, &object);
    if (!layout_lookup(object, format4 + 16, &object) ||
        !TextOutW(dc, 4, 24, object, 3)) return 6;
    Sleep(1);
    set_line(third, &object);
    if (!layout_lookup(object, format4 + 16, &object) ||
        !TextOutW(dc, 4, 44, object, 3)) return 7;
    GdiFlush();
    ReleaseDC(window, dc);
    DestroyWindow(window);
    return 0;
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
