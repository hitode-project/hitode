/* Build: i686-w64-mingw32-gcc -O2 -Wall regional_locale.c -o regional_locale.exe -ladvapi32 -luser32
 * Build: i686-w64-mingw32-gcc -O2 -Wall -DNO_USER32 regional_locale.c -o regional_locale_console.exe -ladvapi32
 * Checks full regional emulation across locales, time zones, GeoID, registry, console-only processes and NtTerminateThread exit. */
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef LONG (NTAPI *nt_terminate_thread_fn)(HANDLE, LONG);

static int read_reg_str(HKEY root, const wchar_t *subkey, const wchar_t *name, wchar_t *out, DWORD chars)
{
    HKEY key;
    DWORD type = 0;
    DWORD size = chars * sizeof(wchar_t);
    LONG rc;

    out[0] = 0;
    if (RegOpenKeyExW(root, subkey, 0, KEY_READ, &key) != ERROR_SUCCESS)
        return 0;
    rc = RegQueryValueExW(key, name, NULL, &type, (LPBYTE)out, &size);
    RegCloseKey(key);
    if (rc != ERROR_SUCCESS || type != REG_SZ)
        return 0;
    out[chars - 1] = 0;
    return 1;
}

static int read_reg_dword(HKEY root, const wchar_t *subkey, const wchar_t *name, DWORD *out)
{
    HKEY key;
    DWORD type = 0;
    DWORD size = sizeof(DWORD);
    LONG rc;

    *out = 0;
    if (RegOpenKeyExW(root, subkey, 0, KEY_READ, &key) != ERROR_SUCCESS)
        return 0;
    rc = RegQueryValueExW(key, name, NULL, &type, (LPBYTE)out, &size);
    RegCloseKey(key);
    return rc == ERROR_SUCCESS && type == REG_DWORD && size == sizeof(DWORD);
}

static long long filetime_to_i64(const FILETIME *ft)
{
    ULARGE_INTEGER u;
    u.LowPart = ft->dwLowDateTime;
    u.HighPart = ft->dwHighDateTime;
    return (long long)u.QuadPart;
}

