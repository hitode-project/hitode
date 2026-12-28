/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 evr_playback.c -o evr_playback.exe -lstrmiids -lole32 -luuid -lgdi32 */
/* The Enhanced Video Renderer plays a clip with its own presenter, then with
 * one the application supplies. The application frees every block it is given,
 * which must come from its own heap. blue.wmv is
 * ffmpeg -f lavfi -i color=c=blue:s=64x48:r=10:d=2 -c:v wmv2
 *   -map_metadata -1 -fflags +bitexact -flags:v +bitexact blue.wmv
 * Exit status: 0, or the source line of the failed check. */
#define COBJMACROS
#include <initguid.h>
#include <windows.h>
#include <dshow.h>
#include <mfidl.h>
#include <evr.h>

DEFINE_GUID(EVR_FILTER, 0xfa10746c, 0x9b63, 0x4b6c, 0xbc, 0x49, 0xfc, 0x30, 0x0e, 0xa5, 0xf2, 0x56);
DEFINE_GUID(RENDER_SERVICE, 0x1092a86c, 0xab1a, 0x459a, 0xa3, 0x36, 0x83, 0x1f, 0xbc, 0x4d, 0x11, 0xff);
DEFINE_GUID(GET_SERVICE, 0xfa993888, 0x4383, 0x415a, 0xa9, 0x30, 0xdd, 0x47, 0x2a, 0x8c, 0xf6, 0xf7);
DEFINE_GUID(VIDEO_RENDERER, 0xdfdfd197, 0xa9ca, 0x43d8, 0xb3, 0x41, 0x6a, 0xf3, 0x50, 0x37, 0x92, 0xcd);
DEFINE_GUID(DISPLAY_CONTROL, 0xa490b1e4, 0xab84, 0x4d31, 0xa1, 0xb2, 0x18, 0x1e, 0x03, 0xb1, 0x07, 0x7a);
DEFINE_GUID(PRESENTER, 0x29aff080, 0x182a, 0x4a5d, 0xaf, 0x3b, 0x44, 0x8f, 0x3a, 0x63, 0x46, 0xcb);
DEFINE_GUID(CLOCK_SINK, 0xf6696e82, 0x74f7, 0x4f3d, 0xa1, 0x78, 0x8a, 0x5e, 0x09, 0xc3, 0x65, 0x9f);
DEFINE_GUID(FILTER_CONFIG, 0x83e91e85, 0x82c1, 0x4ea7, 0x80, 0x1d, 0x85, 0xdc, 0x50, 0xb7, 0x50, 0x86);
DEFINE_GUID(D3D_DEVICE, 0xd0223b96, 0xbf7a, 0x43fd, 0x92, 0xbd, 0xa4, 0x3b, 0x0d, 0x82, 0xb9, 0xeb);

#define CHECK(condition) do { if (!(condition)) ExitProcess(__LINE__); } while (0)
#define OK(call) CHECK((call) == S_OK)

static HWND window;

/* Presents through the renderer's own presenter and counts what passes. */
static struct {
    IMFVideoPresenter IMFVideoPresenter_iface;
    LONG refs, begun, inputs, started;
    IMFVideoPresenter *inner;
} presenter;

