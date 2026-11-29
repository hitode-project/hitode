/* Authored text probe oracle (EXEC-PROBE-1): `show` loads its argument, a
 * string's address, into EAX right after the marker `mov $0x5aa5a55a, %ecx`,
 * so a probe on that load reading its outputs copies the string. main
 * waits once, so the session binds probes before it shows "Hi" and then
 * "there". Exits with 0.
 * Build: i686-w64-mingw32-gcc -O2 -Wall text-probes.c -o text-probes.exe */
#include <windows.h>

__asm__(".text\n"
        ".globl _show\n"
        "_show:\n"
        "  movl $0x5aa5a55a, %ecx\n"
        "  movl 4(%esp), %eax\n"
        "  ret\n");
int show(const char *text);

int main(void)
{
    Sleep(1);
    show("Hi");
    show("there");
    return 0;
}
