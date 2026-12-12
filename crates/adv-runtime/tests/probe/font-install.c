/* Font files installed on the guest machine, shipped in the game's directory
 * or imported by the player, as GDI and DirectWrite see them, the player's
 * family choice in both, and files added without FR_PRIVATE, which every
 * process of the session sees.
 * Build: i686-w64-mingw32-gcc -O2 -Wall font-install.c -o font-install.exe -lgdi32 -ladvapi32 -lshell32 -ldwrite -lole32 -luuid */
#define COBJMACROS
#include <windows.h>
#include <initguid.h>
#include <shlobj.h>
#include <dwrite.h>
#include <stdio.h>
#include <string.h>

static const WCHAR fonts_key[] = L"Software\\Microsoft\\Windows NT\\CurrentVersion\\Fonts";

static DWORD file_size(const WCHAR *path)
{
    HANDLE file = CreateFileW(path, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
    DWORD size;
    if (file == INVALID_HANDLE_VALUE) return 0;
    size = GetFileSize(file, NULL);
    CloseHandle(file);
    return size;
}

/* Whether a request for `face` realizes the font file at `path`. */
static int realizes(HDC dc, const WCHAR *face, const WCHAR *path, DWORD table)
{
    HFONT font = CreateFontW(-20, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET,
                             0, 0, 0, 0, face);
    HFONT old = SelectObject(dc, font);
    DWORD size = GetFontData(dc, table, 0, NULL, 0);
    SelectObject(dc, old);
    DeleteObject(font);
    return size != GDI_ERROR && size == file_size(path);
}

static void user_fonts(WCHAR *path)
{
    SHGetFolderPathW(NULL, CSIDL_LOCAL_APPDATA, NULL, 0, path);
    lstrcatW(path, L"\\Microsoft\\Windows\\Fonts");
}

static int set_value(HKEY root, const WCHAR *name, const WCHAR *value)
{
    HKEY key;
    LONG status = RegCreateKeyExW(root, fonts_key, 0, NULL, 0, KEY_SET_VALUE, NULL, &key, NULL);
    if (status) return 0;
    status = RegSetValueExW(key, name, 0, REG_SZ, (const BYTE *)value,
                            (lstrlenW(value) + 1) * sizeof(WCHAR));
    RegCloseKey(key);
    return !status;
}

/* The index of `name`'s family in DirectWrite's system collection, or -1. */
static int family(IDWriteFontCollection *fonts, const WCHAR *name)
{
    UINT32 index;
    BOOL exists = FALSE;
    if (FAILED(IDWriteFontCollection_FindFamilyName(fonts, name, &index, &exists)) || !exists)
        return -1;
    return index;
}

/* The design metrics and glyph count of the first font of `name`'s family. */
static int face_identity(IDWriteFontCollection *fonts, const WCHAR *name,
                         DWRITE_FONT_METRICS *metrics, UINT16 *glyphs)
{
    IDWriteFontFamily *family_object;
    IDWriteFont *font;
    IDWriteFontFace *face;
    int index = family(fonts, name);
    if (index < 0 || FAILED(IDWriteFontCollection_GetFontFamily(fonts, index, &family_object)))
        return 0;
    if (FAILED(IDWriteFontFamily_GetFont(family_object, 0, &font))) return 0;
    if (FAILED(IDWriteFont_CreateFontFace(font, &face))) return 0;
    IDWriteFontFace_GetMetrics(face, metrics);
    *glyphs = IDWriteFontFace_GetGlyphCount(face);
    IDWriteFontFace_Release(face);
    IDWriteFont_Release(font);
    IDWriteFontFamily_Release(family_object);
    return 1;
}

/* Print whether DirectWrite's system collection has each installed family,
   and whether the player's choice draws with the same face as in GDI. */
static void directwrite(void)
{
    static const WCHAR *installed[] = {
        L"ADV Clipped Fixture", L"\x6d4b\x8bd5\x5b57\x4f53",
        L"ADV Japanese CFF Fixture", L"ADV Japanese Fixture",
    };
    IDWriteFactory *factory;
    IDWriteFontCollection *fonts;
    int i;
    if (FAILED(DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED, &IID_IDWriteFactory,
                                   (IUnknown **)&factory))
        || FAILED(IDWriteFactory_GetSystemFontCollection(factory, &fonts, FALSE))) {
        printf("dwrite=0\n");
        return;
    }
    printf("dwrite");
    for (i = 0; i < sizeof(installed) / sizeof(installed[0]); ++i)
        printf(" %d", family(fonts, installed[i]) >= 0);
    {
        DWRITE_FONT_METRICS chosen, target;
        UINT16 chosen_glyphs, target_glyphs;
        printf(" chosen=%d\n",
               face_identity(fonts, L"ADV Host Choice", &chosen, &chosen_glyphs)
                   && face_identity(fonts, L"ADV Japanese Fixture", &target, &target_glyphs)
                   && !memcmp(&chosen, &target, sizeof(chosen)) && chosen_glyphs == target_glyphs);
    }
    IDWriteFontCollection_Release(fonts);
    IDWriteFactory_Release(factory);
}

