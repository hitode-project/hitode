/* Authored public-API contracts. Build separate images so one missing import
 * cannot hide the result of a different contract. See win64_startup.py. */
#ifndef _WIN32_WINNT
#define _WIN32_WINNT 0x0600
#endif
#include <windows.h>
#if defined(CHECK_MULTIMEDIA_TICK)
#include <mmsystem.h>
#endif

/* Success deliberately has a nonzero, non-truncated process exit. The runner
 * checks the process status AND the full guest result, not an empty report. */
#define PASS 0x143u

#if defined(CHECK_SYSTEM_TICK) || defined(CHECK_MULTIMEDIA_TICK)
static DWORD check(void) {
#if defined(CHECK_SYSTEM_TICK)
    ULONGLONG first64 = GetTickCount64(), prev64 = first64;
    DWORD first = GetTickCount(), prev = first;
#else
    DWORD first = timeGetTime(), prev = first;
#endif
    for (int i = 0; i < 8; ++i) {
        Sleep(32);
#if defined(CHECK_SYSTEM_TICK)
        ULONGLONG curr64 = GetTickCount64();
        DWORD curr = GetTickCount();
        if (curr64 < prev64) return 1;
        prev64 = curr64;
#else
        DWORD curr = timeGetTime();
#endif
        /* The 32-bit API wraps. Equal readings are valid at coarse resolution;
         * over this bounded interval, a backward jump is not a normal wrap. */
        if ((DWORD)(curr - prev) >= 0x80000000u) return 2;
        prev = curr;
    }
#if defined(CHECK_SYSTEM_TICK)
    if (prev64 == first64) return 3;
#endif
    return prev != first ? PASS : 4;
}
#elif defined(CHECK_MUTEX)
static DWORD check(void) {
    HANDLE m = CreateMutexW(NULL, FALSE, NULL);
    if (!m) return 1;
    DWORD code = 2;
    if (WaitForSingleObject(m, 0) == WAIT_OBJECT_0)
        code = ReleaseMutex(m) ? PASS : 3;
    return CloseHandle(m) ? code : 4;
}
#elif defined(CHECK_SEMAPHORE)
static DWORD check(void) {
    HANDLE s = CreateSemaphoreW(NULL, 0, 1, NULL);
    if (!s) return 1;
    LONG before = -1;
    DWORD code = 2;
    if (WaitForSingleObject(s, 0) == WAIT_TIMEOUT &&
        ReleaseSemaphore(s, 1, &before) && before == 0 &&
        WaitForSingleObject(s, 0) == WAIT_OBJECT_0 &&
        WaitForSingleObject(s, 0) == WAIT_TIMEOUT)
        code = PASS;
    return CloseHandle(s) ? code : 3;
}
#elif defined(CHECK_TIMER)
static DWORD check(void) {
    HANDLE t = CreateWaitableTimerW(NULL, TRUE, NULL);
    if (!t) return 1;
    LARGE_INTEGER due;
    due.QuadPart = -100000;  /* 10 ms relative */
    DWORD code = 2;
    if (WaitForSingleObject(t, 0) == WAIT_TIMEOUT &&
        SetWaitableTimer(t, &due, 0, NULL, NULL, FALSE) &&
        WaitForSingleObject(t, 2000) == WAIT_OBJECT_0 &&
        CancelWaitableTimer(t))
        code = PASS;
    return CloseHandle(t) ? code : 3;
}
#elif defined(CHECK_THREAD)
static volatile LONG ready;
static DWORD WINAPI worker(LPVOID unused) {
    (void)unused;
    InterlockedExchange(&ready, 1);
    return 0x321u;
}
static DWORD check(void) {
    DWORD tid = 0, result = 0;
    HANDLE thread = CreateThread(NULL, 0, worker, NULL, CREATE_SUSPENDED, &tid);
    if (!thread || !tid) return 1;
    Sleep(20);
    DWORD code = 2;
    if (InterlockedCompareExchange(&ready, 0, 0) == 0 &&
        WaitForSingleObject(thread, 0) == WAIT_TIMEOUT && ResumeThread(thread) == 1) {
        for (unsigned i = 0; i < 200 && InterlockedCompareExchange(&ready, 0, 0) == 0; ++i)
            Sleep(10);
        code = 3;
        if (InterlockedCompareExchange(&ready, 0, 0) == 1 &&
            WaitForSingleObject(thread, 2000) == WAIT_OBJECT_0 &&
            GetExitCodeThread(thread, &result) && result == 0x321u)
            code = PASS;
    }
    return CloseHandle(thread) ? code : 4;
}
#elif defined(CHECK_VIRTUAL_COMMIT)
static DWORD check(void) {
    /* Reserve a substantial, non-executable range; touch only two pages. */
    const SIZE_T extent = 256u * 1024u * 1024u;
    const SIZE_T page = 4096;
    unsigned char *base = VirtualAlloc(NULL, extent, MEM_RESERVE, PAGE_READWRITE);
    if (!base) return 1;
    volatile unsigned char *first = base + extent / 2;
    DWORD code = 2;
    if (VirtualAlloc((void *)first, page, MEM_COMMIT, PAGE_READWRITE) == (void *)first) {
        first[0] = 0x53;
        first[page - 1] = 0xb6;
        code = 3;
        if (VirtualAlloc((void *)first, 2 * page, MEM_COMMIT, PAGE_READWRITE) == (void *)first &&
            first[0] == 0x53 && first[page - 1] == 0xb6 && first[page] == 0) {
            first[page] = 0x71;
            code = 4;
            if (VirtualAlloc((void *)first, page, MEM_COMMIT, PAGE_READWRITE) == (void *)first &&
                first[0] == 0x53 && first[page - 1] == 0xb6 && first[page] == 0x71)
                code = PASS;
        }
    }
    return VirtualFree(base, 0, MEM_RELEASE) ? code : 5;
}
#elif defined(CHECK_ATOM)
static DWORD check(void) {
    WCHAR name[] = L"HitodeStartupAtom-00000000";
    DWORD pid = GetCurrentProcessId();
    for (unsigned i = 0; i < 8; ++i) {
        name[sizeof(name) / sizeof(*name) - 2 - i] = L"0123456789ABCDEF"[pid & 15];
        pid >>= 4;
    }
    if (GlobalFindAtomW(name)) return 1;
    ATOM a = GlobalAddAtomW(name);
    if (!a) return 2;
    name[0] = L'h';
    ATOM second = GlobalAddAtomW(name);
    DWORD code = (a >= 0xC000 && second == a && GlobalFindAtomW(name) == a) ? PASS : 3;
    if (second && GlobalDeleteAtom(second)) code = 4;
    if (GlobalFindAtomW(name) != a) code = 5;
    if (GlobalDeleteAtom(a) || GlobalFindAtomW(name)) code = 6;
    return code;
}
#else
#error Specify the contract to test.
#endif

void probe_entry(void) { ExitProcess(check()); }
