/* Win64 Wine input probe. Build:
 *   win64_input.exe
 * Reads keyboard state and writes wine64-input.txt. The PE is hashed; its
 * Windows exit is not frozen until those exact bytes run once on native
 * Windows x64.
 */
#include <windows.h>

int main(void) {
    BYTE keys[256];
    HANDLE file;
    DWORD written = 0;
    if (!GetKeyboardState(keys)) {
        return 2;
    }
    if (GetAsyncKeyState(VK_SPACE) & 0x8000) {
        return 3;
    }
    file = CreateFileA("wine64-input.txt", GENERIC_WRITE, 0, 0, CREATE_ALWAYS,
                       FILE_ATTRIBUTE_NORMAL, 0);
    if (file != INVALID_HANDLE_VALUE) {
        WriteFile(file, "in", 2, &written, 0);
        CloseHandle(file);
    }
    return written == 2 ? 0 : 1;
}
