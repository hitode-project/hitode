/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 suspended_mutex.c -o suspended_mutex.exe */
#include <windows.h>

static HANDLE waiting, mutex;

static DWORD WINAPI worker(void *arg)
{
    if (SignalObjectAndWait(waiting, mutex, INFINITE, FALSE) != WAIT_OBJECT_0)
        return 1;
    return !ReleaseMutex(mutex);
}

int main(void)
{
    waiting = CreateEventA(NULL, FALSE, FALSE, NULL);
    mutex = CreateMutexA(NULL, TRUE, NULL);
    HANDLE thread = CreateThread(NULL, 0, worker, NULL, 0, NULL);
    if (!thread || WaitForSingleObject(waiting, INFINITE) != WAIT_OBJECT_0)
        return 1;
    if (SuspendThread(thread) != 0 || !ReleaseMutex(mutex))
        return 2;
    /* The suspended waiter cannot take the mutex from the running thread. */
    if (WaitForSingleObject(mutex, 0) != WAIT_OBJECT_0)
        return 3;
    /* Resume must notice an available mutex without another release. */
    if (!ReleaseMutex(mutex) || ResumeThread(thread) != 1)
        return 4;
    DWORD code;
    return WaitForSingleObject(thread, INFINITE) == WAIT_OBJECT_0 &&
           GetExitCodeThread(thread, &code) && !code ? 0 : 5;
}
