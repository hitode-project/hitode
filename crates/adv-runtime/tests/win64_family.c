/* Build at both widths. Check the server startup block from inside the child. */
#include <windows.h>
#include <tlhelp32.h>
#include <wchar.h>
#include <stdlib.h>
#include <stdio.h>

static int child(void)
{
    WCHAR value[64], directory[MAX_PATH];
    DWORD written;
    if (wcscmp(GetCommandLineW(), L"\"custom name\" child \"two words\"")) return 21;
    if (!GetEnvironmentVariableW(L"FAMILY_PROBE", value, 64) ||
        wcscmp(value, L"passed through Wine")) return 22;
    if (!GetCurrentDirectoryW(MAX_PATH, directory) ||
        wcscmp(wcsrchr(directory, L'\\') + 1, L"work")) return 23;
    if (!WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), "child", 5, &written, NULL) || written != 5)
        return 24;
    return 73;
}

static HANDLE number(const char *arg)
{
    return (HANDLE)(ULONG_PTR)strtoul(arg, NULL, 10);
}

static int wait_exit(HANDLE process, DWORD expected)
{
    DWORD code;
    if (WaitForSingleObject(process, 10000) != WAIT_OBJECT_0) return 31;
    if (!GetExitCodeProcess(process, &code)) return 32;
    return code == expected ? 0 : 2000 + code;
}

static int exchange(HANDLE process, DWORD *remote)
{
    DWORD value;
    SIZE_T count;
    if (!ReadProcessMemory(process, remote, &value, sizeof(value), &count))
        return 3000 + GetLastError();
    if (count != sizeof(value) || value != 123) return 33;
    value = 456;
    if (!WriteProcessMemory(process, remote, &value, sizeof(value), &count))
        return 4000 + GetLastError();
    return count == sizeof(value) ? 0 : 34;
}

/* Signal the peer and block in the same slice, in both directions. The
 * native pair also exercises target addresses above the 32-bit ceiling. */
