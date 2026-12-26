/* WinMM API-set forwarding through an application-local proxy.
 * Build: i686-w64-mingw32-gcc -O2 -Wall -shared -Wl,--kill-at -DWINMM_PROXY_DLL winmm_proxy.c -o winmm.dll
 * Build: i686-w64-mingw32-gcc -O2 -Wall winmm_proxy.c -o winmm_proxy_probe.exe */
#ifdef WINMM_PROXY_DLL
#define _WINMM_
#endif
#include <windows.h>
#include <stdio.h>

#ifdef WINMM_PROXY_DLL
typedef UINT (WINAPI *get_num_devs_fn)(void);
typedef MMRESULT (WINAPI *wave_open_fn)(LPHWAVEOUT, UINT, LPCWAVEFORMATEX,
                                    DWORD_PTR, DWORD_PTR, DWORD);
typedef MMRESULT (WINAPI *wave_close_fn)(HWAVEOUT);
typedef MMRESULT (WINAPI *time_set_fn)(UINT, UINT, LPTIMECALLBACK, DWORD_PTR, UINT);
typedef MMRESULT (WINAPI *time_kill_fn)(UINT);
typedef UINT (WINAPI *mci_device_id_fn)(LPCWSTR);

static HMODULE contract(const WCHAR *name)
{
    return LoadLibraryW(name);
}

__declspec(dllexport) UINT WINAPI waveOutGetNumDevs(void)
{
    HMODULE module = contract(L"api-ms-win-mm-mme-l1-1-0.dll");
    get_num_devs_fn function = module
        ? (get_num_devs_fn)GetProcAddress(module, "waveOutGetNumDevs") : NULL;
    return function ? function() : (UINT)-1;
}

__declspec(dllexport) MMRESULT WINAPI waveOutOpen(LPHWAVEOUT out, UINT device,
                                                   LPCWAVEFORMATEX format,
                                                   DWORD_PTR callback, DWORD_PTR instance,
                                                   DWORD flags)
{
    HMODULE module = contract(L"api-ms-win-mm-mme-l1-1-0.dll");
    wave_open_fn function = module
        ? (wave_open_fn)GetProcAddress(module, "waveOutOpen") : NULL;
    return function ? function(out, device, format, callback, instance, flags) : (UINT)-1;
}

__declspec(dllexport) MMRESULT WINAPI waveOutClose(HWAVEOUT output)
{
    HMODULE module = contract(L"api-ms-win-mm-mme-l1-1-0.dll");
    wave_close_fn function = module
        ? (wave_close_fn)GetProcAddress(module, "waveOutClose") : NULL;
    return function ? function(output) : (UINT)-1;
}

__declspec(dllexport) MMRESULT WINAPI timeSetEvent(UINT delay, UINT resolution,
                                                    LPTIMECALLBACK callback,
                                                    DWORD_PTR user, UINT flags)
{
    HMODULE module = contract(L"api-ms-win-mm-time-l1-1-0.dll");
    time_set_fn function = module
        ? (time_set_fn)GetProcAddress(module, "timeSetEvent") : NULL;
    return function ? function(delay, resolution, callback, user, flags) : 0;
}

__declspec(dllexport) UINT WINAPI mciGetDeviceIDW(LPCWSTR name)
{
    HMODULE module = contract(L"api-ms-win-mm-misc-l1-1-0.dll");
    mci_device_id_fn function = module
        ? (mci_device_id_fn)GetProcAddress(module, "mciGetDeviceIDW") : NULL;
    return function ? function(name) : 0;
}

__declspec(dllexport) MMRESULT WINAPI timeKillEvent(UINT timer)
{
    HMODULE module = contract(L"api-ms-win-mm-time-l1-1-0.dll");
    time_kill_fn function = module
        ? (time_kill_fn)GetProcAddress(module, "timeKillEvent") : NULL;
    return function ? function(timer) : 1;
}
#else
#include <mmsystem.h>

static HANDLE callback_event;
static volatile LONG callback_opened;
static volatile LONG callback_closed;

