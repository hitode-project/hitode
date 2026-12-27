/* DirectMusic wave segments with a wrong RIFF size, and the standard audio paths.
 * Build: i686-w64-mingw32-gcc -O2 -Wall dmusic_segment.c -o dmusic_segment.exe -lole32 -luuid -ldxguid */
#define COBJMACROS
#include <windows.h>
#include <dmusici.h>
#include <dsound.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define DATA 88200 /* half a second */

static IDirectMusicLoader8 *loader;
static IDirectMusicPerformance8 *performance;
static int failures;

static void check(const char *name, BOOL ok)
{
    printf("%s=%s\n", name, ok ? "ok" : "FAIL");
    fflush(stdout);
    if (!ok) failures++;
}

/* A wave file whose RIFF size is off by `delta` bytes. */
static DWORD wave(BYTE *file, BOOL sampler, int delta)
{
    static const DWORD format[] = {16, 0x00020001, 44100, 176400, 0x00100004};
    BYTE *p = file + 12;
    memcpy(file, "RIFF....WAVE", 12);
    memcpy(p, "fmt ", 4);
    memcpy(p + 4, format, sizeof(format));
    p += 4 + sizeof(format);
    if (sampler) {
        DWORD chunk[10] = {36, 0, 0, 22676, 60};
        memcpy(p, "smpl", 4);
        memcpy(p + 4, chunk, sizeof(chunk));
        p += 4 + sizeof(chunk);
    }
    memcpy(p, "data", 4);
    *(DWORD *)(p + 4) = DATA;
    p += 8;
    for (DWORD i = 0; i < DATA / 2; i++) ((SHORT *)p)[i] = i / 100 & 1 ? 3000 : -3000;
    p += DATA;
    *(DWORD *)(file + 4) = p - file - 8 + delta;
    return p - file;
}

static HRESULT load(BOOL memory, BYTE *file, DWORD size, IDirectMusicSegment8 **segment)
{
    DMUS_OBJECTDESC desc = {.dwSize = sizeof(desc), .guidClass = CLSID_DirectMusicSegment};
    *segment = NULL;
    if (memory) {
        desc.dwValidData = DMUS_OBJ_CLASS | DMUS_OBJ_MEMORY;
        desc.pbMemData = file;
        desc.llMemLength = size;
    } else {
        IStream *stream;
        LARGE_INTEGER start = {{0}};
        CreateStreamOnHGlobal(NULL, TRUE, &stream);
        IStream_Write(stream, file, size, NULL);
        IStream_Seek(stream, start, STREAM_SEEK_SET, NULL);
        desc.dwValidData = DMUS_OBJ_CLASS | DMUS_OBJ_STREAM;
        desc.pStream = stream;
    }
    return IDirectMusicLoader8_GetObject(loader, &desc, &IID_IDirectMusicSegment8, (void **)segment);
}

static void segment(const char *name, BOOL sampler, int delta, BOOL loads)
{
    for (int memory = 0; memory < 2; memory++) {
        /* Never freed: the loader knows an object by the address of its data. */
        BYTE *file = calloc(1, DATA + 256);
        DWORD size = wave(file, sampler, delta);
        IDirectMusicSegment8 *segment;
        char line[64];
        HRESULT hr = load(memory, file, size, &segment);
        BOOL ok = loads ? hr == S_OK && segment : FAILED(hr) && !segment;
        HRESULT download = S_OK, play = S_OK, unload = S_OK;
        if (segment) {
            download = IDirectMusicSegment8_Download(segment, (IUnknown *)performance);
            play = IDirectMusicPerformance8_PlaySegmentEx(performance, (IUnknown *)segment, NULL, NULL,
                                                         DMUS_SEGF_SECONDARY, 0, NULL, NULL, NULL);
            Sleep(200);
            IDirectMusicPerformance8_Stop(performance, (IDirectMusicSegment *)segment, NULL, 0, 0);
            unload = IDirectMusicSegment8_Unload(segment, (IUnknown *)performance);
            IDirectMusicSegment8_Release(segment);
        }
        ok &= download == S_OK && play == S_OK && unload == S_OK;
        sprintf(line, "%s-%s", name, memory ? "memory" : "stream");
        if (!ok) printf("%s load %08lx download %08lx play %08lx unload %08lx\n", line, hr, download, play,
                        unload);
        check(line, ok);
    }
}

int main(void)
{
    static const struct { const char *name; DWORD type; } paths[] = {
        {"path-reverb", DMUS_APATH_SHARED_STEREOPLUSREVERB}, {"path-3d", DMUS_APATH_DYNAMIC_3D},
        {"path-mono", DMUS_APATH_DYNAMIC_MONO}, {"path-stereo", DMUS_APATH_DYNAMIC_STEREO},
    };
    HWND window = CreateWindowA("STATIC", "", WS_POPUP, 0, 0, 8, 8, NULL, NULL, NULL, NULL);
    IDirectMusic *music = NULL;
    IDirectSound *sound = NULL;

    CoInitializeEx(NULL, COINIT_MULTITHREADED);
    CoCreateInstance(&CLSID_DirectMusicLoader, NULL, CLSCTX_INPROC, &IID_IDirectMusicLoader8, (void **)&loader);
    CoCreateInstance(&CLSID_DirectMusicPerformance, NULL, CLSCTX_INPROC, &IID_IDirectMusicPerformance8,
                     (void **)&performance);
    IDirectMusicLoader8_EnableCache(loader, &GUID_DirectMusicAllTypes, FALSE);
    HRESULT hr = IDirectMusicPerformance8_InitAudio(performance, &music, &sound, window,
                                                   DMUS_APATH_SHARED_STEREOPLUSREVERB, 16, DMUS_AUDIOF_ALL, NULL);
    check("init-audio", hr == S_OK);
    if (hr != S_OK) return 1;
    /* The device DirectMusic creates by itself takes effect buffers, which needs version 8. */
    WAVEFORMATEX format = {WAVE_FORMAT_PCM, 2, 44100, 176400, 4, 16, 0};
    DSBUFFERDESC desc = {.dwSize = sizeof(desc), .dwFlags = DSBCAPS_CTRLFX, .dwBufferBytes = 26460, .lpwfxFormat = &format};
    IDirectSoundBuffer *buffer = NULL;
    IDirectSound8 *sound8 = NULL;
    hr = IDirectSound_QueryInterface(sound, &IID_IDirectSound8, (void **)&sound8);
    if (hr != S_OK) printf("query %08lx\n", hr);
    check("own-device-8", hr == S_OK);
    hr = IDirectSound_CreateSoundBuffer(sound, &desc, &buffer, NULL);
    if (hr != S_OK) printf("create %08lx\n", hr);
    check("own-device-effects", hr == S_OK);
    for (int i = 0; i < 4; i++) {
        IDirectMusicAudioPath *path = NULL;
        hr = IDirectMusicPerformance8_CreateStandardAudioPath(performance, paths[i].type, 2, TRUE, &path);
        check(paths[i].name, hr == S_OK && path && IDirectMusicAudioPath_SetVolume(path, -600, 0) == S_OK);
        if (path) IDirectMusicAudioPath_Release(path);
    }
    segment("exact", FALSE, 0, TRUE);
    segment("short", FALSE, -36, TRUE);
    segment("short-sampler", TRUE, -80, TRUE);
    segment("long", FALSE, 1000, TRUE);
    segment("before-data", FALSE, -DATA - 8, FALSE);
    segment("empty", FALSE, -DATA - 36, FALSE);
    puts("done");
    fflush(stdout);
    TerminateProcess(GetCurrentProcess(), failures != 0);
}
