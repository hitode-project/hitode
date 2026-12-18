/* Default IME window WM_IME_CONTROL status-window commands return 0 on success.
 * Build: i686-w64-mingw32-gcc -O1 -o ime_control.exe ime_control.c -luser32 -limm32 */
#include <windows.h>
#include <imm.h>
#include <stdio.h>

int main(void)
{
    WNDCLASSA wc = {0};
    wc.lpfnWndProc = DefWindowProcA;
    wc.hInstance = GetModuleHandleA(NULL);
    wc.lpszClassName = "ime_control_probe";
    if (!RegisterClassA(&wc)) {
        printf("register_failed\n");
        return 1;
    }
    HWND hwnd = CreateWindowA(wc.lpszClassName, "probe", WS_OVERLAPPEDWINDOW,
                              CW_USEDEFAULT, CW_USEDEFAULT, 320, 240,
                              NULL, NULL, wc.hInstance, NULL);
    if (!hwnd) {
        printf("create_failed\n");
        return 1;
    }
    HWND ime = ImmGetDefaultIMEWnd(hwnd);
    if (!ime) {
        printf("no_ime_wnd\n");
        return 1;
    }
    LRESULT close_res = SendMessageA(ime, WM_IME_CONTROL, IMC_CLOSESTATUSWINDOW, 0);
    LRESULT open_res = SendMessageA(ime, WM_IME_CONTROL, IMC_OPENSTATUSWINDOW, 0);
    DestroyWindow(hwnd);
    printf("close=%ld open=%ld\n", (long)close_res, (long)open_res);
    return (close_res == 0 && open_res == 0) ? 0 : 2;
}
