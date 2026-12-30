// A freestanding signed weighted calculation for the AMD64 interpreter probe.
typedef unsigned u32;
typedef unsigned long long u64;
#define WIN64 __attribute__((ms_abi, noipa))

static WIN64 u64 weighted(const int *values, const int *weights, u32 count)
{
    u64 total = 0;
    for (u32 i = 0; i < count; ++i)
        total += (long long)values[i] * (long long)weights[i];
    return total;
}

WIN64 u32 entry(void)
{
    int values[4], weights[4];
    volatile int *left = values, *right = weights;
    left[0] = -7;
    left[1] = 12;
    left[2] = -3;
    left[3] = 5;
    right[0] = 3;
    right[1] = -1;
    right[2] = 2;
    right[3] = 4;
    volatile union { u64 sum; u32 words[2]; } result;
    result.sum = weighted(values, weights, 4);
    return result.words[1] ^ result.words[0];
}
