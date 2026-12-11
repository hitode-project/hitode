/* A message box over a modeless dialog, controlled by the host.
 * Build: i686-w64-mingw32-gcc -O1 -o message_box.exe message_box.c -luser32 -lgdi32 */
#include <windows.h>
#include <stdio.h>

static LRESULT CALLBACK procedure(HWND window, UINT message, WPARAM wp, LPARAM lp)
{
    if (message == WM_COMMAND && LOWORD(wp) == 101) {
        int answer = MessageBoxW(window, L"Continue?", L"Confirmation", MB_OKCANCEL | MB_ICONQUESTION);
        printf("answer=%d\n", answer);
        fflush(stdout);
        return 0;
    }
    if (message == WM_COMMAND && LOWORD(wp) == 102) {
        PostQuitMessage(0);
        return 0;
    }
    if (message == WM_PAINT) {
        PAINTSTRUCT paint;
        HDC dc = BeginPaint(window, &paint);
        RECT rect;
        GetClientRect(window, &rect);
        FillRect(dc, &rect, GetStockObject(WHITE_BRUSH));
        EndPaint(window, &paint);
        return 0;
    }
    return DefWindowProcW(window, message, wp, lp);
}

int main(void)
{
    WNDCLASSW class = {0};
    class.lpfnWndProc = procedure;
    class.hInstance = GetModuleHandleW(NULL);
    class.lpszClassName = L"message_box_probe";
    RegisterClassW(&class);
    HWND window = CreateWindowW(L"message_box_probe", L"probe", WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                                0, 0, 320, 240, NULL, NULL, class.hInstance, NULL);
    UpdateWindow(window);
    HWND panel = CreateWindowW(L"message_box_probe", L"Setup", WS_OVERLAPPEDWINDOW,
                               20, 20, 240, 160, window, NULL, class.hInstance, NULL);
    CreateWindowW(L"Button", L"Install", WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON,
                  10, 10, 90, 30, panel, (HMENU)101, class.hInstance, NULL);
    CreateWindowW(L"Button", L"Finish", WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON,
                  110, 10, 90, 30, panel, (HMENU)102, class.hInstance, NULL);
    ShowWindow(panel, SW_SHOWNOACTIVATE);
    SetActiveWindow(window);
    MSG message;
    while (GetMessageW(&message, NULL, 0, 0) > 0) {
        TranslateMessage(&message);
        DispatchMessageW(&message);
    }
    DestroyWindow(window);
    return 0;
}
