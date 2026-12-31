/* Uses of Wine's own modules that a startup does not need. Build at both
 * widths; the 64-bit one starts the other. Arguments are MODE and names of
 * modules: the first is loaded, the second only read, the third a program. */
#define COBJMACROS
#include <initguid.h>
#include <windows.h>
#include <d3d9.h>
#include <stdio.h>

static int load(const char *name)
{
    char path[MAX_PATH];
    HMODULE module = GetModuleHandleA(name);
    if (module) return 10; /* Something loaded it already. */
    module = LoadLibraryA(name);
    if (!module) return 11;
    if (!GetModuleFileNameA(module, path, MAX_PATH)) return 12;
    IMAGE_NT_HEADERS *nt = (void *)((BYTE *)module + ((IMAGE_DOS_HEADER *)module)->e_lfanew);
    if (nt->Signature != IMAGE_NT_SIGNATURE) return 13;
    if (nt->FileHeader.Machine !=
        (sizeof(void *) == 8 ? IMAGE_FILE_MACHINE_AMD64 : IMAGE_FILE_MACHINE_I386)) return 14;
    return 0;
}

static int contents(const char *name)
{
    char path[MAX_PATH], magic[2];
    DWORD count;
    GetSystemDirectoryA(path, MAX_PATH);
    strcat(path, "\\");
    strcat(path, name);
    HANDLE file = CreateFileA(path, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
    if (file == INVALID_HANDLE_VALUE) return 21;
    if (!ReadFile(file, magic, 2, &count, NULL) || count != 2) return 22;
    CloseHandle(file);
    return magic[0] == 'M' && magic[1] == 'Z' ? 0 : 23;
}

static int run(char *command)
{
    STARTUPINFOA si = { .cb = sizeof(si) };
    PROCESS_INFORMATION pi;
    DWORD code;
    if (!CreateProcessA(NULL, command, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi)) return 31;
    if (WaitForSingleObject(pi.hProcess, 60000) != WAIT_OBJECT_0) return 32;
    if (!GetExitCodeProcess(pi.hProcess, &code)) return 33;
    return code;
}

static int graphics(void)
{
    WNDCLASSA cls = { .lpfnWndProc = DefWindowProcA, .hInstance = GetModuleHandleA(NULL),
                      .lpszClassName = "Lazy" };
    if (!RegisterClassA(&cls)) return 41;
    HWND hwnd = CreateWindowA("Lazy", "Lazy", WS_POPUP | WS_VISIBLE, 0, 0, 320, 200,
                              NULL, NULL, cls.hInstance, NULL);
    if (!hwnd) return 42;
    IDirect3D9 *api = Direct3DCreate9(D3D_SDK_VERSION);
    IDirect3DDevice9 *device;
    D3DPRESENT_PARAMETERS params = {
        .BackBufferWidth = 320, .BackBufferHeight = 200, .BackBufferFormat = D3DFMT_X8R8G8B8,
        .BackBufferCount = 1, .SwapEffect = D3DSWAPEFFECT_DISCARD, .hDeviceWindow = hwnd,
        .Windowed = TRUE, .PresentationInterval = D3DPRESENT_INTERVAL_IMMEDIATE,
    };
    if (!api) return 43;
    if (FAILED(IDirect3D9_CreateDevice(api, 0, D3DDEVTYPE_HAL, hwnd,
               D3DCREATE_SOFTWARE_VERTEXPROCESSING, &params, &device))) return 44;
    if (FAILED(IDirect3DDevice9_Clear(device, 0, NULL, D3DCLEAR_TARGET, 0xff336699, 1, 0))) return 45;
    if (FAILED(IDirect3DDevice9_Present(device, NULL, NULL, NULL, NULL))) return 46;
    IDirect3DDevice9_Release(device);
    IDirect3D9_Release(api);
    return 0;
}

int main(int argc, char **argv)
{
    if (argc == 2 && !strcmp(argv[1], "graphics")) return graphics();
    if (argc == 2 && !strcmp(argv[1], "nothing")) return 0;
    if (argc < 4) return 1;
    int result = load(argv[2]);
    if (!result) result = contents(argv[3]);
    if (!result && argc > 4) {
        char command[MAX_PATH] = "";
        for (int i = 4; i < argc; i++) {
            if (i > 4) strcat(command, " ");
            strcat(command, argv[i]);
        }
        result = run(command);
    }
    return result;
}
