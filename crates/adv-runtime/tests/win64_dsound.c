/* Win64 Wine DirectSound probe. Build:
 *   win64_dsound.exe
 * Locks and plays a buffer, then writes wine64-dsound.txt. The PE is hashed;
 * its Windows exit is not frozen until those exact bytes run once on native
 * Windows x64.
 */
#define COBJMACROS
#include <windows.h>
#include <dsound.h>

int main(void) {
    IDirectSound *ds = 0;
    IDirectSoundBuffer *buffer = 0;
    DSBUFFERDESC desc;
    WAVEFORMATEX fmt;
    void *ptr = 0;
    DWORD bytes = 0, bytes2 = 0;
    void *part2 = 0;
    HANDLE file;
    DWORD written = 0;
    if (DirectSoundCreate(0, &ds, 0) || !ds) {
        return 2;
    }
    ZeroMemory(&fmt, sizeof(fmt));
    fmt.wFormatTag = WAVE_FORMAT_PCM;
    fmt.nChannels = 2;
    fmt.nSamplesPerSec = 44100;
    fmt.wBitsPerSample = 16;
    fmt.nBlockAlign = 4;
    fmt.nAvgBytesPerSec = 176400;
    ZeroMemory(&desc, sizeof(desc));
    desc.dwSize = sizeof(desc);
    desc.dwBufferBytes = 1536;
    desc.dwFlags = DSBCAPS_CTRLVOLUME;
    desc.lpwfxFormat = &fmt;
    if (IDirectSound_CreateSoundBuffer(ds, &desc, &buffer, 0) || !buffer) {
        return 3;
    }
    if (IDirectSoundBuffer_Lock(buffer, 0, 0, &ptr, &bytes, 0, 0, DSBLOCK_ENTIREBUFFER) ||
        !ptr || bytes != desc.dwBufferBytes) {
        return 4;
    }
    ((short *)ptr)[0] = 0;
    IDirectSoundBuffer_Unlock(buffer, ptr, bytes, 0, 0);
    if (IDirectSoundBuffer_Lock(buffer, desc.dwBufferBytes - 4, 8,
                               &ptr, &bytes, &part2, &bytes2, 0) ||
        !ptr || !part2 || bytes != 4 || bytes2 != 4) return 6;
    if (IDirectSoundBuffer_Unlock(buffer, ptr, bytes, part2, bytes2)) return 7;
    if (IDirectSoundBuffer_SetVolume(buffer, -800)) return 8;
    if (IDirectSoundBuffer_Play(buffer, 0, 0, 0)) {
        return 5;
    }
    file = CreateFileA("wine64-dsound.txt", GENERIC_WRITE, 0, 0, CREATE_ALWAYS,
                       FILE_ATTRIBUTE_NORMAL, 0);
    if (file != INVALID_HANDLE_VALUE) {
        WriteFile(file, "ds", 2, &written, 0);
        CloseHandle(file);
    }
    return written == 2 ? 0 : 1;
}
