/*
 * Authored Windows x64 scalar-double ABI probe. Use the GCC and binutils
 * recipe in win64_stack_frame.c with this source and --entry hitode_win64_sse2.
 * The native caller checks all RAX bits (8.75 = 0x4021800000000000); the
 * corresponding low 32-bit Windows exit status is zero. Generated binaries
 * are test artifacts, not committed.
 */
typedef unsigned long long u64;

#ifdef HITODE_NATIVE_ORACLE

extern __attribute__((ms_abi)) u64 hitode_win64_sse2(void);

int main(void)
{
    return hitode_win64_sse2() != 0x4021800000000000ULL;
}

#else

union bits { u64 integer; double value; };

static __attribute__((ms_abi, noipa)) double combine(double, double, double, double, double);

__attribute__((ms_abi, noipa)) u64 hitode_win64_sse2(void)
{
    volatile u64 values[5];
    values[0] = 0x3ff8000000000000ULL;
    values[1] = 0x4002000000000000ULL;
    values[2] = 0x4020000000000000ULL;
    values[3] = 0x3ff0000000000000ULL;
    values[4] = 0x4010000000000000ULL;
    union bits a = {.integer = values[0]}, b = {.integer = values[1]},
        c = {.integer = values[2]}, d = {.integer = values[3]}, e = {.integer = values[4]};
    double live = (union bits){.integer = values[0]}.value;
    union bits answer = {.value = combine(a.value, b.value, c.value, d.value, e.value) + live};
    return answer.integer;
}

static __attribute__((ms_abi, noipa)) double combine(double a, double b, double c, double d, double e)
{
    return ((a + b) * c - d) / e;
}

#endif
