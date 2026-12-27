/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 thread_start_delay.c -o thread_start_delay.exe */
/* A new thread starts soon after its creator goes on, but not before the
 * creator's next stores. Windows 11 starts it after about 50 us. */
#include <stdio.h>
#include <stdlib.h>
#include <windows.h>

enum { ROUNDS = 60, LIMIT_US = 5000, GIVE_UP_US = 40000 };

typedef struct {
    volatile LONG started;
    volatile LONG missing;
    void *volatile argument;
    LARGE_INTEGER at;
} Job;

static LARGE_INTEGER frequency;
static volatile unsigned sink;

static double microseconds(LARGE_INTEGER from, LARGE_INTEGER to)
{
    return (double)(to.QuadPart - from.QuadPart) * 1e6 / (double)frequency.QuadPart;
}

static DWORD WINAPI worker(void *parameter)
{
    Job *job = parameter;
    job->missing = job->argument == NULL;
    QueryPerformanceCounter(&job->at);
    job->started = 1;
    return 0;
}

static int order(const void *a, const void *b)
{
    double x = *(const double *)a, y = *(const double *)b;
    return (x > y) - (x < y);
}

/* The creator keeps computing, so only the scheduler starts the thread. */
static int measure(DWORD flags, double *median)
{
    double delay[ROUNDS];
    int missing = 0;
    for (int round = 0; round < ROUNDS; round++) {
        Job job = {0};
        LARGE_INTEGER begin, now;
        HANDLE thread = CreateThread(NULL, 0, worker, &job, flags, NULL);
        if (!thread)
            return -1;
        if (flags && ResumeThread(thread) != 1)
            return -1;
        job.argument = &job;
        QueryPerformanceCounter(&begin);
        do {
            for (unsigned i = 0; i < 200; i++)
                sink = sink * 33 + i;
            QueryPerformanceCounter(&now);
        } while (!job.started && microseconds(begin, now) < GIVE_UP_US);
        WaitForSingleObject(thread, INFINITE);
        CloseHandle(thread);
        missing += job.missing;
        delay[round] = microseconds(begin, job.at);
        Sleep(round % 3);
    }
    qsort(delay, ROUNDS, sizeof *delay, order);
    *median = delay[ROUNDS / 2];
    return missing;
}

int main(void)
{
    double created = 0, resumed = 0;
    QueryPerformanceFrequency(&frequency);
    int missing = measure(0, &created);
    int missing_resumed = measure(CREATE_SUSPENDED, &resumed);
    int held = missing == 0 && missing_resumed == 0 && created < LIMIT_US && resumed < LIMIT_US;
    printf("median us: created %.0f, resumed %.0f; arguments missing: %d, %d\n", created, resumed,
           missing, missing_resumed);
    FILE *file = fopen("thread-start-delay.txt", "w");
    if (!file)
        return 2;
    fputs(held ? "held\n" : "late or early\n", file);
    fclose(file);
    return held ? 0 : 1;
}