/* Run this program with `mode` and return its exit code. */
static DWORD child(const char *mode)
{
    STARTUPINFOA startup = { sizeof(startup) };
    PROCESS_INFORMATION process;
    char command[64];
    DWORD code = 0;
    sprintf(command, "font-install.exe %s", mode);
    if (!CreateProcessA(NULL, command, NULL, NULL, FALSE, 0, NULL, NULL, &startup, &process))
        return 0;
    if (WaitForSingleObject(process.hProcess, 30000) != WAIT_OBJECT_0
        || !GetExitCodeProcess(process.hProcess, &code))
        code = 0;
    CloseHandle(process.hThread);
    CloseHandle(process.hProcess);
    return code;
}

int main(int argc, char **argv)
{
    HDC dc = CreateCompatibleDC(NULL);
    WCHAR user[MAX_PATH], legacy[MAX_PATH];
    const char *mode = argc > 1 ? argv[1] : "";
    user_fonts(user);
    lstrcpyW(legacy, user);
    lstrcatW(legacy, L"\\legacy.ttf");
    if (!strcmp(mode, "install")) {
        /* As an installer does: copy into the Fonts folder and name the file
           there, and install another file for this user only. */
        int ok = CopyFileW(L"setup\\clipped.ttf", L"C:\\windows\\Fonts\\advclip.ttf", FALSE)
              && set_value(HKEY_LOCAL_MACHINE, L"ADV Clipped Fixture (TrueType)", L"advclip.ttf");
        ok &= SHCreateDirectoryExW(NULL, user, NULL) == ERROR_SUCCESS
              && CopyFileW(L"setup\\legacy.ttf", legacy, FALSE)
              && set_value(HKEY_CURRENT_USER, L"\x6d4b\x8bd5\x5b57\x4f53 (TrueType)", legacy);
        printf("install=%d\n", ok);
        return ok ? 0 : 2;
    }
    if (!strcmp(mode, "shared"))
        return realizes(dc, L"ADV Resource Fixture", L"data\\public.ttf", 0)
            && !realizes(dc, L"ADV Collection One", L"data\\collection.ttc", 0x66637474);
    if (!strcmp(mode, "removed"))
        return !realizes(dc, L"ADV Resource Fixture", L"data\\public.ttf", 0);
    {
        int installed = realizes(dc, L"ADV Clipped Fixture", L"C:\\windows\\Fonts\\advclip.ttf", 0);
        int per_user = realizes(dc, L"\x6d4b\x8bd5\x5b57\x4f53", legacy, 0);
        int game = realizes(dc, L"ADV Japanese CFF Fixture", L"font\\cff.otf", 0);
        int imported = realizes(dc, L"ADV Japanese Fixture", L"setup\\japanese.ttf", 0);
        int chosen = realizes(dc, L"ADV Host Choice", L"setup\\japanese.ttf", 0);
        int shared, own, removed;
        /* Families nothing provides; the session reports the first only. */
        realizes(dc, L"ADV Absent Family", L"font\\cff.otf", 0);
        realizes(dc, L"System", L"font\\cff.otf", 0);
        printf("installed=%d user=%d game=%d imported=%d\n", installed, per_user, game, imported);
        printf("chosen=%d\n", chosen);
        directwrite();
        shared = AddFontResourceW(L"data\\public.ttf") == 1;
        own = AddFontResourceExW(L"data\\collection.ttc", FR_PRIVATE, NULL) == 2
              && realizes(dc, L"ADV Collection One", L"data\\collection.ttc", 0x66637474);
        shared &= child("shared") == 1;
        removed = RemoveFontResourceW(L"data\\public.ttf") == 1 && child("removed") == 1;
        printf("shared=%d private=%d removed=%d\n", shared, own, removed);
    }
    return 0;
}
