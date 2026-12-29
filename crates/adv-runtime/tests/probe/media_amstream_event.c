/* Audio stream samples updated with an event.
 * Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 -Wall media_amstream_event.c -o media_amstream_event.exe -lstrmiids -lole32 -luuid */
#define COBJMACROS
#include <windows.h>
#include <initguid.h>
#include <amstream.h>
#include <austream.h>
#include <mmreg.h>
#include <stdio.h>

static int failures;
static void check(const char *name, BOOL ok, HRESULT hr)
{
    printf("%s=%s %08lx\n", name, ok ? "ok" : "FAIL", hr);
    fflush(stdout);
    if (!ok) failures++;
}

int main(void)
{
    static BYTE data[2][4608];
    IAMMultiMediaStream *stream;
    IMediaStream *media;
    IAudioMediaStream *audio;
    IAudioStreamSample *samples[2];
    IAudioData *datas[2];
    WAVEFORMATEX format;
    HANDLE events[2];
    HRESULT hr;

    CoInitialize(NULL);
    CoCreateInstance(&CLSID_AMMultiMediaStream, NULL, CLSCTX_INPROC_SERVER, &IID_IAMMultiMediaStream, (void **)&stream);
    IAMMultiMediaStream_Initialize(stream, STREAMTYPE_READ, AMMSF_NOGRAPHTHREAD, NULL);
    hr = IAMMultiMediaStream_AddMediaStream(stream, NULL, &MSPID_PrimaryAudio, 0, &media);
    check("add-stream", hr == S_OK, hr);
    hr = IAMMultiMediaStream_OpenFile(stream, L"synthetic.mpg", 0);
    check("open", hr == S_OK, hr);
    if (hr != S_OK) return 1;
    IMediaStream_QueryInterface(media, &IID_IAudioMediaStream, (void **)&audio);
    IAudioMediaStream_GetFormat(audio, &format);
    for (int i = 0; i < 2; i++) {
        CoCreateInstance(&CLSID_AMAudioData, NULL, CLSCTX_INPROC_SERVER, &IID_IAudioData, (void **)&datas[i]);
        IAudioData_SetBuffer(datas[i], sizeof(data[i]), data[i], 0);
        IAudioData_SetFormat(datas[i], &format);
        hr = IAudioMediaStream_CreateSample(audio, datas[i], 0, &samples[i]);
        events[i] = CreateEventW(NULL, FALSE, FALSE, NULL);
    }
    hr = IAudioStreamSample_Update(samples[0], 0, events[0], NULL, 0);
    check("not-running", hr == MS_E_NOTRUNNING, hr);
    check("not-running-event", WaitForSingleObject(events[0], 0) == WAIT_TIMEOUT, 0);
    IAMMultiMediaStream_SetState(stream, STREAMSTATE_RUN);

    int rounds = 0, pending = 1, signalled = 1, filled = 1;
    HRESULT last = S_OK;
    for (; rounds < 4000; rounds++) {
        DWORD actual = 0;
        HRESULT update = IAudioStreamSample_Update(samples[rounds & 1], 0, events[rounds & 1], NULL, 0);
        if (update == MS_S_ENDOFSTREAM) { puts("ended in Update"); last = update; break; }
        if (update != MS_S_PENDING) { pending = 0; last = update; if (FAILED(update)) break; }
        if (WaitForSingleObject(events[rounds & 1], 5000) != WAIT_OBJECT_0) { signalled = 0; break; }
        last = IAudioStreamSample_CompletionStatus(samples[rounds & 1], 0, 0);
        if (last != S_OK) break;
        IAudioData_GetInfo(datas[rounds & 1], NULL, NULL, &actual);
        if (!actual) filled = 0;
        if (rounds < 3) printf("round %d update %08lx status %08lx actual %lu\n", rounds, update, last, actual);
    }
    printf("rounds %d last %08lx\n", rounds, last);
    check("pending", pending, last);
    check("signalled", signalled, 0);
    check("filled", filled && rounds > 2, 0);
    check("end", last == MS_S_ENDOFSTREAM, last);
    hr = IAudioStreamSample_Update(samples[0], 0, events[0], NULL, 0);
    check("after-end", hr == MS_S_ENDOFSTREAM, hr);
    check("after-end-event", WaitForSingleObject(events[0], 0) == WAIT_OBJECT_0, 0);
    hr = IAudioStreamSample_Update(samples[0], SSUPDATE_ASYNC, events[0], NULL, 0);
    check("after-end-async", hr == MS_S_ENDOFSTREAM && WaitForSingleObject(events[0], 0) == WAIT_OBJECT_0, hr);

    /* A title repeats its music: seek back, run and update again. The event
     * still holds the signal of the update that ended the stream. */
    static BYTE large[1 << 20];
    IAudioData_SetBuffer(datas[1], sizeof(large), large, 0);
    SetEvent(events[1]);
    IAMMultiMediaStream_SetState(stream, STREAMSTATE_STOP);
    hr = IAudioStreamSample_Update(samples[1], 0, events[1], NULL, 0);
    check("stopped", hr == MS_E_NOTRUNNING, hr);
    check("stopped-event", WaitForSingleObject(events[1], 0) == WAIT_OBJECT_0, 0);
    int stale = 0, silent = 0;
    for (int i = 0; i < 10; i++) {
        IAMMultiMediaStream_Seek(stream, 0);
        IAMMultiMediaStream_SetState(stream, STREAMSTATE_RUN);
        SetEvent(events[1]);
        IAudioStreamSample_Update(samples[1], 0, events[1], NULL, 0);
        DWORD wait = WaitForSingleObject(events[1], 5000);
        if (wait != WAIT_OBJECT_0) silent++;
        hr = IAudioStreamSample_CompletionStatus(samples[1], 0, 0);
        if (hr != S_OK) stale++;
        IAMMultiMediaStream_SetState(stream, STREAMSTATE_STOP);
    }
    check("repeat-signalled", !silent, silent);
    check("repeat-filled", !stale, hr);
    puts("done");
    fflush(stdout);
    TerminateProcess(GetCurrentProcess(), failures != 0);
}
