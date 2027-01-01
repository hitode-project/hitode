/* Build at both widths. The parts of Windows that a program finds through the
 * registry or a system module, on a prefix that either width set up. */
#define COBJMACROS
#include <initguid.h>
#include <windows.h>
#include <d3d9.h>
#include <dshow.h>
#include <mmdeviceapi.h>
#include <audioclient.h>
#include <evr.h>
#include <stdio.h>

DEFINE_GUID(CLSID_Presenter, 0xfa10746c, 0x9b63, 0x4b6c, 0xbc, 0x49, 0xfc, 0x30, 0x0e, 0xa5, 0xf2, 0x56);

static int audio(void)
{
    IMMDeviceEnumerator *devices = NULL;
    IMMDevice *device = NULL;
    IAudioClient *client = NULL;
    WAVEFORMATEX *format = NULL;
    if (FAILED(CoCreateInstance(&CLSID_MMDeviceEnumerator, NULL, CLSCTX_INPROC_SERVER,
                                &IID_IMMDeviceEnumerator, (void **)&devices))) return 10;
    if (FAILED(IMMDeviceEnumerator_GetDefaultAudioEndpoint(devices, eRender, eConsole, &device)))
        return 11;
    if (FAILED(IMMDevice_Activate(device, &IID_IAudioClient, CLSCTX_INPROC_SERVER, NULL,
                                  (void **)&client))) return 12;
    if (FAILED(IAudioClient_GetMixFormat(client, &format)) || !format->nSamplesPerSec) return 13;
    CoTaskMemFree(format);
    IAudioClient_Release(client);
    IMMDevice_Release(device);
    IMMDeviceEnumerator_Release(devices);
    return 0;
}

static int media(void)
{
    IGraphBuilder *graph = NULL;
    IBaseFilter *renderer = NULL;
    if (FAILED(CoCreateInstance(&CLSID_FilterGraph, NULL, CLSCTX_INPROC_SERVER,
                                &IID_IGraphBuilder, (void **)&graph))) return 20;
    if (FAILED(CoCreateInstance(&CLSID_Presenter, NULL, CLSCTX_INPROC_SERVER,
                                &IID_IBaseFilter, (void **)&renderer))) return 21;
    if (FAILED(IGraphBuilder_AddFilter(graph, renderer, L"video"))) return 22;
    IBaseFilter_Release(renderer);
    IGraphBuilder_Release(graph);
    return 0;
}

static int graphics(void)
{
    IDirect3D9 *d3d = Direct3DCreate9(D3D_SDK_VERSION);
    D3DADAPTER_IDENTIFIER9 id;
    if (!d3d) return 30;
    if (FAILED(IDirect3D9_GetAdapterIdentifier(d3d, 0, 0, &id))) return 31;
    IDirect3D9_Release(d3d);

    BITMAPINFO info = { { sizeof(info.bmiHeader), 64, -32, 1, 32, BI_RGB } };
    DWORD *pixels = NULL, inked = 0;
    HDC dc = CreateCompatibleDC(NULL);
    HBITMAP bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, (void **)&pixels, NULL, 0);
    if (!dc || !bitmap) return 32;
    SelectObject(dc, bitmap);
    RECT box = { 0, 0, 8, 8 };
    TEXTMETRICW metrics = { 0 };
    SIZE extent = { 0 };
    if (!FillRect(dc, &box, GetStockObject(WHITE_BRUSH))) return 33;
    SelectObject(dc, CreateFontW(16, 0, 0, 0, FW_NORMAL, 0, 0, 0, DEFAULT_CHARSET, 0, 0, 0, 0, L"Tahoma"));
    if (!GetTextMetricsW(dc, &metrics) || !metrics.tmHeight) return 34;
    if (!GetTextExtentPoint32W(dc, L"Wine", 4, &extent) || !extent.cx) return 35;
    GdiFlush();
    for (int i = 0; i < 64 * 32; ++i) inked += (pixels[i] & 0xffffff) != 0;
    DeleteDC(dc);
    DeleteObject(bitmap);
    return inked == 64 ? 0 : 36;
}

/* Each width keeps a count of its own, as games keep their saves. */
static int count(void)
{
    HKEY key;
    DWORD runs = 0, size = sizeof(runs);
    if (RegCreateKeyExW(HKEY_LOCAL_MACHINE, L"Software\\Studio\\Parts", 0, NULL, 0,
                        KEY_READ | KEY_WRITE, NULL, &key, NULL)) return 40;
    RegQueryValueExW(key, L"Runs", NULL, NULL, (BYTE *)&runs, &size);
    ++runs;
    if (RegSetValueExW(key, L"Runs", 0, REG_DWORD, (const BYTE *)&runs, sizeof(runs))) return 41;
    RegCloseKey(key);
    return 100 + runs;
}

int main(void)
{
    WCHAR folder[MAX_PATH];
    if (!ExpandEnvironmentStringsW(L"%ProgramFiles%", folder, MAX_PATH) ||
        lstrcmpiW(folder, sizeof(void *) == 8 ? L"C:\\Program Files"
                                              : L"C:\\Program Files (x86)")) return 1;
    if (FAILED(CoInitializeEx(NULL, COINIT_MULTITHREADED))) return 2;
    int result = audio();
    if (!result) result = media();
    if (!result) result = graphics();
    CoUninitialize();
    return result ? result : count();
}
