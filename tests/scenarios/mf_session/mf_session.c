/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 mf_session.c -o mf_session.exe -lmf -lmfplat -lmfuuid -lole32 -luuid */
/* Synthetic clip from the evr_playback scenario. Exit with the failing line. */
#define COBJMACROS
#include <initguid.h>
#include <windows.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mferror.h>
#include <evr.h>
#include <stdio.h>

#define CHECK(x) do { if (!(x)) { printf("FAIL %d\n", __LINE__); ExitProcess(__LINE__); } } while (0)
#define OK(x) do { HRESULT hr = (x); if (hr != S_OK) { printf("FAIL %d %08lx\n", __LINE__, hr); ExitProcess(__LINE__); } } while (0)

static IMFMediaSession *subscribed;
static HANDLE notified;
static HRESULT WINAPI query(IMFAsyncCallback *self, REFIID iid, void **out)
{
    *out = NULL;
    if (!IsEqualIID(iid, &IID_IUnknown) && !IsEqualIID(iid, &IID_IMFAsyncCallback))
        return E_NOINTERFACE;
    *out = self;
    return S_OK;
}
static ULONG WINAPI retain(IMFAsyncCallback *self) { return 2; }
static ULONG WINAPI release(IMFAsyncCallback *self) { return 1; }
static HRESULT WINAPI parameters(IMFAsyncCallback *self, DWORD *flags, DWORD *queue) { return E_NOTIMPL; }
static HRESULT WINAPI invoke(IMFAsyncCallback *self, IMFAsyncResult *result)
{
    IMFMediaEvent *event;
    MediaEventType type;
    OK(IMFMediaSession_EndGetEvent(subscribed, result, &event));
    OK(IMFMediaEvent_GetType(event, &type));
    CHECK(type == MESessionClosed);
    IMFMediaEvent_Release(event);
    SetEvent(notified);
    return S_OK;
}
static IMFAsyncCallbackVtbl callback_methods = {query, retain, release, parameters, invoke};
static IMFAsyncCallback callback = {&callback_methods};

static void empty_session(void)
{
    IMFAttributes *config;
    OK(MFCreateAttributes(&config, 0));
    OK(MFCreateMediaSession(config, &subscribed));
    IMFAttributes_Release(config);
    notified = CreateEventW(NULL, FALSE, FALSE, NULL);
    OK(IMFMediaSession_BeginGetEvent(subscribed, &callback, NULL));
    CHECK(IMFMediaSession_BeginGetEvent(subscribed, &callback, NULL) == MF_S_MULTIPLE_BEGIN);
    OK(IMFMediaSession_Close(subscribed));
    CHECK(WaitForSingleObject(notified, 5000) == WAIT_OBJECT_0);
    CloseHandle(notified);
    OK(IMFMediaSession_Shutdown(subscribed));
    IMFMediaSession_Release(subscribed);
}

static void wait_for_topo(IMFMediaSession *session, UINT32 want_status)
{
    MediaEventType type;
    do {
        IMFMediaEvent *event;
        HRESULT status;
        OK(IMFMediaSession_GetEvent(session, 0, &event));
        OK(IMFMediaEvent_GetType(event, &type));
        OK(IMFMediaEvent_GetStatus(event, &status));
        CHECK(status == S_OK && type != MEError);
        if (type == MESessionTopologyStatus) {
            UINT32 value;
            OK(IMFMediaEvent_GetUINT32(event, &MF_EVENT_TOPOLOGY_STATUS, &value));
            if (value == want_status) {
                IMFMediaEvent_Release(event);
                return;
            }
        }
        IMFMediaEvent_Release(event);
    } while (1);
}

static void wait_for(IMFMediaSession *session, MediaEventType want)
{
    MediaEventType type;
    do {
        IMFMediaEvent *event;
        HRESULT status;
        OK(IMFMediaSession_GetEvent(session, 0, &event));
        OK(IMFMediaEvent_GetType(event, &type));
        OK(IMFMediaEvent_GetStatus(event, &status));
        CHECK(status == S_OK && type != MEError);
        IMFMediaEvent_Release(event);
    } while (type != want);
}

