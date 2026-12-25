/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 media_wm.c -o media_wm.exe -lole32 -luuid -lshlwapi */
#define COBJMACROS
#include <windows.h>
#include <shlwapi.h>
#include <wmsdk.h>
#include <nserror.h>
#include <stdio.h>
static void check(HRESULT hr, const char *where) { if (FAILED(hr)) { printf("FAIL %s %08lx\n", where, hr); ExitProcess(1); } }

static void samples(IWMSyncReader *reader, int use_stream)
{
    DWORD outputs, i, count[2], video_output, audio_output;
    QWORD last[2];
    int compressed;
    if (use_stream) {
        IStream *source = NULL;
        check(SHCreateStreamOnFileW(L"synthetic.wmv", STGM_READ, &source), "create file stream");
        check(IWMSyncReader_OpenStream(reader, source), "open stream");
        IStream_Release(source);
    } else {
        check(IWMSyncReader_Open(reader, L"synthetic.wmv"), "open file");
    }
    check(IWMSyncReader_GetOutputCount(reader, &outputs), "outputs");
    if (outputs != 2) ExitProcess(2);
    check(IWMSyncReader_GetOutputNumberForStream(reader, 1, &video_output), "video output");
    check(IWMSyncReader_GetOutputNumberForStream(reader, 2, &audio_output), "audio output");
    if (video_output != 1 || audio_output != 0) ExitProcess(2);
    for (compressed = 0; compressed < 2; compressed++) {
        for (i = 1; i <= outputs; i++) check(IWMSyncReader_SetReadStreamSamples(reader, i, compressed), "compressed");
        check(IWMSyncReader_SetRange(reader, 0, 0), "range");
        ZeroMemory(count, sizeof(count)); ZeroMemory(last, sizeof(last));
        for (;;) {
            INSSBuffer *sample = NULL;
            QWORD time, duration;
            DWORD flags, output, size;
            WORD stream;
            BYTE *data;
            HRESULT hr = IWMSyncReader_GetNextSample(reader, 0, &sample, &time, &duration, &flags, &output, &stream);
            if (hr == NS_E_NO_MORE_SAMPLES) break;
            check(hr, "sample");
            check(INSSBuffer_GetBufferAndLength(sample, &data, &size), "sample buffer");
            if (output >= 2 || !size || (count[output] && time < last[output])) ExitProcess(3);
            last[output] = time; count[output]++;
            if (!compressed && output == video_output && (data[0] > 12 || data[1] > 12 || data[2] < 230)) ExitProcess(6);
            if (!compressed && output == video_output && count[output] == 1)
                printf("wm path=%s pixel=%u,%u,%u size=%lu\n", use_stream ? "stream" : "file", data[0], data[1], data[2], size);
            INSSBuffer_Release(sample);
        }
        printf("wm path=%s compressed=%d samples=%lu,%lu last=%I64u,%I64u\n", use_stream ? "stream" : "file", compressed, count[video_output], count[audio_output], last[video_output], last[audio_output]);
        if (count[video_output] != 5 || count[audio_output] != (compressed ? 11 : 10) || last[video_output] != 4460000) ExitProcess(4);
    }
}

int main(void)
{
    CoInitialize(NULL);
    typedef HRESULT (WINAPI *CreateReader)(IUnknown *, DWORD, IWMSyncReader **);
    HMODULE module = LoadLibraryW(L"wmvcore.dll");
    CreateReader create = (CreateReader)GetProcAddress(module, "WMCreateSyncReader");
    if (!create) return 5;
    IWMSyncReader *reader;
    check(create(NULL, 0, &reader), "create file reader");
    samples(reader, 0);
    check(IWMSyncReader_Close(reader), "close file");
    IWMSyncReader_Release(reader);
    check(create(NULL, 0, &reader), "create stream reader");
    samples(reader, 1);
    check(IWMSyncReader_Close(reader), "close stream");
    IWMSyncReader_Release(reader);
    CoUninitialize();
    puts("media wm file and stream ok"); return 0;
}
