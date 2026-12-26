/* The desktop window answers sent messages whatever the process's own threads
 * do, as explorer's desktop thread does on Windows. The process first asks
 * for the desktop from a TLS callback, holding the loader lock as a DllMain
 * does, then waits for children that send it WM_NULL: once by polling with
 * Sleep, once blocked in WaitForSingleObject. Its own threads never own the
 * desktop, and Sleep never dispatches messages sent to them.
 * Build: i686-w64-mingw32-gcc -O2 -Wall desktop_owner.c -o desktop_owner.exe -luser32 -lntdll */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>
#include <string.h>

static LONG dispatched;
static HWND early;
static DWORD attached;
extern const IMAGE_TLS_DIRECTORY32 _tls_used;
static DWORD marker __attribute__((section(".tls$M"))) = 1234;

static void NTAPI attach(void *module, DWORD reason, void *reserved)
{
    if (reason == DLL_PROCESS_ATTACH) early = GetDesktopWindow();
    if (reason == DLL_THREAD_ATTACH) attached = GetCurrentThreadId();
}
__attribute__((used, section(".CRT$XLB"))) PIMAGE_TLS_CALLBACK tls_attach = attach;

/* The desktop has its own copy of the image template without a thread attach. */
static BOOL desktop_tls(DWORD tid)
{
    HANDLE thread = OpenThread(THREAD_QUERY_INFORMATION, FALSE, tid);
    ULONG_PTR basic[7], current[7];
    BYTE **ours, **theirs;
    DWORD index = *(DWORD *)_tls_used.AddressOfIndex;
    DWORD offset = (DWORD)&marker - _tls_used.StartAddressOfRawData;
    NTSTATUS status;
    if (!thread) return FALSE;
    status = NtQueryInformationThread(thread, ThreadBasicInformation, basic, sizeof(basic), NULL);
    CloseHandle(thread);
    if (status || !basic[1] || NtQueryInformationThread(GetCurrentThread(),
        ThreadBasicInformation, current, sizeof(current), NULL)) return FALSE;
    /* i386 TEB.ThreadLocalStoragePointer */
    ours = *(BYTE ***)(current[1] + 0x2c);
    theirs = *(BYTE ***)(basic[1] + 0x2c);
    return attached != tid && ours && theirs && (DWORD)ours[-2] > index && ours[-2] == theirs[-2]
        && HeapSize(GetProcessHeap(), 0, theirs - 2) == 8 + 4 * (DWORD)theirs[-2]
        && theirs[index] && theirs[index] != ours[index]
        && *(DWORD *)(theirs[index] + offset) == 1234;
}

static LRESULT CALLBACK procedure(HWND window, UINT message, WPARAM wparam, LPARAM lparam)
{
    if (message == WM_APP) InterlockedIncrement(&dispatched);
    return DefWindowProcW(window, message, wparam, lparam);
}

/* Returns 1 when the send timed out unanswered. */
static DWORD WINAPI sender(void *window)
{
    DWORD_PTR result;
    return !SendMessageTimeoutW(window, WM_APP, 0, 0, SMTO_BLOCK, 200, &result);
}

static void check(const char *name, BOOL ok)
{
    printf("%s=%s\n", name, ok ? "ok" : "fail");
    fflush(stdout);
}

/* Starts a child that sends WM_NULL to the desktop. */
static HANDLE child(void)
{
    char exe[MAX_PATH], command[MAX_PATH + 16];
    STARTUPINFOA startup = { sizeof(startup) };
    PROCESS_INFORMATION info;
    GetModuleFileNameA(NULL, exe, sizeof(exe));
    snprintf(command, sizeof(command), "\"%s\" send", exe);
    if (!CreateProcessA(NULL, command, NULL, NULL, FALSE, 0, NULL, NULL, &startup, &info))
        return NULL;
    CloseHandle(info.hThread);
    return info.hProcess;
}

static BOOL answered(HANDLE process)
{
    DWORD code = 1;
    BOOL ok = process && GetExitCodeProcess(process, &code) && code == 0;
    if (process) CloseHandle(process);
    return ok;
}

int main(int argc, char **argv)
{
    WNDCLASSW cls = {0};
    HANDLE process, thread;
    DWORD end, code = 0;
    HWND window, desktop;

    if (argc > 1 && !strcmp(argv[1], "send"))
    {
        DWORD_PTR result;
        return !SendMessageTimeoutW(GetDesktopWindow(), WM_NULL, 0, 0, SMTO_BLOCK, 5000, &result);
    }

    desktop = GetDesktopWindow();
    check("loader_lock_desktop", early && early == desktop);
    check("desktop_thread", desktop && GetWindowThreadProcessId(desktop, NULL) != GetCurrentThreadId());
    check("desktop_tls", desktop_tls(GetWindowThreadProcessId(desktop, NULL)));

    process = child();
    for (end = GetTickCount() + 10000;
         process && WaitForSingleObject(process, 0) == WAIT_TIMEOUT && GetTickCount() < end;)
        Sleep(10);
    check("sleep_wait", answered(process));

    process = child();
    if (process) WaitForSingleObject(process, 10000);
    check("blocking_wait", answered(process));

    cls.lpfnWndProc = procedure;
    cls.hInstance = GetModuleHandleW(NULL);
    cls.lpszClassName = L"desktop-owner";
    RegisterClassW(&cls);
    window = CreateWindowExW(0, cls.lpszClassName, L"", WS_POPUP, 0, 0, 0, 0, NULL, NULL,
                             cls.hInstance, NULL);
    thread = window ? CreateThread(NULL, 0, sender, window, 0, NULL) : NULL;
    if (thread)
    {
        Sleep(500);
        WaitForSingleObject(thread, 5000);
        GetExitCodeThread(thread, &code);
        CloseHandle(thread);
    }
    check("sleep_no_dispatch", thread && code == 1 && dispatched == 0);
    return 0;
}
