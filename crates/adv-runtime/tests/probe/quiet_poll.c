/* Headless Wine polling and notification probe.
 * Build: i686-w64-mingw32-gcc -O1 -o quiet_poll.exe quiet_poll.c -lgdi32 -lwinmm */
#include <windows.h>
#include <mmsystem.h>
#include <stdio.h>

static HWND window;
static HANDLE events[3], read_event;
static volatile DWORD polls;
static unsigned seen;
static BOOL finished;
static unsigned ticks;
static volatile DWORD memory[4096];

static LRESULT CALLBACK procedure(HWND hwnd, UINT message, WPARAM wparam, LPARAM lparam)
{
    unsigned source = 0;
    if (message == WM_PAINT)
    {
        PAINTSTRUCT paint;
        HDC dc = BeginPaint(hwnd, &paint);
        FillRect(dc, &paint.rcPaint, GetStockObject(BLACK_BRUSH));
        EndPaint(hwnd, &paint);
        return 0;
    }
    if (message == WM_TIMER && wparam == 2) ++ticks;
    if (message == WM_KEYDOWN) source = 1;
    if (message == WM_APP) source = (unsigned)wparam;
    if (message == WM_APP + 1) SendMessageW(hwnd, WM_APP, 6, 0);
    if (message == WM_APP + 2) finished = TRUE;
    if (source && source <= 6)
    {
        seen |= 1u << (source - 1);
        printf("observed=%u\n", source);
        fflush(stdout);
        return 0;
    }
    return DefWindowProcW(hwnd, message, wparam, lparam);
}

static DWORD WINAPI notifications(void *unused)
{
    for (unsigned i = 0; i < 2; ++i)
    {
        WaitForSingleObject(events[i], INFINITE);
        PostMessageW(window, WM_APP, i + 3, 0);
    }
    WaitForSingleObject(read_event, INFINITE);
    PostMessageW(window, WM_APP, 5, 0);
    return 0;
}

static DWORD WINAPI write_pipe(void *handle)
{
    DWORD written;
    WaitForSingleObject(events[2], INFINITE);
    return !WriteFile(handle, "x", 1, &written, NULL);
}

static void peek(void)
{
    MSG message;
    ++polls;
    while (PeekMessageW(&message, NULL, 0, 0, PM_REMOVE)) DispatchMessageW(&message);
}

int main(void)
{
    WNDCLASSW cls = {0};
    OVERLAPPED overlapped = {0};
    DWORD bytes, start, clock_reads = 0;
    char data;
    cls.lpfnWndProc = procedure;
    cls.hInstance = GetModuleHandleW(NULL);
    cls.lpszClassName = L"quiet";
    if (!RegisterClassW(&cls)) return 2;
    window = CreateWindowExW(0, cls.lpszClassName, L"quiet", WS_POPUP | WS_VISIBLE,
                             0, 0, 128, 64, NULL, NULL, cls.hInstance, NULL);
    if (!window) return 3;
    UpdateWindow(window);
    start = timeGetTime();
    while (timeGetTime() - start < 100) ++clock_reads;
    printf("clock_reads=%lu\n", clock_reads);
    fflush(stdout);
    for (unsigned i = 0; i < 3; ++i) events[i] = CreateEventW(NULL, FALSE, FALSE, NULL);
    read_event = overlapped.hEvent = CreateEventW(NULL, TRUE, FALSE, NULL);
    HANDLE pipe = CreateNamedPipeW(L"\\\\.\\pipe\\quiet-poll", PIPE_ACCESS_INBOUND | FILE_FLAG_OVERLAPPED,
                                   PIPE_TYPE_BYTE | PIPE_WAIT, 1, 1024, 1024, 0, NULL);
    if (pipe == INVALID_HANDLE_VALUE) return 4;
    HANDLE writer = CreateFileW(L"\\\\.\\pipe\\quiet-poll", GENERIC_WRITE, 0, NULL, OPEN_EXISTING, 0, NULL);
    if (writer == INVALID_HANDLE_VALUE) return 5;
    if (ReadFile(pipe, &data, 1, &bytes, &overlapped) || GetLastError() != ERROR_IO_PENDING) return 6;
    HANDLE worker = CreateThread(NULL, 0, notifications, NULL, 0, NULL);
    HANDLE io = CreateThread(NULL, 0, write_pipe, writer, 0, NULL);
    if (!worker || !io) return 7;
    printf("ready=%lx event=%lx audio=%lx io=%lx polls=%lx\n", (DWORD)window,
           (DWORD)events[0], (DWORD)events[1], (DWORD)events[2], (DWORD)&polls);
    fflush(stdout);
    start = timeGetTime();
    while (timeGetTime() - start < 100) peek();
    printf("deadline=%lu\n", timeGetTime() - start);
    fflush(stdout);
    while (seen != 63) peek();
    if (WaitForSingleObject(worker, 1000) || WaitForSingleObject(io, 1000)) return 9;
    if (!SetTimer(window, 1, 600000, NULL)) return 10;
    /* A pending timer must not add a wait to each step. */
    for (unsigned heavy = 0; heavy < 2; ++heavy)
    {
        start = timeGetTime();
        for (unsigned step = 0; step < 500; ++step)
        {
            for (unsigned i = 0; i < (heavy ? 8192 : 512); ++i) memory[i & 4095] = memory[i & 4095] * 1664525 + step;
            if (heavy) GetTickCount();
            peek();
        }
        printf("steps=%lu\n", timeGetTime() - start);
    }
    printf("timed=1\n");
    fflush(stdout);
    start = timeGetTime();
    if (!SetTimer(window, 2, 20, NULL)) return 11;
    while (ticks < 10) peek();
    printf("fired=%lu\n", timeGetTime() - start);
    KillTimer(window, 2);
    fflush(stdout);
    while (!finished) peek();
    DestroyWindow(window);
    return data != 'x';
}