static int report(const char *tag)
{
    UINT acp = GetACP();
    UINT oemcp = GetOEMCP();
    LCID sys_lcid = GetSystemDefaultLCID();
    LCID user_lcid = GetUserDefaultLCID();
    LCID thread_lcid = GetThreadLocale();
    LANGID sys_ui = GetSystemDefaultUILanguage();
    LANGID user_ui = GetUserDefaultUILanguage();
    GEOID geo_id = GetUserGeoID(GEOCLASS_NATION);
#ifndef NO_USER32
    HKL kbd = GetKeyboardLayout(0);
    int kbd_type = GetKeyboardType(0);
#endif

    TIME_ZONE_INFORMATION tzi;
    DYNAMIC_TIME_ZONE_INFORMATION dtzi;
    SYSTEMTIME utc, local;
    FILETIME ft_utc, ft_local;
    long long offset_min;

    wchar_t locale_name[64] = {0};
    wchar_t reg_acp[32], reg_oemcp[32], reg_maccp[32];
    wchar_t reg_lang_def[32], reg_lang_inst[32], reg_nls_locale[32];
    wchar_t reg_tz_key[128], reg_tz_std[128], reg_tz_dlt[128];
    wchar_t reg_intl_locale[32], reg_intl_name[64];
    wchar_t reg_geo_nation[32], reg_geo_name[32];
    wchar_t reg_preload[32];
    DWORD reg_tz_bias = 0, reg_tz_active = 0;
    int std_plain = 0;

    memset(&tzi, 0, sizeof(tzi));
    memset(&dtzi, 0, sizeof(dtzi));
    if (GetTimeZoneInformation(&tzi) == TIME_ZONE_ID_INVALID)
        return 10;
    if (GetDynamicTimeZoneInformation(&dtzi) == TIME_ZONE_ID_INVALID)
        return 11;

    GetSystemTime(&utc);
    GetLocalTime(&local);
    if (!SystemTimeToFileTime(&utc, &ft_utc) || !SystemTimeToFileTime(&local, &ft_local))
        return 12;
    /* Round to nearest minute in case the second rolled over between calls. */
    offset_min = (filetime_to_i64(&ft_local) - filetime_to_i64(&ft_utc)) / 10000000LL;
    if (offset_min >= 0)
        offset_min = (offset_min + 30) / 60;
    else
        offset_min = (offset_min - 30) / 60;

    GetLocaleInfoW(LOCALE_USER_DEFAULT, LOCALE_SNAME, locale_name, 64);

    if (!read_reg_str(HKEY_LOCAL_MACHINE, L"System\\CurrentControlSet\\Control\\Nls\\Codepage", L"ACP", reg_acp, 32))
        return 20;
    if (!read_reg_str(HKEY_LOCAL_MACHINE, L"System\\CurrentControlSet\\Control\\Nls\\Codepage", L"OEMCP", reg_oemcp, 32))
        return 21;
    if (!read_reg_str(HKEY_LOCAL_MACHINE, L"System\\CurrentControlSet\\Control\\Nls\\Codepage", L"MACCP", reg_maccp, 32))
        return 22;
    if (!read_reg_str(HKEY_LOCAL_MACHINE, L"System\\CurrentControlSet\\Control\\Nls\\Language", L"Default", reg_lang_def, 32))
        return 23;
    if (!read_reg_str(HKEY_LOCAL_MACHINE, L"System\\CurrentControlSet\\Control\\Nls\\Language", L"InstallLanguage", reg_lang_inst, 32))
        return 24;
    if (!read_reg_str(HKEY_LOCAL_MACHINE, L"System\\CurrentControlSet\\Control\\Nls\\Locale", L"", reg_nls_locale, 32))
        return 25;
    if (!read_reg_dword(HKEY_LOCAL_MACHINE, L"System\\CurrentControlSet\\Control\\TimeZoneInformation", L"Bias", &reg_tz_bias))
        return 26;
    if (!read_reg_dword(HKEY_LOCAL_MACHINE, L"System\\CurrentControlSet\\Control\\TimeZoneInformation", L"ActiveTimeBias", &reg_tz_active))
        return 27;
    if (!read_reg_str(HKEY_LOCAL_MACHINE, L"System\\CurrentControlSet\\Control\\TimeZoneInformation", L"TimeZoneKeyName", reg_tz_key, 128))
        return 28;
    if (!read_reg_str(HKEY_LOCAL_MACHINE, L"System\\CurrentControlSet\\Control\\TimeZoneInformation", L"StandardName", reg_tz_std, 128))
        return 29;
    if (!read_reg_str(HKEY_LOCAL_MACHINE, L"System\\CurrentControlSet\\Control\\TimeZoneInformation", L"DaylightName", reg_tz_dlt, 128))
        return 34;
    if (!read_reg_str(HKEY_CURRENT_USER, L"Control Panel\\International", L"Locale", reg_intl_locale, 32))
        return 30;
    if (!read_reg_str(HKEY_CURRENT_USER, L"Control Panel\\International", L"LocaleName", reg_intl_name, 64))
        return 31;
    if (!read_reg_str(HKEY_CURRENT_USER, L"Control Panel\\International\\Geo", L"Nation", reg_geo_nation, 32))
        return 32;
    if (!read_reg_str(HKEY_CURRENT_USER, L"Control Panel\\International\\Geo", L"Name", reg_geo_name, 32))
        return 33;
    if (!read_reg_str(HKEY_CURRENT_USER, L"Keyboard Layout\\Preload", L"1", reg_preload, 32))
        return 35;

    std_plain = dtzi.StandardName[0] != 0 && dtzi.StandardName[0] != L'@' && reg_tz_std[0] != 0 && reg_tz_std[0] != L'@';

#ifdef NO_USER32
    printf("%s:acp=%u oem=%u sys=%04lx user=%04lx thread=%04lx ui=%04x/%04x sname=%ls geo=%ld kbd=nouser32\n",
           tag, acp, oemcp,
           (unsigned long)sys_lcid, (unsigned long)user_lcid, (unsigned long)thread_lcid,
           (unsigned)sys_ui, (unsigned)user_ui, locale_name,
           (long)geo_id);
#else
    printf("%s:acp=%u oem=%u sys=%04lx user=%04lx thread=%04lx ui=%04x/%04x sname=%ls geo=%ld kbd=%04x/%d\n",
           tag, acp, oemcp,
           (unsigned long)sys_lcid, (unsigned long)user_lcid, (unsigned long)thread_lcid,
           (unsigned)sys_ui, (unsigned)user_ui, locale_name,
           (long)geo_id, (unsigned)LOWORD((ULONG_PTR)kbd), kbd_type);
#endif
    printf("%s:tz=%ld/%ld local_off=%lld key=%ls std_plain=%d reg_tz=%ld/%ld/%ls/%ls\n",
           tag, (long)tzi.Bias, (long)dtzi.Bias, offset_min, dtzi.TimeZoneKeyName,
           std_plain, (long)(LONG)reg_tz_bias, (long)(LONG)reg_tz_active, reg_tz_key, reg_tz_dlt);
    printf("%s:reg_nls=%ls/%ls/%ls lang=%ls/%ls loc=%ls intl=%ls/%ls geo=%ls/%ls preload=%ls\n",
           tag, reg_acp, reg_oemcp, reg_maccp, reg_lang_def, reg_lang_inst, reg_nls_locale,
           reg_intl_locale, reg_intl_name, reg_geo_nation, reg_geo_name, reg_preload);
    fflush(stdout);
    return 0;
}

