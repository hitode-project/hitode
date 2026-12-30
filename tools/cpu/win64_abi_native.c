// Native Linux caller for an authored Windows x64 integer ABI probe.
#include <stdint.h>
#include <stdio.h>

#ifndef ABI_EXPECTED_STATUS
#define ABI_EXPECTED_STATUS 0
#endif

extern __attribute__((ms_abi)) int hitode_win64_abi_entry(void);
extern __attribute__((ms_abi)) uint64_t hitode_win64_abi_mix(
    uint64_t, uint64_t, uint64_t, uint64_t, uint64_t);

static int check(uint64_t a, uint64_t b, uint64_t c, uint64_t d, uint64_t e)
{
    uint64_t sum = a + b;
    uint64_t rotated = (sum << 7) | (sum >> 57);
    uint64_t expected = ((rotated ^ c) - d) ^ e;
    uint64_t actual = hitode_win64_abi_mix(a, b, c, d, e);
    return actual == expected;
}

int main(void)
{
    if (hitode_win64_abi_entry() != ABI_EXPECTED_STATUS ||
        !check(0x1201020304050607, 0x2202030405060708, 0x3203040506070809,
               0x420405060708090a, 0x5205060708090a0b) ||
        !check(UINT64_MAX, 2, 0x8765432100000000, 7, 0x12345678ffffffff)) {
        fputs("Windows x64 integer ABI probe failed\n", stderr);
        return 1;
    }
    puts("Windows x64 integer ABI probe passed natively");
    return 0;
}