static HRESULT WINAPI presenter_query(IMFVideoPresenter *iface, REFIID iid, void **out) {
    if (IsEqualGUID(iid, &IID_IUnknown) || IsEqualGUID(iid, &PRESENTER) || IsEqualGUID(iid, &CLOCK_SINK)) {
        *out = iface;
        IMFVideoPresenter_AddRef(iface);
        return S_OK;
    }
    return IMFVideoPresenter_QueryInterface(presenter.inner, iid, out);
}
static ULONG WINAPI presenter_addref(IMFVideoPresenter *iface) {
    (void)iface;
    return InterlockedIncrement(&presenter.refs);
}
static ULONG WINAPI presenter_release(IMFVideoPresenter *iface) {
    (void)iface;
    return InterlockedDecrement(&presenter.refs);
}
static HRESULT WINAPI presenter_start(IMFVideoPresenter *iface, MFTIME time, LONGLONG offset) {
    (void)iface;
    InterlockedIncrement(&presenter.started);
    return IMFVideoPresenter_OnClockStart(presenter.inner, time, offset);
}
static HRESULT WINAPI presenter_stop(IMFVideoPresenter *iface, MFTIME time) {
    (void)iface;
    return IMFVideoPresenter_OnClockStop(presenter.inner, time);
}
static HRESULT WINAPI presenter_pause(IMFVideoPresenter *iface, MFTIME time) {
    (void)iface;
    return IMFVideoPresenter_OnClockPause(presenter.inner, time);
}
static HRESULT WINAPI presenter_restart(IMFVideoPresenter *iface, MFTIME time) {
    (void)iface;
    return IMFVideoPresenter_OnClockRestart(presenter.inner, time);
}
static HRESULT WINAPI presenter_rate(IMFVideoPresenter *iface, MFTIME time, float rate) {
    (void)iface;
    return IMFVideoPresenter_OnClockSetRate(presenter.inner, time, rate);
}
static HRESULT WINAPI presenter_message(IMFVideoPresenter *iface, MFVP_MESSAGE_TYPE message, ULONG_PTR param) {
    (void)iface;
    if (message == MFVP_MESSAGE_BEGINSTREAMING) InterlockedIncrement(&presenter.begun);
    if (message == MFVP_MESSAGE_PROCESSINPUTNOTIFY) InterlockedIncrement(&presenter.inputs);
    return IMFVideoPresenter_ProcessMessage(presenter.inner, message, param);
}
static HRESULT WINAPI presenter_type(IMFVideoPresenter *iface, IMFVideoMediaType **type) {
    (void)iface;
    return IMFVideoPresenter_GetCurrentMediaType(presenter.inner, type);
}
static IMFVideoPresenterVtbl presenter_vtbl = {
    presenter_query, presenter_addref, presenter_release, presenter_start, presenter_stop,
    presenter_pause, presenter_restart, presenter_rate, presenter_message, presenter_type,
};

static void pump(DWORD ms) {
    DWORD end = GetTickCount() + ms;
    MSG msg;
    do {
        while (PeekMessageA(&msg, NULL, 0, 0, PM_REMOVE)) DispatchMessageA(&msg);
        Sleep(5);
    } while ((LONG)(GetTickCount() - end) < 0);
}

/* The size of a block the application must free, from the heap it frees to. */
static SIZE_T owned(const void *block) {
    SIZE_T size = HeapSize(GetProcessHeap(), 0, block);
    CHECK(block && size != (SIZE_T)-1);
    return size;
}

static void free_type(AM_MEDIA_TYPE *type) {
    CHECK(owned(type->pbFormat) >= type->cbFormat);
    CoTaskMemFree(type->pbFormat);
}

static void check_blocks(IBaseFilter *source, IPin *input) {
    IFileSourceFilter *file;
    IEnumMediaTypes *types;
    AM_MEDIA_TYPE type, *each;
    IPin *output;
    WCHAR *name;

    OK(IPin_QueryId(input, &name));
    CHECK(owned(name) >= sizeof(L"EVR Input0") && !lstrcmpW(name, L"EVR Input0"));
    CoTaskMemFree(name);
    OK(IPin_ConnectionMediaType(input, &type));
    CHECK(IsEqualGUID(&type.majortype, &MEDIATYPE_Video));
    free_type(&type);
    OK(IPin_ConnectedTo(input, &output));
    OK(IPin_EnumMediaTypes(output, &types));
    OK(IEnumMediaTypes_Next(types, 1, &each, NULL));
    free_type(each);
    CHECK(owned(each) >= sizeof(*each));
    CoTaskMemFree(each);
    IEnumMediaTypes_Release(types);
    IPin_Release(output);
    if (SUCCEEDED(IBaseFilter_QueryInterface(source, &IID_IFileSourceFilter, (void **)&file))) {
        OK(IFileSourceFilter_GetCurFile(file, &name, NULL));
        owned(name);
        CoTaskMemFree(name);
        IFileSourceFilter_Release(file);
    }
}

/* A 4:3 picture in a 640x200 rectangle: blue between black borders. */
static void check_image(IMFVideoDisplayControl *display) {
    BITMAPINFOHEADER header = {sizeof(header)};
    LONGLONG time;
    DWORD size, *row;
    BYTE *image;

    OK(IMFVideoDisplayControl_GetCurrentImage(display, &header, &image, &size, &time));
    CHECK(header.biWidth == 640 && abs(header.biHeight) == 200 && size == 640 * 200 * 4);
    CHECK(owned(image) >= size);
    row = (DWORD *)image + 100 * 640;
    CHECK((row[10] & 0xf0f0f0) == 0 && (row[630] & 0xf0f0f0) == 0);
    CHECK((row[320] & 0xff) > 0xe0 && (row[320] & 0xf0f000) == 0);
    CoTaskMemFree(image);
}

