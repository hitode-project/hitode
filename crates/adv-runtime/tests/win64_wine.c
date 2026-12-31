/* PE32+ startup, file I/O and a front resolved after process attach. */
#define COBJMACROS
#include <windows.h>
#include <dsound.h>

int main(void)
{
    HANDLE file = CreateFileA("wine64-probe.txt", GENERIC_WRITE, 0, NULL,
                              CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
    DWORD written;
    if (file == INVALID_HANDLE_VALUE || !WriteFile(file, "ok", 2, &written, NULL) ||
        written != 2 || !CloseHandle(file)) return 1;

    HMODULE module = LoadLibraryA("dsound.dll");
    if (!module) return 2;
    HRESULT (WINAPI *create)(LPCGUID, LPDIRECTSOUND *, LPUNKNOWN) =
        (void *)GetProcAddress(module, "DirectSoundCreate");
    IDirectSound *sound = NULL;
    if (!create || FAILED(create(NULL, &sound, NULL)) || !sound) return 3;
    IDirectSound_Release(sound);
    FreeLibrary(module);
    return 0;
}
