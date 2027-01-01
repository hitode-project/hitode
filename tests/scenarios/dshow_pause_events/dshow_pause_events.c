/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 dshow_pause_events.c -o dshow_pause_events.exe -lstrmiids -lole32 -luuid */
/* When a graph tells the application that it has paused. A filter without pins
 * is the only member; it finishes pausing when the test says so and records
 * each call, and each EC_PAUSED found in the queue, in order:
 *   p Pause, r Run, s Stop, e EC_PAUSED.
 * Exit status: 0, or the source line of the failed check. */
#define COBJMACROS
#include <windows.h>
#include <dshow.h>

#define CHECK(condition) do { if (!(condition)) ExitProcess(__LINE__); } while (0)
#define NOTIFY (WM_APP + 1)

static IGraphBuilder *graph;
static IMediaControl *control;
static IMediaFilter *media;
static IMediaEventEx *events;

static char calls[32];
static LONG used;
static HANDLE settled;
static BOOL cannot_cue, notified;
static FILTER_STATE member_state;
static IFilterGraph *owner;

static void record(char call) {
    LONG at = InterlockedIncrement(&used) - 1;
    CHECK(at < (LONG)sizeof(calls) - 1);
    calls[at] = call;
}

/* Record every queued EC_PAUSED, waiting up to `ms` for the first event. */
static void take_events(DWORD ms) {
    LONG_PTR a, b;
    long code;
    while (IMediaEventEx_GetEvent(events, &code, &a, &b, ms) == S_OK) {
        if (code == EC_PAUSED) {
            CHECK(a == S_OK && b == 0);
            record('e');
            ms = 0;
        }
        IMediaEventEx_FreeEventParams(events, code, a, b);
    }
}

static HRESULT WINAPI member_query(IBaseFilter *iface, REFIID iid, void **out) {
    *out = NULL;
    if (!IsEqualGUID(iid, &IID_IUnknown) && !IsEqualGUID(iid, &IID_IPersist) &&
        !IsEqualGUID(iid, &IID_IMediaFilter) && !IsEqualGUID(iid, &IID_IBaseFilter))
        return E_NOINTERFACE;
    *out = iface;
    return S_OK;
}
static ULONG WINAPI member_addref(IBaseFilter *iface) { (void)iface; return 2; }
static ULONG WINAPI member_release(IBaseFilter *iface) { (void)iface; return 1; }
static HRESULT WINAPI member_class(IBaseFilter *iface, CLSID *out) { (void)iface; *out = IID_IUnknown; return S_OK; }
static HRESULT WINAPI member_stop(IBaseFilter *iface) {
    (void)iface;
    record('s');
    member_state = State_Stopped;
    return S_OK;
}
static HRESULT WINAPI member_pause(IBaseFilter *iface) {
    (void)iface;
    record('p');
    member_state = State_Paused;
    return !cannot_cue && WaitForSingleObject(settled, 0) == WAIT_OBJECT_0 ? S_OK : S_FALSE;
}
static HRESULT WINAPI member_run(IBaseFilter *iface, REFERENCE_TIME start) {
    (void)iface; (void)start;
    take_events(0);
    record('r');
    member_state = State_Running;
    return S_OK;
}
static HRESULT WINAPI member_get_state(IBaseFilter *iface, DWORD ms, FILTER_STATE *out) {
    (void)iface;
    *out = member_state;
    if (member_state != State_Paused) return S_OK;
    if (cannot_cue) return VFW_S_CANT_CUE;
    return WaitForSingleObject(settled, ms) == WAIT_OBJECT_0 ? S_OK : VFW_S_STATE_INTERMEDIATE;
}
static HRESULT WINAPI member_set_clock(IBaseFilter *iface, IReferenceClock *clock) { (void)iface; (void)clock; return S_OK; }
static HRESULT WINAPI member_get_clock(IBaseFilter *iface, IReferenceClock **out) { (void)iface; *out = NULL; return S_OK; }