static void play(BOOL custom) {
    RECT target = {0, 0, 640, 200};
    IMFVideoDisplayControl *display;
    IMFVideoRenderer *renderer;
    IMFGetService *services;
    IBaseFilter *evr, *source;
    IMediaControl *control;
    IGraphBuilder *graph;
    IEnumPins *pins;
    IMediaEvent *events;
    IPin *input, *output;
    HRESULT hr = E_FAIL;
    LONG code = 0;
    int i;

    OK(CoCreateInstance(&CLSID_FilterGraph, NULL, CLSCTX_INPROC_SERVER, &IID_IGraphBuilder, (void **)&graph));
    OK(CoCreateInstance(&EVR_FILTER, NULL, CLSCTX_INPROC_SERVER, &IID_IBaseFilter, (void **)&evr));
    /* The pin outlives a change of presenter, and an unused stream does not
     * delay the end of the clip. */
    OK(IBaseFilter_FindPin(evr, L"EVR Input0", &input));
    if (!custom) {
        IEVRFilterConfig *config;
        OK(IBaseFilter_QueryInterface(evr, &FILTER_CONFIG, (void **)&config));
        OK(IEVRFilterConfig_SetNumberOfStreams(config, 2));
        IEVRFilterConfig_Release(config);
    } else {
        HRESULT (WINAPI *create)(IUnknown *, REFIID, REFIID, void **) =
            (void *)GetProcAddress(GetModuleHandleA("evr.dll"), "MFCreateVideoPresenter");
        CHECK(create);
        OK(create(NULL, &D3D_DEVICE, &PRESENTER, (void **)&presenter.inner));
        presenter.IMFVideoPresenter_iface.lpVtbl = &presenter_vtbl;
        presenter.refs = 1;
        OK(IBaseFilter_QueryInterface(evr, &VIDEO_RENDERER, (void **)&renderer));
        OK(IMFVideoRenderer_InitializeRenderer(renderer, NULL, &presenter.IMFVideoPresenter_iface));
        IMFVideoRenderer_Release(renderer);
    }
    OK(IGraphBuilder_AddFilter(graph, evr, L"EVR"));
    OK(IBaseFilter_QueryInterface(evr, &GET_SERVICE, (void **)&services));
    OK(IMFGetService_GetService(services, &RENDER_SERVICE, &DISPLAY_CONTROL, (void **)&display));
    OK(IMFVideoDisplayControl_SetVideoWindow(display, window));
    OK(IMFVideoDisplayControl_SetVideoPosition(display, NULL, &target));

    OK(IGraphBuilder_AddSourceFilter(graph, L"blue.wmv", L"source", &source));
    OK(IBaseFilter_EnumPins(source, &pins));
    while (FAILED(hr) && IEnumPins_Next(pins, 1, &output, NULL) == S_OK) {
        hr = IGraphBuilder_Connect(graph, output, input);
        IPin_Release(output);
    }
    CHECK(SUCCEEDED(hr));
    IEnumPins_Release(pins);
    check_blocks(source, input);

    OK(IGraphBuilder_QueryInterface(graph, &IID_IMediaControl, (void **)&control));
    OK(IGraphBuilder_QueryInterface(graph, &IID_IMediaEvent, (void **)&events));
    CHECK(SUCCEEDED(IMediaControl_Run(control)));
    pump(800);
    for (i = 0; i < 3 && !custom; ++i) check_image(display);
    for (i = 0; i < 500 && IMediaEvent_WaitForCompletion(events, 0, &code) != S_OK; ++i) pump(20);
    CHECK(code == EC_COMPLETE);
    OK(IMediaControl_Stop(control));
    if (custom) CHECK(presenter.begun && presenter.started && presenter.inputs > 5);

    IMediaEvent_Release(events);
    IMediaControl_Release(control);
    IPin_Release(input);
    IBaseFilter_Release(source);
    IMFVideoDisplayControl_Release(display);
    IMFGetService_Release(services);
    IGraphBuilder_Release(graph);
    CHECK(IBaseFilter_Release(evr) == 0);
    if (custom) {
        CHECK(presenter.refs == 1);
        IMFVideoPresenter_Release(presenter.inner);
    }
}

int main(void) {
    WNDCLASSA class = {0};
    OK(CoInitialize(NULL));
    class.lpfnWndProc = DefWindowProcA;
    class.lpszClassName = "evr_playback";
    class.hbrBackground = GetStockObject(WHITE_BRUSH);
    RegisterClassA(&class);
    window = CreateWindowA("evr_playback", "EVR", WS_POPUP | WS_VISIBLE, 0, 0, 640, 480, NULL, NULL, NULL, NULL);
    CHECK(window);
    pump(100);
    play(FALSE);
    play(TRUE);
    ExitProcess(0);
}