static void CALLBACK wave_callback(HWAVEOUT output, UINT message, DWORD_PTR instance,
                                   DWORD_PTR first, DWORD_PTR second)
{
    (void)output;
    (void)instance;
    (void)first;
    (void)second;
    if (message == WOM_OPEN) {
        InterlockedIncrement(&callback_opened);
        SetEvent(callback_event);
    } else if (message == WOM_CLOSE) {
        InterlockedIncrement(&callback_closed);
        SetEvent(callback_event);
    }
}

/* spec: WINE-AUD-11 */
int main(void)
{
    HMODULE proxy = LoadLibraryW(L"winmm.dll");
    HMODULE base;
    UINT (WINAPI *get_num_devs)(void);
    MMRESULT (WINAPI *open_wave)(LPHWAVEOUT, UINT, LPCWAVEFORMATEX,
                                 DWORD_PTR, DWORD_PTR, DWORD);
    MMRESULT (WINAPI *close_wave)(HWAVEOUT);
    MMRESULT (WINAPI *set_timer)(UINT, UINT, LPTIMECALLBACK, DWORD_PTR, UINT);
    MMRESULT (WINAPI *kill_timer)(UINT);
    UINT (WINAPI *mci_device_id)(LPCWSTR);
    WAVEFORMATEX format = {WAVE_FORMAT_PCM, 2, 44100, 176400, 4, 16, 0};
    HWAVEOUT output = NULL;
    HANDLE timer_event;
    MMRESULT timer;

    if (!proxy) return 1;
    get_num_devs = (void *)GetProcAddress(proxy, "waveOutGetNumDevs");
    open_wave = (void *)GetProcAddress(proxy, "waveOutOpen");
    close_wave = (void *)GetProcAddress(proxy, "waveOutClose");
    set_timer = (void *)GetProcAddress(proxy, "timeSetEvent");
    kill_timer = (void *)GetProcAddress(proxy, "timeKillEvent");
    mci_device_id = (void *)GetProcAddress(proxy, "mciGetDeviceIDW");
    if (!get_num_devs) {
        puts("proxy missing waveOutGetNumDevs");
        fflush(stdout);
        return 2;
    }
    if (get_num_devs() != 1) {
        printf("proxy count=%u\n", get_num_devs());
        fflush(stdout);
        return 12;
    }
    if (!open_wave || !close_wave || !set_timer || !kill_timer || !mci_device_id) {
        puts("proxy missing a WinMM export");
        fflush(stdout);
        return 13;
    }
    if (mci_device_id(L"hitode-missing-device") != 0) return 14;

    callback_event = CreateEventW(NULL, FALSE, FALSE, NULL);
    if (!callback_event) return 3;
    if (open_wave(&output, WAVE_MAPPER, &format, (DWORD_PTR)wave_callback, 0,
                  CALLBACK_FUNCTION)) return 4;
    if (WaitForSingleObject(callback_event, 3000) != WAIT_OBJECT_0 ||
        callback_opened != 1) return 5;
    if (close_wave(output)) return 6;
    if (WaitForSingleObject(callback_event, 3000) != WAIT_OBJECT_0 ||
        callback_closed != 1) return 7;

    timer_event = CreateEventW(NULL, FALSE, FALSE, NULL);
    if (!timer_event) return 8;
    timer = set_timer(1000, 0, (LPTIMECALLBACK)timer_event, 0,
                      TIME_CALLBACK_EVENT_SET);
    if (!timer || kill_timer(timer)) return 9;

    base = LoadLibraryW(L"winmmbase.dll");
    if (!base) return 10;
    {
        typedef HDRVR (WINAPI *open_driver_fn)(LPCWSTR, LPCWSTR, LPARAM);
        open_driver_fn open_driver = (open_driver_fn)GetProcAddress(base, "OpenDriver");
        if (!open_driver) return 11;
        (void)open_driver(L"hitode-missing-driver", L"", 0);
    }
    puts("winmm proxy api sets ok");
    return 0;
}
#endif
