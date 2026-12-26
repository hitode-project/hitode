/* Font files installed on the guest machine, shipped in the game's directory
 * or imported by the player, as GDI and DirectWrite see them, the player's
 * family choice in both, and files added without FR_PRIVATE, which every
 * process of the session sees, even one whose own resources were full when
 * the file was added. A font an installer registers by its path in Program
 * Files is found where the session keeps Program Files.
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

/* DirectWrite's system collection, or NULL. */
static IDWriteFontCollection *system_collection(void)
{
    IDWriteFactory *factory;
    IDWriteFontCollection *fonts = NULL;
    if (FAILED(DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED, &IID_IDWriteFactory,
                                   (IUnknown **)&factory)))
        return NULL;
    if (FAILED(IDWriteFactory_GetSystemFontCollection(factory, &fonts, FALSE))) fonts = NULL;
    IDWriteFactory_Release(factory);
    return fonts;
}

/* Print whether DirectWrite's system collection has each installed family,
   and whether the player's choice draws with the same face as in GDI. */
static void directwrite(void)
{
    static const WCHAR *installed[] = {
        L"ADV Clipped Fixture", L"\x6d4b\x8bd5\x5b57\x4f53",
        L"ADV Japanese CFF Fixture", L"ADV Japanese Fixture",
    };
    IDWriteFontCollection *fonts = system_collection();
    int i;
    if (!fonts) {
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
}

/* Forward declaration: the room check runs children. */
static DWORD child(const char *mode);

/* Whether a file another process adds without FR_PRIVATE while this one's
   own resources are full reaches this one once it frees them. */
static int waits_for_room(HDC dc)
{
    static BYTE data[65536];
    HANDLE file = CreateFileW(L"setup\\clipped.ttf", GENERIC_READ, FILE_SHARE_READ, NULL,
                              OPEN_EXISTING, 0, NULL);
    HANDLE memory[64];
    DWORD size = 0, faces;
    int count = 0, ok;
    if (file == INVALID_HANDLE_VALUE) return 0;
    ok = ReadFile(file, data, sizeof(data), &size, NULL) && size < sizeof(data);
    CloseHandle(file);
    while (ok && count < 64 && (memory[count] = AddFontMemResourceEx(data, size, NULL, &faces)))
        ++count;
    /* Full: the last addition was refused. */
    ok &= count > 0 && count < 64;
    ok &= child("publish") == 1;
    ok &= !realizes(dc, L"ADV Resource Fixture", L"data\\public.ttf", 0);
    while (count > 0) RemoveFontMemResourceEx(memory[--count]);
    ok &= realizes(dc, L"ADV Resource Fixture", L"data\\public.ttf", 0);
    ok &= RemoveFontResourceW(L"data\\public.ttf") == 1;
    return ok;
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
    if (!strcmp(mode, "program")) {
        /* As an installer does that keeps its font in its own folder. */
        int ok = CreateDirectoryW(L"C:\\Program Files\\ADV Fonts", NULL)
              && CopyFileW(L"C:\\windows\\Fonts\\advclip.ttf",
                           L"C:\\Program Files\\ADV Fonts\\clipped.ttf", FALSE)
              && DeleteFileW(L"C:\\windows\\Fonts\\advclip.ttf")
              && set_value(HKEY_LOCAL_MACHINE, L"ADV Clipped Fixture (TrueType)",
                           L"C:\\Program Files\\ADV Fonts\\clipped.ttf");
        printf("program=%d\n", ok);
        return ok ? 0 : 2;
    }
    if (!strcmp(mode, "program-check")) {
        IDWriteFontCollection *fonts = system_collection();
        printf("gdi=%d dwrite=%d\n",
               realizes(dc, L"ADV Clipped Fixture",
                        L"C:\\Program Files\\ADV Fonts\\clipped.ttf", 0),
               fonts && family(fonts, L"ADV Clipped Fixture") >= 0);
        return 0;
    }
    if (!strcmp(mode, "absent")) {
        /* Families nothing provides; the session reports the first only. */
        realizes(dc, L"ADV Absent Family", L"font\\cff.otf", 0);
        realizes(dc, L"System", L"font\\cff.otf", 0);
        return 1;
    }
    if (!strcmp(mode, "publish"))
        return AddFontResourceW(L"data\\public.ttf") == 1;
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
        int shared, own, removed, room;
        WCHAR collection[MAX_PATH * 2];
        /* The session still reports what a process that exited lacked. */
        int absent = child("absent") == 1;
        printf("installed=%d user=%d game=%d imported=%d\n", installed, per_user, game, imported);
        printf("chosen=%d\n", chosen);
        directwrite();
        shared = AddFontResourceA("./data//public.ttf") == 1;
        GetCurrentDirectoryW(MAX_PATH, collection);
        lstrcatW(collection, L"\\\\data\\collection.ttc");
        own = AddFontResourceExW(collection, FR_PRIVATE, NULL) == 2
              && realizes(dc, L"ADV Collection One", L"data\\collection.ttc", 0x66637474);
        shared &= child("shared") == 1;
        removed = RemoveFontResourceW(L"data\\public.ttf") == 1 && child("removed") == 1;
        room = waits_for_room(dc);
        own &= RemoveFontResourceExA("setup/../data/collection.ttc", FR_PRIVATE, NULL) == 1
            && !RemoveFontResourceExW(collection, FR_PRIVATE, NULL);
        printf("shared=%d private=%d removed=%d\n", shared, own, removed);
        printf("absent=%d room=%d\n", absent, room);
    }
    return 0;
}
