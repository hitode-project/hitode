/* Hold the authored first display while the host checks its capture. */
static void text_phase_frame(unsigned index)
{
    if (GetFileAttributesA("text-hook-frame-check") == INVALID_FILE_ATTRIBUTES) return;
    char shown[] = "text-hook-shown-0", resume[] = "text-hook-resume-0";
    shown[sizeof shown - 2] += index;
    resume[sizeof resume - 2] += index;
    HANDLE marker = CreateFileA(shown, GENERIC_WRITE, FILE_SHARE_READ, NULL,
                               CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
    if (marker == INVALID_HANDLE_VALUE) ExitProcess(38);
    CloseHandle(marker);
    HANDLE signal = CreateFileA(resume, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL,
                               OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (signal == INVALID_HANDLE_VALUE) ExitProcess(39);
    while (1) {
        BYTE ready;
        DWORD count;
        if (SetFilePointer(signal, 0, NULL, FILE_BEGIN) != 0 ||
            !ReadFile(signal, &ready, 1, &count, NULL)) ExitProcess(40);
        if (count == 1 && ready) break;
        Sleep(1);
    }
    CloseHandle(signal);
}