static HRESULT WINAPI pins_query(IEnumPins *iface, REFIID iid, void **out) { (void)iid; *out = iface; return S_OK; }
static ULONG WINAPI pins_count(IEnumPins *iface) { (void)iface; return 1; }
static HRESULT WINAPI pins_next(IEnumPins *iface, ULONG count, IPin **out, ULONG *fetched) {
    (void)iface; (void)count; (void)out;
    if (fetched) *fetched = 0;
    return S_FALSE;
}
static HRESULT WINAPI pins_skip(IEnumPins *iface, ULONG count) { (void)iface; (void)count; return S_FALSE; }
static HRESULT WINAPI pins_reset(IEnumPins *iface) { (void)iface; return S_OK; }
static HRESULT WINAPI pins_clone(IEnumPins *iface, IEnumPins **out) { *out = iface; return S_OK; }
static IEnumPinsVtbl pins_vtbl = {pins_query, pins_count, pins_count, pins_next, pins_skip, pins_reset, pins_clone};
static IEnumPins no_pins = {&pins_vtbl};

static HRESULT WINAPI member_pins(IBaseFilter *iface, IEnumPins **out) { (void)iface; *out = &no_pins; return S_OK; }
static HRESULT WINAPI member_find(IBaseFilter *iface, LPCWSTR id, IPin **out) { (void)iface; (void)id; *out = NULL; return VFW_E_NOT_FOUND; }
static HRESULT WINAPI member_info(IBaseFilter *iface, FILTER_INFO *info) {
    (void)iface;
    lstrcpyW(info->achName, L"member");
    info->pGraph = owner;
    if (owner) IFilterGraph_AddRef(owner);
    return S_OK;
}
static HRESULT WINAPI member_join(IBaseFilter *iface, IFilterGraph *joined, LPCWSTR name) { (void)iface; (void)name; owner = joined; return S_OK; }
static HRESULT WINAPI member_vendor(IBaseFilter *iface, LPWSTR *out) { (void)iface; *out = NULL; return E_NOTIMPL; }
static IBaseFilterVtbl member_vtbl = {
    member_query, member_addref, member_release, member_class, member_stop, member_pause, member_run,
    member_get_state, member_set_clock, member_get_clock, member_pins, member_find, member_info,
    member_join, member_vendor,
};
static IBaseFilter member = {&member_vtbl};

/* Do each step of `steps`, then compare what was recorded with `expected`:
 *   P, R, S, W IMediaControl::Pause, Run, Stop and StopWhenReady,
 *   F IMediaFilter::Run, + the member finishes pausing.
 * `results` holds 0 (S_OK) or 1 (S_FALSE) for each call. */
static void expect(const char *steps, const char *results, const char *expected, int line) {
    OAFilterState state;
    HRESULT hr;
    DWORD end;

    used = 0;
    ZeroMemory(calls, sizeof(calls));
    member_state = State_Stopped;
    CHECK(CoCreateInstance(&CLSID_FilterGraph, NULL, CLSCTX_INPROC_SERVER, &IID_IGraphBuilder, (void **)&graph) == S_OK);
    CHECK(IGraphBuilder_QueryInterface(graph, &IID_IMediaControl, (void **)&control) == S_OK);
    CHECK(IGraphBuilder_QueryInterface(graph, &IID_IMediaFilter, (void **)&media) == S_OK);
    CHECK(IGraphBuilder_QueryInterface(graph, &IID_IMediaEventEx, (void **)&events) == S_OK);
    CHECK(IGraphBuilder_AddFilter(graph, &member, L"member") == S_OK);
    for (; *steps; ++steps) {
        switch (*steps) {
        case 'P': hr = IMediaControl_Pause(control); break;
        case 'R': hr = IMediaControl_Run(control); break;
        case 'S': hr = IMediaControl_Stop(control); break;
        case 'W': hr = IMediaControl_StopWhenReady(control); break;
        case 'F': hr = IMediaFilter_Run(media, 0); break;
        default:
            /* A running graph's worker records the event itself, before the
             * member runs; only a paused graph leaves it to this thread. */
            SetEvent(settled);
            for (end = GetTickCount() + 5000; IMediaControl_GetState(control, 0, &state) != S_OK; Sleep(1))
                CHECK((LONG)(GetTickCount() - end) < 0);
            if (member_state == State_Paused) take_events(5000);
            continue;
        }
        if (hr != (*results++ == '1' ? S_FALSE : S_OK)) ExitProcess(line);
        take_events(0);
    }
    take_events(50);
    if (lstrcmpA(calls, expected)) ExitProcess(line);
    SetEvent(settled);
    IMediaControl_Stop(control);
    CHECK(IMediaControl_GetState(control, 1000, &state) == S_OK && state == State_Stopped);
    IGraphBuilder_RemoveFilter(graph, &member);
    IMediaEventEx_Release(events);
    IMediaFilter_Release(media);
    IMediaControl_Release(control);
    IGraphBuilder_Release(graph);
    ResetEvent(settled);
}
#define EXPECT(steps, results, expected) expect(steps, results, expected, __LINE__)

