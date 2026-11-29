/*
 * OpenAL Soft playback probe: loads openal32.dll and soft_oal.dll from the
 * Wine distribution, plays a square wave through WASAPI and exits once played.
 *
 * Build: i686-w64-mingw32-gcc -O2 -Wall -Wextra -o openal.exe openal.c
 */
#define WIN32_LEAN_AND_MEAN
#include <stdint.h>
#include <stdio.h>
#include <windows.h>

typedef int ALenum;
typedef int ALint;
typedef unsigned int ALuint;
typedef int ALsizei;
typedef struct ALCdevice_struct ALCdevice;
typedef struct ALCcontext_struct ALCcontext;

#define AL_FORMAT_STEREO16 0x1103
#define AL_SOURCE_STATE 0x1010
#define AL_PLAYING 0x1012
#define AL_BUFFER 0x1009

typedef ALCdevice *(*p_alcOpenDevice)(const char *);
typedef int (*p_alcCloseDevice)(ALCdevice *);
typedef ALCcontext *(*p_alcCreateContext)(ALCdevice *, const ALint *);
typedef int (*p_alcMakeContextCurrent)(ALCcontext *);
typedef void (*p_alcDestroyContext)(ALCcontext *);
typedef const char *(*p_alcGetString)(ALCdevice *, ALenum);
typedef void (*p_alGenBuffers)(ALsizei, ALuint *);
typedef void (*p_alDeleteBuffers)(ALsizei, const ALuint *);
typedef void (*p_alBufferData)(ALuint, ALenum, const void *, ALsizei, ALsizei);
typedef void (*p_alGenSources)(ALsizei, ALuint *);
typedef void (*p_alDeleteSources)(ALsizei, const ALuint *);
typedef void (*p_alSourcei)(ALuint, ALenum, ALint);
typedef void (*p_alSourcePlay)(ALuint);
typedef void (*p_alGetSourcei)(ALuint, ALenum, ALint *);
typedef ALenum (*p_alGetError)(void);

#define LOAD(mod, name) \
    p_##name fn_##name = (p_##name)(void *)GetProcAddress(mod, #name); \
    if (!fn_##name) { printf("missing export %s\n", #name); return 2; }

int main(void) {
    HMODULE soft = LoadLibraryA("soft_oal.dll");
    if (!soft) {
        printf("soft_oal.dll load failed (%lu)\n", GetLastError());
        return 1;
    }
    FreeLibrary(soft);

    HMODULE al = LoadLibraryA("openal32.dll");
    if (!al) {
        printf("openal32.dll load failed (%lu)\n", GetLastError());
        return 1;
    }

    LOAD(al, alcOpenDevice);
    LOAD(al, alcCloseDevice);
    LOAD(al, alcCreateContext);
    LOAD(al, alcMakeContextCurrent);
    LOAD(al, alcDestroyContext);
    LOAD(al, alcGetString);
    LOAD(al, alGenBuffers);
    LOAD(al, alDeleteBuffers);
    LOAD(al, alBufferData);
    LOAD(al, alGenSources);
    LOAD(al, alDeleteSources);
    LOAD(al, alSourcei);
    LOAD(al, alSourcePlay);
    LOAD(al, alGetSourcei);
    LOAD(al, alGetError);

    ALCdevice *device = fn_alcOpenDevice(NULL);
    if (!device) {
        printf("alcOpenDevice failed\n");
        return 3;
    }
    ALCcontext *context = fn_alcCreateContext(device, NULL);
    if (!context || !fn_alcMakeContextCurrent(context)) {
        printf("alcCreateContext/MakeContextCurrent failed\n");
        return 4;
    }

    /* 200 ms stereo 16-bit square wave at 44100 Hz (amplitude 0.5, 50-frame half period). */
    enum { RATE = 44100, FRAMES = 8820, HALF = 50 };
    static int16_t pcm[FRAMES * 2];
    for (int i = 0; i < FRAMES; ++i) {
        int16_t v = ((i / HALF) % 2 == 0) ? 16384 : -16384;
        pcm[i * 2] = v;
        pcm[i * 2 + 1] = v;
    }

    ALuint buffer = 0, source = 0;
    fn_alGenBuffers(1, &buffer);
    fn_alBufferData(buffer, AL_FORMAT_STEREO16, pcm, (ALsizei)sizeof(pcm), RATE);
    fn_alGenSources(1, &source);
    fn_alSourcei(source, AL_BUFFER, (ALint)buffer);
    fn_alSourcePlay(source);
    if (fn_alGetError() != 0) {
        printf("alGetError nonzero after play\n");
        return 5;
    }

    ALint state = AL_PLAYING;
    for (int wait = 0; wait < 200 && state == AL_PLAYING; ++wait) {
        Sleep(10);
        fn_alGetSourcei(source, AL_SOURCE_STATE, &state);
    }
    /* Let the final queued WASAPI period drain. */
    Sleep(80);

    const char *spec = fn_alcGetString(device, 0x1005); /* ALC_DEVICE_SPECIFIER */
    printf("openal_ok=1 device=%s\n", spec ? spec : "");
    fflush(stdout);

    fn_alDeleteSources(1, &source);
    fn_alDeleteBuffers(1, &buffer);
    fn_alcMakeContextCurrent(NULL);
    fn_alcDestroyContext(context);
    fn_alcCloseDevice(device);
    FreeLibrary(al);
    return 0;
}