/* What a chosen Windows version, date and environment look like to a program. */
static void report_system(const char *tag)
{
    OSVERSIONINFOA info;
    wchar_t version[32], product[64], csd[64], number[64];
    char own[64], expanded[128];
    SYSTEMTIME now;
    DWORD major = 0;
    int modern;

    memset(&info, 0, sizeof(info));
    info.dwOSVersionInfoSize = sizeof(info);
    GetVersionExA(&info);
    read_reg_str(HKEY_LOCAL_MACHINE, L"Software\\Microsoft\\Windows NT\\CurrentVersion", L"CurrentVersion", version, 32);
    read_reg_str(HKEY_LOCAL_MACHINE, L"Software\\Microsoft\\Windows NT\\CurrentVersion", L"ProductName", product, 64);
    read_reg_str(HKEY_LOCAL_MACHINE, L"Software\\Microsoft\\Windows NT\\CurrentVersion", L"CSDVersion", csd, 64);
    read_reg_str(HKEY_LOCAL_MACHINE, L"Software\\Microsoft\\Windows\\CurrentVersion", L"VersionNumber", number, 64);
    modern = read_reg_dword(HKEY_LOCAL_MACHINE, L"Software\\Microsoft\\Windows NT\\CurrentVersion", L"CurrentMajorVersionNumber", &major);
    printf("%s:win=%lu.%lu.%lu/%lu [%s] reg=%ls/%ls/%ls/%ls/%d/%lu kuser=%lu.%lu/%lu\n", tag,
           info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber & 0xffff, info.dwPlatformId, info.szCSDVersion,
           version, product, csd, number, modern, major,
           *(volatile DWORD *)0x7ffe026c, *(volatile DWORD *)0x7ffe0270, *(volatile DWORD *)0x7ffe0260);
    if (!GetEnvironmentVariableA("HITODE_OWN", own, sizeof(own))) strcpy(own, "(none)");
    if (!GetEnvironmentVariableA("HITODE_EXPANDED", expanded, sizeof(expanded))) strcpy(expanded, "(none)");
    GetSystemTime(&now);
    printf("%s:env=%s/%s date=%04u-%02u-%02u\n", tag, own, expanded, now.wYear, now.wMonth, now.wDay);
    fflush(stdout);
}

int main(int argc, char **argv)
{
    int is_child = 0;
    int spawn_child = 0;
    int drift_geo = 0;
    int drift_locale = 0;
    int terminate_thread = 0;
    int system = 0;
    int i, rc;

    for (i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "--child")) is_child = 1;
        else if (!strcmp(argv[i], "--spawn-child")) spawn_child = 1;
        else if (!strcmp(argv[i], "--drift-geo")) drift_geo = 1;
        else if (!strcmp(argv[i], "--drift-locale")) drift_locale = 1;
        else if (!strcmp(argv[i], "--terminate-thread")) terminate_thread = 1;
        else if (!strcmp(argv[i], "--system")) system = 1;
    }

    rc = report(is_child ? "child" : "main");
    if (rc != 0)
        return rc;
    if (system)
        report_system(is_child ? "child" : "main");

    if (spawn_child) {
        wchar_t path[MAX_PATH];
        wchar_t cmd[MAX_PATH + 32];
        STARTUPINFOW si;
        PROCESS_INFORMATION pi;
        DWORD exit_code = 1;

        if (!GetModuleFileNameW(NULL, path, MAX_PATH))
            return 40;
        swprintf(cmd, MAX_PATH + 32, L"\"%ls\" --child%ls", path, system ? L" --system" : L"");
        memset(&si, 0, sizeof(si));
        si.cb = sizeof(si);
        memset(&pi, 0, sizeof(pi));
        if (!CreateProcessW(path, cmd, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi))
            return 41;
        WaitForSingleObject(pi.hProcess, 15000);
        GetExitCodeProcess(pi.hProcess, &exit_code);
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        if (exit_code != 0)
            return (int)exit_code;
    }

    if (drift_geo) {
        if (!SetUserGeoID(244))
            return 50;
    }

    if (drift_locale) {
        HKEY key;
        const wchar_t stale[] = L"00000409";
        if (RegOpenKeyExW(HKEY_CURRENT_USER, L"Control Panel\\International", 0, KEY_SET_VALUE, &key) != ERROR_SUCCESS)
            return 51;
        if (RegSetValueExW(key, L"Locale", 0, REG_SZ, (const BYTE *)stale, sizeof(stale)) != ERROR_SUCCESS) {
            RegCloseKey(key);
            return 52;
        }
        RegCloseKey(key);
    }

    if (terminate_thread) {
        HMODULE ntdll = GetModuleHandleW(L"ntdll.dll");
        nt_terminate_thread_fn term = ntdll
            ? (nt_terminate_thread_fn)GetProcAddress(ntdll, "NtTerminateThread")
            : NULL;
        if (!term)
            return 53;
        term(GetCurrentThread(), 0);
        return 54;
    }

    return 0;
}