/* An application that sizes its video once it hears that the graph paused. */
static LRESULT CALLBACK window_proc(HWND window, UINT message, WPARAM wparam, LPARAM lparam) {
    LONG_PTR a, b;
    long code;
    if (message != NOTIFY) return DefWindowProcA(window, message, wparam, lparam);
    CHECK(lparam == 7);
    while (IMediaEventEx_GetEvent(events, &code, &a, &b, 0) == S_OK) {
        if (code == EC_PAUSED) notified = TRUE;
        IMediaEventEx_FreeEventParams(events, code, a, b);
    }
    return 0;
}

static void check_window(void) {
    WNDCLASSA class = {0};
    DWORD end;
    HWND window;
    MSG msg;

    class.lpfnWndProc = window_proc;
    class.lpszClassName = "dshow_pause_events";
    RegisterClassA(&class);
    window = CreateWindowA("dshow_pause_events", "", WS_POPUP, 0, 0, 16, 16, NULL, NULL, NULL, NULL);
    CHECK(window);
    member_state = State_Stopped;
    used = 0;
    CHECK(CoCreateInstance(&CLSID_FilterGraph, NULL, CLSCTX_INPROC_SERVER, &IID_IGraphBuilder, (void **)&graph) == S_OK);
    CHECK(IGraphBuilder_QueryInterface(graph, &IID_IMediaControl, (void **)&control) == S_OK);
    CHECK(IGraphBuilder_QueryInterface(graph, &IID_IMediaEventEx, (void **)&events) == S_OK);
    CHECK(IGraphBuilder_AddFilter(graph, &member, L"member") == S_OK);
    CHECK(IMediaEventEx_SetNotifyWindow(events, (OAHWND)window, NOTIFY, 7) == S_OK);
    CHECK(IMediaControl_Pause(control) == S_FALSE);
    SetEvent(settled);
    for (end = GetTickCount() + 5000; !notified && (LONG)(GetTickCount() - end) < 0; Sleep(5))
        while (PeekMessageA(&msg, NULL, 0, 0, PM_REMOVE)) DispatchMessageA(&msg);
    CHECK(notified);
    IMediaControl_Stop(control);
    IMediaEventEx_SetNotifyWindow(events, 0, 0, 0);
    IGraphBuilder_RemoveFilter(graph, &member);
    IMediaEventEx_Release(events);
    IMediaControl_Release(control);
    IGraphBuilder_Release(graph);
    DestroyWindow(window);
    ResetEvent(settled);
}

int main(void) {
    CHECK(CoInitialize(NULL) == S_OK);
    settled = CreateEventA(NULL, TRUE, FALSE, NULL);
    CHECK(settled);

    /* The member is still pausing when the call returns. */
    EXPECT("P+", "1", "pe");
    EXPECT("R+", "1", "per");
    EXPECT("PP+", "11", "pe");
    EXPECT("PR+", "11", "per");
    EXPECT("RP+", "11", "pe");
    EXPECT("PRP+", "111", "pe");
    /* Stopping or running at once ends the wait. */
    EXPECT("PS+", "10", "ps");
    EXPECT("RS+", "10", "ps");
    EXPECT("PF+", "10", "pr");
    EXPECT("W+", "1", "ps");
    /* It paused at once. */
    EXPECT("+P", "0", "pe");
    EXPECT("+PP", "00", "pee");
    EXPECT("+PRP", "000", "perpe");
    EXPECT("+R", "0", "pr");
    EXPECT("+RP", "00", "prpe");
    EXPECT("+W", "0", "ps");
    /* It cannot cue, so nothing waits for it. */
    cannot_cue = TRUE;
    EXPECT("P", "1", "pe");
    EXPECT("R", "1", "per");
    cannot_cue = FALSE;

    check_window();
    ExitProcess(0);
}
