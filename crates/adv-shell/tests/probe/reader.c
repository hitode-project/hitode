/* Authored x86 text reader. The export alias exercises the upstream
 * Retouch callback using its public DLL lookup and first stack argument.
 * Build: i686-w64-mingw32-gcc -O2 -Wall -shared reader.c -o resident.dll */

__asm__(".section .drectve\n"
        ".ascii \" -export:?printSub@RetouchPrintManager@@AAE_NPBDAAVUxPrintData@@K@Z=print_text\"\n"
        ".text");

__declspec(dllexport) int __attribute__((thiscall))
print_text(void *self, const char *text, void *data, unsigned long length)
{
    return text[0] != 0;
}
