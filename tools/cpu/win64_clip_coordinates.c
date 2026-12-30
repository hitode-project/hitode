// A freestanding coordinate calculation for the AMD64 interpreter probe.
typedef unsigned u32;
#define WIN64 __attribute__((ms_abi, noipa))

static WIN64 int clip(int coordinate, int limit)
{
    if (coordinate < 0)
        return 0;
    if (coordinate > limit)
        return limit;
    return coordinate;
}

WIN64 u32 entry(void)
{
    int left = clip(-7, 10), middle = clip(3, 10), right = clip(17, 10);
    return (u32)(left + middle + right);
}
