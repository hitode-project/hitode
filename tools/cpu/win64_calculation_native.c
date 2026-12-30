// Native Linux caller for a self-authored Windows x64 calculation probe.
#include <stdio.h>

#ifdef WIN64_WIDE_RESULT
typedef unsigned long long result_t;
#else
typedef unsigned result_t;
#endif

extern __attribute__((ms_abi)) result_t entry(void);

int main(void)
{
    result_t actual = entry();
    if (actual != (result_t)WIN64_EXPECTED) {
        fprintf(stderr, "Native calculation returned %llu, expected %llu\n",
                (unsigned long long)actual, (unsigned long long)WIN64_EXPECTED);
        return 1;
    }
    return 0;
}
