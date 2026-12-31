/* PE32+ startup, file I/O and a front resolved after process attach. */
#define COBJMACROS
#include <windows.h>
#include <dsound.h>

static volatile LONG attached;
static void NTAPI tls_callback(void *module, DWORD reason, void *reserved)
{
    if (reason == DLL_THREAD_ATTACH) attached = 1;
}
PIMAGE_TLS_CALLBACK const callback __attribute__((section(".CRT$XLB"), used)) = tls_callback;

static DWORD WINAPI original(void *arg) { return 1; }
static DWORD WINAPI replacement(void *arg) { return attached ? (DWORD)(ULONG_PTR)arg : 0; }

static void WINAPI start(LPTHREAD_START_ROUTINE proc, void *arg)
{
    ExitThread(proc(arg));
}

static int suspended_start(void)
{
    HANDLE thread = CreateThread(NULL, 0, original, (void *)37, CREATE_SUSPENDED, NULL);
    CONTEXT ctx = { .ContextFlags = CONTEXT_FULL };
    DWORD result;
    if (!thread || !GetThreadContext(thread, &ctx)) return 4;
    if (ctx.Rip != (DWORD64)GetProcAddress(GetModuleHandleA("ntdll.dll"), "RtlUserThreadStart") ||
        ctx.Rcx != (DWORD64)original || ctx.Rdx != 37) return 5;
    ctx.Rsp -= 0x2000;
    ctx.Rcx = (DWORD64)replacement;
    ctx.Rip = (DWORD64)start;
    if (!SetThreadContext(thread, &ctx)) return 6;
    CONTEXT saved = { .ContextFlags = CONTEXT_FULL };
    if (!GetThreadContext(thread, &saved) || saved.Rsp != ctx.Rsp ||
        saved.Rcx != ctx.Rcx || saved.Rip != ctx.Rip) return 7;
    if (ResumeThread(thread) != 1 || WaitForSingleObject(thread, 5000) != WAIT_OBJECT_0 ||
        !GetExitCodeThread(thread, &result) || result != 37) return 8;
    CloseHandle(thread);
    return 0;
}

static DWORD WINAPI wait_alert(void *arg)
{
    LONG (WINAPI *wait)(void *, LARGE_INTEGER *) = (void *)GetProcAddress(
        GetModuleHandleA("ntdll.dll"), "NtWaitForAlertByThreadId");
    LARGE_INTEGER timeout = { .QuadPart = -50000000 };
    return wait && wait(NULL, &timeout) == 0x101 ? 0 : 9;
}

static int alert_pair(void)
{
    LONG (WINAPI *alert)(HANDLE *, ULONG, void *, void *) = (void *)GetProcAddress(
        GetModuleHandleA("ntdll.dll"), "NtAlertMultipleThreadByThreadId");
    DWORD tid, result;
    HANDLE thread = CreateThread(NULL, 0, wait_alert, NULL, 0, &tid);
    HANDLE ids[] = { ULongToHandle(tid), ULongToHandle(GetCurrentThreadId()) };
    if (!thread || !alert || alert(ids, 2, NULL, NULL)) return 10;
    if (wait_alert(NULL) || WaitForSingleObject(thread, 5000) != WAIT_OBJECT_0 ||
        !GetExitCodeThread(thread, &result) || result) return 11;
    CloseHandle(thread);
    return 0;
}

static int topology(void)
{
    DWORD bytes = 0;
    if (GetLogicalProcessorInformation(NULL, &bytes) || GetLastError() != ERROR_INSUFFICIENT_BUFFER ||
        !bytes || bytes % sizeof(SYSTEM_LOGICAL_PROCESSOR_INFORMATION)) return 12;
    SYSTEM_LOGICAL_PROCESSOR_INFORMATION *records = HeapAlloc(GetProcessHeap(), 0, bytes);
    if (!records || !GetLogicalProcessorInformation(records, &bytes)) return 13;
    ULONG_PTR cores = 0, package = 0;
    for (DWORD i = 0; i < bytes / sizeof(*records); i++) {
        if (records[i].Relationship == RelationProcessorCore)
            cores |= records[i].ProcessorMask;
        if (records[i].Relationship == RelationProcessorPackage)
            package = records[i].ProcessorMask;
    }
    HeapFree(GetProcessHeap(), 0, records);
    return cores == 0xff && package == cores ? 0 : 14;
}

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
    int result = topology();
    if (!result) result = suspended_start();
    return result ? result : alert_pair();
}
