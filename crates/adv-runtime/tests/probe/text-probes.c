/* Authored text probe oracle (EXEC-PROBE-1, WINE-UNIX-15).
 * `show` loads the submitted string's address right after its marker.
 * `present` marks the first logical display frame for each sentence.
 * Neither marker requires input. Exits with 0.
 * Build: i686-w64-mingw32-gcc -O2 -Wall text-probes.c -o text-probes.exe */
#include <windows.h>

__asm__(".text\n"
        ".globl _show\n"
        "_show:\n"
        "  movl $0x5aa5a55a, %ecx\n"
        "  movl 4(%esp), %eax\n"
        "  ret\n"
        ".globl _present\n"
        "_present:\n"
        "  movl $0x5aa5a55b, %ecx\n"
        "  ret\n");
int show(const char *text);
void present(void);

int main(void)
{
    Sleep(1);
    show("Hi");
    present();
    show("there");
    present();
    return 0;
}
