/* Win64 Wine session probe. Build:
 *   win64_wine.exe
 * Writes wine64-probe.txt and exits. The PE is hashed; its Windows exit is
 * not frozen until those exact bytes run once on native Windows x64.
 */
#include <windows.h>

int main(void) {
    HANDLE file = CreateFileA("wine64-probe.txt", GENERIC_WRITE, 0, 0, CREATE_ALWAYS,
                              FILE_ATTRIBUTE_NORMAL, 0);
    DWORD written = 0;
    if (file != INVALID_HANDLE_VALUE) {
        WriteFile(file, "ok", 2, &written, 0);
        CloseHandle(file);
    }
    return written == 2 ? 0 : 1;
}
