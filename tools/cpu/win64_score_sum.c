// A freestanding score calculation authored for the AMD64 interpreter probe.
typedef unsigned u32;
#define WIN64 __attribute__((ms_abi, noipa))

static WIN64 u32 sum(const u32 *values, u32 count)
{
    u32 total = 0;
    for (u32 i = 0; i < count; ++i)
        total += values[i];
    return total;
}

WIN64 u32 entry(void)
{
    u32 values[4];
    volatile u32 *inputs = values;
    inputs[0] = 8;
    inputs[1] = 13;
    inputs[2] = 21;
    inputs[3] = 34;
    return sum(values, 4);
}
