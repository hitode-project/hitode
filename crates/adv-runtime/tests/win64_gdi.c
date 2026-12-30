/* Win64 Wine GDI probe. Build:
 *   win64_gdi.exe
 * Draws through GDI and writes wine64-gdi.txt. The PE is hashed; its
 * Windows exit is not frozen until those exact bytes run once on native
 * Windows x64.
 */
#include <windows.h>

int main(void) {
    HDC dc = CreateCompatibleDC(0);
    HANDLE file;
    DWORD written = 0;
    if (!dc || !PatBlt(dc, 0, 0, 8, 8, PATCOPY)) {
        return 2;
    }
    file = CreateFileA("wine64-gdi.txt", GENERIC_WRITE, 0, 0, CREATE_ALWAYS,
                       FILE_ATTRIBUTE_NORMAL, 0);
    if (file != INVALID_HANDLE_VALUE) {
        WriteFile(file, "gdi", 3, &written, 0);
        CloseHandle(file);
    }
    DeleteDC(dc);
    return written == 3 ? 0 : 1;
}
