/* Build at both widths. Check the server startup block from inside the child. */
#include <windows.h>
#include <wchar.h>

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

int main(int argc, char **argv)
{
    if (argc == 3 && !strcmp(argv[1], "child")) return child();
    if (argc == 2 && !strcmp(argv[1], "delay")) {
        ULONGLONG start = GetTickCount64();
        Sleep(30000);
        return GetTickCount64() - start >= 29990 ? 0 : 25;
    }
    if (argc < 2) return 10;
    WCHAR image[MAX_PATH], directory[MAX_PATH], command[] = L"\"custom name\" child \"two words\"";
    WCHAR environment[] = L"FAMILY_PROBE=passed through Wine\0SystemDrive=C:\0SystemRoot=C:\\windows\0";
    SECURITY_ATTRIBUTES attributes = {sizeof(attributes), NULL, TRUE};
    STARTUPINFOW si = {.cb = sizeof(si), .dwFlags = STARTF_USESTDHANDLES};
    PROCESS_INFORMATION pi;
    GetFullPathNameW(argv[1][0] == '3' ? L"probe32.exe" : L"probe64.exe", MAX_PATH, image, NULL);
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
