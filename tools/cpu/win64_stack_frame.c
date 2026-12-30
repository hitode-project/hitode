/*
 * Compile and check the authored MS x64 stack probe on an x86-64 Linux host.
 * Replace SRC with this file and run in a scratch directory:
 *
 *   gcc -O1 -fno-toplevel-reorder -ffreestanding -fno-omit-frame-pointer \
 *      -fno-stack-protector -fno-asynchronous-unwind-tables -c "$SRC" -o frame.o
 *   gcc -DHITODE_NATIVE_ORACLE "$SRC" frame.o -o native && ./native
 *   objcopy --only-section=.text -O pe-x86-64 frame.o frame.obj
 *   ld -m i386pep --subsystem console --strip-all --no-insert-timestamp \
 *      --image-base 0x140000000 --entry hitode_win64_stack_frame frame.obj -o frame.exe
 *   objcopy -O binary -j .text frame.o native.text
 *   objcopy -O binary -j .text frame.exe guest.text
 *   cmp -n "$(wc -c < native.text)" native.text guest.text
 *
 * The native caller checks the entire RAX result 0x4400579bec. Windows
 * process exit status uses the low 32 bits, 0x00579bec. The PE contains
 * no system imports and is generated for tests, not committed.
 */
typedef unsigned long long u64;

#ifdef HITODE_NATIVE_ORACLE

extern __attribute__((ms_abi)) u64 hitode_win64_stack_frame(void);

int main(void)
{
    return hitode_win64_stack_frame() != 0x4400579becULL;
}

#else

static __attribute__((ms_abi, noipa)) u64 sum5(u64, u64, u64, u64, u64);

__attribute__((ms_abi, noipa)) u64 hitode_win64_stack_frame(void)
{
    volatile u64 spills[3];
    spills[0] = 0x1100000007ULL;
    spills[1] = 0x220000000bULL;
    spills[2] = 0x440000000dULL;
    u64 live = spills[0] + spills[1];
    u64 result = sum5(spills[0], spills[1], spills[2], 0x123456, 0x456789);
    return result ^ live;
}

static __attribute__((ms_abi, noipa)) u64 sum5(u64 a, u64 b, u64 c, u64 d, u64 e)
{
    return (a + b + c + d + e) ^ ((u64)__builtin_frame_address(0) & 15);
}

#endif
