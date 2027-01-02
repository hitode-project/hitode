/* A write up to 16 bytes past a heap block over 16 bytes leaves the heap and
 * the other blocks intact, inside and outside the low-fragmentation heap.
 * Consecutive 16-byte blocks of a fresh heap are 24 bytes apart.
 * Build: i686-w64-mingw32-gcc -O2 -Wall -o heap_overrun.exe heap_overrun.c */
#include <windows.h>
#include <stdio.h>
#include <string.h>

#define COUNT 512
#define PAST 16

static unsigned failures;
static void check(const char *name, int passed)
{
    printf("%s=%s\n", name, passed ? "ok" : "FAIL");
    fflush(stdout);
    if (!passed) failures++;
}

static int holds(const unsigned char *block, SIZE_T size, unsigned char value)
{
    for (SIZE_T i = 0; i < size; i++)
        if (block[i] != value) return 0;
    return 1;
}

/* Overruns every other block of `size` + 0..7 bytes, then replaces them all. */
static int survives(HANDLE heap, SIZE_T size)
{
    static unsigned char *blocks[COUNT];
    int intact = 1;
    for (int round = 0; round < 3; round++) {
        for (int i = 0; i < COUNT; i++) {
            blocks[i] = HeapAlloc(heap, 0, size + i % 8);
            memset(blocks[i], i, size + i % 8);
        }
        for (int i = 0; i < COUNT; i += 2) memset(blocks[i] + size + i % 8, 0, PAST);
        for (int i = 0; i < COUNT; i++)
            intact &= HeapSize(heap, 0, blocks[i]) == size + i % 8 && holds(blocks[i], size + i % 8, i);
        intact &= HeapValidate(heap, 0, NULL);
        for (int i = 0; i < COUNT; i++) intact &= HeapFree(heap, 0, blocks[(i * 5 + round) % COUNT]);
    }
    return intact && HeapValidate(heap, 0, NULL);
}

/* Few enough blocks to stay outside the low-fragmentation heap. */
static int packs_small_blocks(void)
{
    HANDLE heap = HeapCreate(0, 0x1000, 0);
    unsigned char *last = HeapAlloc(heap, 0, 16);
    int packed = last != NULL;
    for (int i = 0; i < 7; i++) {
        unsigned char *next = HeapAlloc(heap, 0, 16);
        packed &= next - last == 24;
        last = next;
    }
    return HeapDestroy(heap) && packed;
}

int main(void)
{
    check("packed", packs_small_blocks());
    HANDLE heap = HeapCreate(0, 0x1000, 0);
    /* Too large for a bin to fill up before the first overruns. */
    check("plain", survives(heap, 0x1e80));
    check("small", survives(heap, 0x28));
    ULONG mode = 0;
    check("lfh_enabled", HeapQueryInformation(heap, HeapCompatibilityInformation, &mode, sizeof(mode), NULL) && mode == 2);
    check("lfh", survives(heap, 0x28) && survives(heap, 0x100) && survives(heap, 0x1e80));
    unsigned char *block = HeapAlloc(heap, 0, 0x28);
    memset(block, 7, 0x28);
    block = HeapReAlloc(heap, 0, block, 0x60);
    memset(block + 0x60, 0, PAST);
    check("resized", holds(block, 0x28, 7) && HeapFree(heap, 0, block) && HeapValidate(heap, 0, NULL));
    HeapDestroy(heap);
    return failures ? 1 : 0;
}
