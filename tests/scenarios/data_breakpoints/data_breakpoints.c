/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 data_breakpoints.c -o data_breakpoints.exe */
#include <stdio.h>
#include <windows.h>

enum { READ_WRITE = 3, WRITE = 1 };

/* The watched bytes and plain data share a page, as do code and data in a
   packed image. */
static volatile unsigned char page[4096] __attribute__((aligned(4096)));
static volatile LONG hits;
static DWORD hit_dr6, hit_eip, hit_flags, hit_address;

static LONG CALLBACK handler(EXCEPTION_POINTERS *info)
{
    if (info->ExceptionRecord->ExceptionCode != STATUS_SINGLE_STEP)
        return EXCEPTION_CONTINUE_SEARCH;
    hits++;
    hit_dr6 = info->ContextRecord->Dr6;
    hit_eip = info->ContextRecord->Eip;
    hit_flags = info->ContextRecord->EFlags;
    hit_address = (DWORD)info->ExceptionRecord->ExceptionAddress;
    return EXCEPTION_CONTINUE_EXECUTION;
}

static void watch(int slot, volatile void *address, DWORD kind, DWORD length)
{
    CONTEXT context = {.ContextFlags = CONTEXT_DEBUG_REGISTERS};
    GetThreadContext(GetCurrentThread(), &context);
    (&context.Dr0)[slot] = (DWORD)address;
    context.Dr6 = 0;
    context.Dr7 &= ~(3u << 2 * slot | 15u << (16 + 4 * slot));
    if (address)
        context.Dr7 |= 1u << 2 * slot | (kind | (length - 1) << 2) << (16 + 4 * slot);
    SetThreadContext(GetCurrentThread(), &context);
    hits = 0;
    hit_dr6 = 0;
}

/* Loads *at, leaving the address after the load in *next. */
static DWORD __attribute__((noinline)) load(volatile void *at, DWORD *next)
{
    DWORD value;
    __asm__ volatile("movl $1f, %1\n\tmovl (%2), %0\n1:\tnop" : "=&r"(value), "=m"(*next) : "r"(at));
    return value;
}

static void __attribute__((noinline)) store(volatile void *at, DWORD value)
{
    __asm__ volatile("movl %1, (%0)" :: "r"(at), "r"(value) : "memory");
}

static DWORD WINAPI other_thread(void *at)
{
    return load(at, &(DWORD){0});
}

#define CHECK(condition) do { step++; if (!(condition)) { \
    printf("step %d: hits %ld dr6 %lx eip %lx address %lx flags %lx\n", step, hits, \
           hit_dr6, hit_eip, hit_address, hit_flags); return step; } } while (0)

int main(void)
{
    int step = 0;
    DWORD next = 0, value = 0;

    AddVectoredExceptionHandler(1, handler);
    store(page + 0x100, 0x11223344);
    /* Translate the accesses before anything is watched. */
    for (int i = 0; i < 2000; i++)
        value += load(page + 0x100, &next);

    /* A load traps after it completes. */
    watch(0, page + 0x102, READ_WRITE, 1);
    value = load(page + 0x100, &next);
    CHECK(hits == 1 && value == 0x11223344);
    CHECK((hit_dr6 & 15) == 1 && hit_eip == next && hit_address == next);
    CHECK(!(hit_flags & 0x10000));

    /* The breakpoint stays armed, and its neighbors do not trap. */
    load(page + 0x100, &next);
    CHECK(hits == 2);
    for (int i = 0; i < 2000; i++)
        value += load(page + 0x104, &next) + load(page + 0xfe - 4, &next);
    CHECK(hits == 2);

    /* Two slots can match one access. */
    watch(3, page + 0x100, READ_WRITE, 4);
    load(page + 0x100, &next);
    CHECK(hits == 1 && (hit_dr6 & 15) == 9);
    watch(3, NULL, 0, 1);

    /* A write breakpoint ignores loads and sees the stored value. */
    watch(0, page + 0x100, WRITE, 4);
    load(page + 0x100, &next);
    CHECK(hits == 0);
    store(page + 0x100, 5);
    CHECK(hits == 1 && load(page + 0x100, &next) == 5);
    InterlockedIncrement((volatile LONG *)(page + 0x100));
    CHECK(hits == 2);

    /* The implicit operands of stack and string instructions count. */
    DWORD slot = 0;
    watch(0, &slot, WRITE, 4);
    __asm__ volatile("movl %%esp, %%ecx\n\tleal 4(%0), %%esp\n\tpushl $7\n\tmovl %%ecx, %%esp"
                     :: "r"(&slot) : "ecx", "memory");
    CHECK(hits == 1 && slot == 7);
    void *to = (void *)(page + 0x200);
    DWORD count = 64;
    watch(0, page + 0x210, WRITE, 4);
    __asm__ volatile("cld\n\trep stosl" : "+D"(to), "+c"(count) : "a"(9) : "memory");
    CHECK(hits == 1 && count == 0 && page[0x2fc] == 9);

    /* Breakpoints belong to one thread. */
    watch(0, page + 0x100, READ_WRITE, 4);
    HANDLE thread = CreateThread(NULL, 0, other_thread, (void *)(page + 0x100), 0, NULL);
    WaitForSingleObject(thread, INFINITE);
    CHECK(hits == 0);
    load(page + 0x100, &next);
    CHECK(hits == 1);

    /* A system call's own access does not trap. */
    watch(0, page + 0x300, READ_WRITE, 4);
    HANDLE read, write;
    DWORD done;
    CreatePipe(&read, &write, NULL, 0);
    WriteFile(write, "abcd", 4, &done, NULL);
    ReadFile(read, (void *)(page + 0x300), 4, &done, NULL);
    CHECK(hits == 0 && done == 4);

    watch(0, NULL, 0, 1);
    for (int i = 0; i < 2000; i++)
        value += load(page + 0x100, &next);
    CHECK(hits == 0);
    return 0;
}