static int sync_probe(int argc, char **argv)
{
    int child = argc == 5;
    int high = !strcmp(argv[1], "high");
    DWORD *address = (DWORD *)(ULONG_PTR)0x35000000;
#ifdef _WIN64
    if (high) address = (DWORD *)0x235000000ULL;
#endif
    volatile DWORD *local = VirtualAlloc(address, 4096, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    if (!local) return 35;
    *local = 123;
    if (child) {
        HANDLE parent = number(argv[2]), ready = number(argv[3]), reply = number(argv[4]);
        if (!SetEvent(ready) || WaitForSingleObject(reply, 10000) != WAIT_OBJECT_0) return 36;
        if (*local != 456) return 37;
        int result = exchange(parent, address);
        if (result) return result;
        if (!SetEvent(ready)) return 38;
        return 74;
    }

    HANDLE self = GetCurrentProcess(), parent;
    if (!DuplicateHandle(self, self, self, &parent, 0, TRUE, DUPLICATE_SAME_ACCESS)) return 39;
    SECURITY_ATTRIBUTES sa = { sizeof(sa), NULL, TRUE };
    HANDLE ready = CreateEventW(&sa, FALSE, FALSE, NULL);
    HANDLE reply = CreateEventW(&sa, FALSE, FALSE, NULL);
    WCHAR command[128];
    BOOL launcher = !strcmp(argv[1], "launcher");
    _snwprintf(command, 128, L"probe %ls %u %u %u",
               launcher ? L"wait" : high ? L"high" : L"sync",
               (unsigned)(ULONG_PTR)parent, (unsigned)(ULONG_PTR)ready, (unsigned)(ULONG_PTR)reply);
    STARTUPINFOW si = { .cb = sizeof(si) };
    PROCESS_INFORMATION pi;
    if (!CreateProcessW(!strcmp(argv[1], "sync32") ? L"probe32.exe" : L"probe64.exe",
                        command, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi))
        return 1000 + GetLastError();
    if (launcher) return 71;
    if (WaitForSingleObject(ready, 10000) != WAIT_OBJECT_0) return 40;
    int result = exchange(pi.hProcess, address);
    if (result) return result;
    ULONGLONG start = GetTickCount64();
    if (!SetEvent(reply)) return 41;
    HANDLE done[] = {ready, pi.hProcess};
    DWORD signaled = WaitForMultipleObjects(2, done, FALSE, 10000);
    if (GetTickCount64() - start >= 10000) return 43;
    result = wait_exit(pi.hProcess, 74);
    if (result) return result;
    if (signaled != WAIT_OBJECT_0 || *local != 456) return 42;
    VirtualFree(address, 0, MEM_RELEASE);
    return 0;
}

int main(int argc, char **argv)
{
#ifdef _WIN64
    WCHAR actual[MAX_PATH], module[MAX_PATH];
    DWORD length = MAX_PATH;
    if (!GetModuleFileNameW(NULL, module, MAX_PATH) ||
        !QueryFullProcessImageNameW(GetCurrentProcess(), 0, actual, &length) ||
        length != wcslen(module) || _wcsicmp(actual, module)) return 27;
    HANDLE snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
    PROCESSENTRY32W entry = { .dwSize = sizeof(entry) };
    BOOL found = Process32FirstW(snapshot, &entry);
    while (found && entry.th32ProcessID != GetCurrentProcessId())
        found = Process32NextW(snapshot, &entry);
    CloseHandle(snapshot);
    if (!found || !entry.cntThreads || _wcsicmp(entry.szExeFile, wcsrchr(module, L'\\') + 1))
        return 28;
#endif
    if (argc == 3 && !strcmp(argv[1], "child")) return child();
    if (argc == 2 && !strcmp(argv[1], "delay")) {
        ULONGLONG start = GetTickCount64();
        Sleep(30000);
        return GetTickCount64() - start >= 29990 ? 0 : 25;
    }
    if (argc < 2) return 10;
    if (!strcmp(argv[1], "delay32") || !strcmp(argv[1], "delay64")) {
        STARTUPINFOW si = { .cb = sizeof(si) };
        PROCESS_INFORMATION pi;
        WCHAR command[] = L"probe delay";
        if (!CreateProcessW(argv[1][5] == '3' ? L"probe32.exe" : L"probe64.exe",
                            command, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi))
            return 1000 + GetLastError();
        return 26;
    }
    if (!strcmp(argv[1], "siblings")) {
        char *first[] = { argv[0], "sync64" };
        char *second[] = { argv[0], "sync32" };
        int result = sync_probe(2, first);
        return result ? result : sync_probe(2, second);
    }
    if (!strcmp(argv[1], "hidden")) Sleep(INFINITE);
    if (!strcmp(argv[1], "wait")) {
        int result = wait_exit(number(argv[2]), 71);
        return result ? result : 75;
    }
    if (!strncmp(argv[1], "sync", 4) || !strcmp(argv[1], "high") ||
        !strcmp(argv[1], "launcher")) return sync_probe(argc, argv);
    WCHAR image[MAX_PATH], directory[MAX_PATH], command[] = L"\"custom name\" child \"two words\"";
    WCHAR environment[] = L"FAMILY_PROBE=passed through Wine\0SystemDrive=C:\0SystemRoot=C:\\windows\0";
    SECURITY_ATTRIBUTES attributes = {sizeof(attributes), NULL, TRUE};
    STARTUPINFOW si = {.cb = sizeof(si), .dwFlags = STARTF_USESTDHANDLES};
    PROCESS_INFORMATION pi;
    if (!strcmp(argv[1], "sysnative"))
        wcscpy(image, L"C:\\WiNdOwS\\SySnAtIvE\\wideprobe.exe");
    else GetFullPathNameW(argv[1][0] == '3' ? L"probe32.exe" : L"probe64.exe", MAX_PATH, image, NULL);
    GetFullPathNameW(L"work", MAX_PATH, directory, NULL);
    si.hStdOutput = CreateFileW(L"result", GENERIC_WRITE, FILE_SHARE_READ, &attributes,
                                CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
    if (si.hStdOutput == INVALID_HANDLE_VALUE) return 11;
    si.hStdError = si.hStdOutput;
    if (!CreateProcessW(image, command, NULL, NULL, TRUE, CREATE_UNICODE_ENVIRONMENT,
                        environment, directory, &si, &pi)) return 1000 + GetLastError();
    CloseHandle(si.hStdOutput);
    CloseHandle(pi.hThread);
    if (argc == 3) return 0;
    if (WaitForSingleObject(pi.hProcess, INFINITE) != WAIT_OBJECT_0) return 12;
    DWORD code;
    if (!GetExitCodeProcess(pi.hProcess, &code)) return 13;
    CloseHandle(pi.hProcess);
    return code == 73 ? 0 : 2000 + code;
}