int main(void)
{
    IMFMediaSession *session;
    IMFSourceResolver *resolver;
    MF_OBJECT_TYPE kind;
    IMFMediaSource *source;
    IMFPresentationDescriptor *pd;
    IMFStreamDescriptor *stream;
    IMFTopology *topology;
    IMFTopologyNode *input, *output;
    IMFActivate *renderer;
    IMFMediaEvent *event;
    IMFVideoDisplayControl *display;
    IMFClock *clock, *current;
    IMFPresentationClock *presentation, *current_presentation;
    IMFRateSupport *rates, *current_rates;
    MFTIME now, system, paused;
    BOOL selected;
    PROPVARIANT position = {0};
    HWND window;
    BITMAPINFOHEADER header = {sizeof(header)};
    BYTE *pixels;
    DWORD size;
    RECT rect = {0, 0, 64, 48};

    OK(CoInitializeEx(NULL, COINIT_MULTITHREADED));
    OK(MFStartup(MF_VERSION, MFSTARTUP_FULL));
    empty_session();
    window = CreateWindowW(L"STATIC", L"Video", WS_POPUP | WS_VISIBLE, 0, 0, 64, 48, NULL, NULL, NULL, NULL);
    CHECK(window);
    OK(MFCreateMediaSession(NULL, &session));
    CHECK(IMFMediaSession_GetEvent(session, MF_EVENT_FLAG_NO_WAIT, &event) == MF_E_NO_EVENTS_AVAILABLE);
    /* Rate interfaces live on the session object; clock and audio volume do not. */
    {
        void *probe = NULL;
        CHECK(IMFMediaSession_QueryInterface(session, &IID_IMFClock, &probe) == E_NOINTERFACE);
        OK(IMFMediaSession_QueryInterface(session, &IID_IMFRateControl, &probe));
        IUnknown_Release((IUnknown *)probe);
        OK(IMFMediaSession_QueryInterface(session, &IID_IMFRateSupport, &probe));
        IUnknown_Release((IUnknown *)probe);
    }
    OK(IMFMediaSession_GetClock(session, &clock));
    OK(IMFClock_QueryInterface(clock, &IID_IMFPresentationClock, (void **)&presentation));
    CHECK(IMFPresentationClock_GetTime(presentation, &now) == MF_E_CLOCK_NO_TIME_SOURCE);
    OK(MFGetService((IUnknown *)session, &MF_RATE_CONTROL_SERVICE, &IID_IMFRateSupport, (void **)&rates));
    OK(MFCreateSourceResolver(&resolver));
    OK(IMFSourceResolver_CreateObjectFromURL(resolver, L"blue.wmv", MF_RESOLUTION_MEDIASOURCE,
            NULL, &kind, (IUnknown **)&source));
    OK(IMFMediaSource_CreatePresentationDescriptor(source, &pd));
    OK(IMFPresentationDescriptor_GetStreamDescriptorByIndex(pd, 0, &selected, &stream));
    OK(MFCreateTopology(&topology));
    TOPOID topo_id = 0;
    OK(IMFTopology_GetTopologyID(topology, &topo_id));
    OK(MFCreateTopologyNode(MF_TOPOLOGY_SOURCESTREAM_NODE, &input));
    OK(IMFTopologyNode_SetUnknown(input, &MF_TOPONODE_SOURCE, (IUnknown *)source));
    OK(IMFTopologyNode_SetUnknown(input, &MF_TOPONODE_PRESENTATION_DESCRIPTOR, (IUnknown *)pd));
    OK(IMFTopologyNode_SetUnknown(input, &MF_TOPONODE_STREAM_DESCRIPTOR, (IUnknown *)stream));
    OK(MFCreateVideoRendererActivate(window, &renderer));
    OK(MFCreateTopologyNode(MF_TOPOLOGY_OUTPUT_NODE, &output));
    OK(IMFTopologyNode_SetObject(output, (IUnknown *)renderer));
    OK(IMFTopology_AddNode(topology, input));
    OK(IMFTopology_AddNode(topology, output));
    OK(IMFTopologyNode_ConnectOutput(input, 0, output, 0));
    OK(IMFMediaSession_SetTopology(session, 0, topology));
    CHECK(IMFMediaSession_Start(session, NULL, NULL) == E_POINTER);
    OK(IMFMediaSession_Start(session, NULL, &position));
    wait_for(session, MESessionTopologySet);
    wait_for_topo(session, MF_TOPOSTATUS_READY);
    {
        DWORD caps = 0;
        IMFTopology *full = NULL;
        void *missing = NULL;
        OK(IMFMediaSession_GetSessionCapabilities(session, &caps));
        CHECK((caps & (MFSESSIONCAP_START | MFSESSIONCAP_SEEK | MFSESSIONCAP_DOES_NOT_USE_NETWORK))
            == (MFSESSIONCAP_START | MFSESSIONCAP_SEEK | MFSESSIONCAP_DOES_NOT_USE_NETWORK));
        CHECK(IMFMediaSession_GetFullTopology(session, 0, 0, &full) == MF_E_INVALIDREQUEST);
        OK(IMFMediaSession_GetFullTopology(session, 0, topo_id, &full));
        IMFTopology_Release(full);
        OK(IMFMediaSession_GetFullTopology(session, MFSESSION_GETFULLTOPOLOGY_CURRENT, 0, &full));
        IMFTopology_Release(full);
        CHECK(MFGetService((IUnknown *)session, &MR_POLICY_VOLUME_SERVICE, &IID_IMFSimpleAudioVolume, &missing) == E_NOINTERFACE);
        float slow = 0.0f;
        CHECK(IMFRateSupport_GetSlowestRate(rates, MFRATE_REVERSE, FALSE, &slow) == MF_E_REVERSE_UNSUPPORTED);
    }
    OK(MFGetService((IUnknown *)session, &MR_VIDEO_RENDER_SERVICE, &IID_IMFVideoDisplayControl, (void **)&display));
    OK(IMFVideoDisplayControl_SetVideoPosition(display, NULL, &rect));
    wait_for(session, MESessionStarted);
    Sleep(400);
    OK(IMFMediaSession_Pause(session));
    wait_for(session, MESessionPaused);
    OK(IMFClock_GetCorrelatedTime(clock, 0, &paused, &system));
    Sleep(100);
    OK(IMFClock_GetCorrelatedTime(clock, 0, &now, &system));
    CHECK(now == paused && now > 0);
    OK(IMFVideoDisplayControl_GetCurrentImage(display, &header, &pixels, &size, &now));
    CHECK(size == 64 * 48 * 4 && pixels[0] > 230 && pixels[1] < 24 && pixels[2] < 24);
    CoTaskMemFree(pixels);
    position.vt = VT_I8;
    position.hVal.QuadPart = 10000000;
    OK(IMFMediaSession_Start(session, NULL, &position));
    wait_for(session, MESessionStarted);
    wait_for(session, MEEndOfPresentation);
    wait_for_topo(session, MF_TOPOSTATUS_ENDED);
    wait_for(session, MESessionEnded);

    /* Replacing a direct edge with an application-supplied transform must
       resolve with the original processor while preserving the session. */
    OK(IMFTopologyNode_DisconnectOutput(input, 0));
    IMFTopologyNode *transform;
    IMFTransform *copier;
    IMFMediaTypeHandler *handler;
    IMFMediaType *media;
    OK(IMFStreamDescriptor_GetMediaTypeHandler(stream, &handler));
    OK(IMFMediaTypeHandler_GetCurrentMediaType(handler, &media));
    OK(MFCreateSampleCopierMFT(&copier));
    if (IMFTransform_SetInputType(copier, 0, media, 0) == S_OK) {
        (void)IMFTransform_SetOutputType(copier, 0, media, 0);
    }
    IMFMediaType_Release(media);
    IMFMediaTypeHandler_Release(handler);
    OK(MFCreateTopologyNode(MF_TOPOLOGY_TRANSFORM_NODE, &transform));
    OK(IMFTopologyNode_SetObject(transform, (IUnknown *)copier));
    OK(IMFTopology_AddNode(topology, transform));
    OK(IMFTopologyNode_ConnectOutput(input, 0, transform, 0));
    OK(IMFTopologyNode_ConnectOutput(transform, 0, output, 0));
    OK(IMFMediaSession_SetTopology(session, 0, topology));
    wait_for(session, MESessionTopologySet);
    wait_for_topo(session, MF_TOPOSTATUS_READY);
    /* Interfaces acquired before the first topology must follow the switch. */
    MFCLOCK_STATE state, expected;
    OK(IMFMediaSession_GetClock(session, &current));
    OK(IMFClock_GetState(current, 0, &expected));
    OK(IMFClock_GetState(clock, 0, &state));
    CHECK(state == expected);
    OK(IMFClock_QueryInterface(current, &IID_IMFPresentationClock, (void **)&current_presentation));
    CHECK(IMFPresentationClock_GetTime(presentation, &now) ==
          IMFPresentationClock_GetTime(current_presentation, &paused));
    OK(MFGetService((IUnknown *)session, &MF_RATE_CONTROL_SERVICE, &IID_IMFRateSupport, (void **)&current_rates));
    CHECK(IMFRateSupport_IsRateSupported(rates, FALSE, 2.0f, NULL) ==
          IMFRateSupport_IsRateSupported(current_rates, FALSE, 2.0f, NULL));
    IMFRateSupport_Release(current_rates);
    IMFRateSupport_Release(rates);
    IMFPresentationClock_Release(current_presentation);
    IMFPresentationClock_Release(presentation);
    IMFClock_Release(current);
    IMFTopologyNode_Release(transform);
    IMFTransform_Release(copier);
    OK(IMFMediaSession_Close(session));
    wait_for(session, MESessionClosed);
    OK(IMFMediaSession_Shutdown(session));
    CHECK(IMFMediaSession_GetEvent(session, MF_EVENT_FLAG_NO_WAIT, &event) == MF_E_SHUTDOWN);
    IMFClock_Release(clock);
    IMFVideoDisplayControl_Release(display);
    IMFMediaSession_Release(session);
    IMFTopologyNode_Release(input);
    IMFTopologyNode_Release(output);
    IMFTopology_Release(topology);
    IMFActivate_Release(renderer);
    IMFStreamDescriptor_Release(stream);
    IMFPresentationDescriptor_Release(pd);
    IMFMediaSource_Shutdown(source);
    IMFMediaSource_Release(source);
    IMFSourceResolver_Release(resolver);
    DestroyWindow(window);
    MFShutdown();
    CoUninitialize();
    return 0;
}
