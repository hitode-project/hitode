/* Win64 Wine DirectShow probe. Build:
 *   win64_dshow.exe
 * Creates a filter graph and writes wine64-dshow.txt. The PE is hashed; its
 * Windows exit is not frozen until those exact bytes run once on native
 * Windows x64.
 */
#define COBJMACROS
#define INITGUID
#include <windows.h>
#include <dshow.h>

int main(void) {
    IGraphBuilder *graph = 0;
    HANDLE file;
    DWORD written = 0;
    if (CoInitialize(0)) {
        return 2;
    }
    if (CoCreateInstance(&CLSID_FilterGraph, 0, CLSCTX_INPROC_SERVER, &IID_IGraphBuilder,
                         (void **)&graph) ||
        !graph) {
        return 3;
    }
    IMediaControl *control = NULL;
    IMediaEventEx *events = NULL;
    if (FAILED(IGraphBuilder_QueryInterface(graph, &IID_IMediaControl, (void **)&control)) ||
        FAILED(IGraphBuilder_QueryInterface(graph, &IID_IMediaEventEx, (void **)&events))) {
        return 4;
    }
    if (SUCCEEDED(IGraphBuilder_RenderFile(graph, L"missing.avi", NULL))) {
        return 5;
    }
#ifdef TEST_PLAYBACK
    long code = 0;
    LONG_PTR p1 = 0, p2 = 0;
    OAEVENT handle = 0;
    if (FAILED(IGraphBuilder_RenderFile(graph, L"sample.mpg", NULL)) ||
        FAILED(IMediaEventEx_GetEventHandle(events, &handle)) ||
        FAILED(IMediaControl_Run(control))) {
        return 6;
    }
    if (FAILED(IMediaEventEx_WaitForCompletion(events, 5000, &code)) ||
        code != EC_COMPLETE || WaitForSingleObject((HANDLE)handle, 0) != WAIT_OBJECT_0) {
        return 7;
    }
    if (FAILED(IMediaEventEx_GetEvent(events, &code, &p1, &p2, 0)) ||
        code != EC_COMPLETE || WaitForSingleObject((HANDLE)handle, 0) != WAIT_TIMEOUT) {
        return 8;
    }
    IMediaEventEx_FreeEventParams(events, code, p1, p2);
    IMediaControl_Stop(control);
#endif
    IMediaEventEx_Release(events);
    IMediaControl_Release(control);
    IGraphBuilder_Release(graph);
    file = CreateFileA("wine64-dshow.txt", GENERIC_WRITE, 0, 0, CREATE_ALWAYS,
                       FILE_ATTRIBUTE_NORMAL, 0);
    if (file != INVALID_HANDLE_VALUE) {
        WriteFile(file, "dv", 2, &written, 0);
        CloseHandle(file);
    }
    CoUninitialize();
    return written == 2 ? 0 : 1;
}
