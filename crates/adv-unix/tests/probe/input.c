/* Host input probe: a decorated window at a nonzero screen origin waits
 * for mouse and keyboard hardware input, then exits on F12's release.
 * The D3D9 variant switches modes on F11's release, entering fullscreen with
 * its window hidden, and on F9's shrinks its
 * fullscreen window or gives it back its size.
 * Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O1 -o input.exe input.c -lgdi32 -luser32
 * Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O1 -DINPUT_DDRAW -o input_ddraw.exe input.c -lgdi32 -luser32 -lddraw -ldxguid
 * Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O1 -DINPUT_D3D9 -o input_d3d9.exe input.c -lgdi32 -luser32 -ld3d9 */
#define COBJMACROS
#include <windows.h>
#ifdef INPUT_DDRAW
#include <ddraw.h>
#endif
#ifdef INPUT_D3D9
#include <d3d9.h>
#endif
#include <stdio.h>

#ifdef INPUT_D3D9
static int toggle_mode(HWND window);
static int toggle_size(HWND window);
#endif

static LRESULT CALLBACK procedure(HWND window, UINT message, WPARAM wparam, LPARAM lparam)
{
    if (message >= WM_MOUSEMOVE && message <= WM_MOUSEWHEEL)
    {
        POINT point = {(short)LOWORD(lparam), (short)HIWORD(lparam)};
        if (message == WM_MOUSEWHEEL) ScreenToClient(window, &point);
        printf("mouse=%x point=%ld,%ld data=%d\n", message, point.x, point.y,
               message == WM_MOUSEWHEEL ? (short)HIWORD(wparam) : 0);
#ifdef INPUT_D3D9
        if (message == WM_MOUSEMOVE && GetCursorPos(&point) && ScreenToClient(window, &point))
            printf("cursor=%ld,%ld\n", point.x, point.y);
#endif
        fflush(stdout);
        return 0;
    }
    if (message == WM_KEYDOWN || message == WM_KEYUP ||
        message == WM_SYSKEYDOWN || message == WM_SYSKEYUP)
    {
        printf("key=%x vk=%u scan=%u extended=%u\n", message, (unsigned)wparam,
               (unsigned)(lparam >> 16) & 255, (unsigned)(lparam >> 24) & 1);
        fflush(stdout);
#ifdef INPUT_D3D9
        if (message == WM_KEYUP && wparam == VK_F11 && !toggle_mode(window)) PostQuitMessage(5);
        if (message == WM_KEYUP && wparam == VK_F9 && !toggle_size(window)) PostQuitMessage(6);
#endif
        if (message == WM_KEYUP && wparam == VK_F12) PostQuitMessage(0);
        return 0;
    }
    return DefWindowProcW(window, message, wparam, lparam);
}

#ifdef INPUT_DDRAW
static int present(HWND window)
{
    IDirectDraw7 *draw;
    IDirectDrawSurface7 *primary, *source;
    IDirectDrawClipper *clipper;
    DDSURFACEDESC2 desc = {sizeof(desc)};
    DDBLTFX fx = {sizeof(fx)};
    RECT rect;
    HRESULT result;
    if (FAILED(DirectDrawCreateEx(NULL, (void **)&draw, &IID_IDirectDraw7, NULL))) return 0;
    if (FAILED(IDirectDraw7_SetCooperativeLevel(draw, window, DDSCL_NORMAL))) return 0;
    desc.dwFlags = DDSD_CAPS;
    desc.ddsCaps.dwCaps = DDSCAPS_PRIMARYSURFACE;
    if (FAILED(IDirectDraw7_CreateSurface(draw, &desc, &primary, NULL))) return 0;
    if (FAILED(IDirectDraw7_CreateClipper(draw, 0, &clipper, NULL))) return 0;
    IDirectDrawClipper_SetHWnd(clipper, 0, window);
    IDirectDrawSurface7_SetClipper(primary, clipper);
    GetClientRect(window, &rect);
    desc.dwFlags = DDSD_CAPS | DDSD_WIDTH | DDSD_HEIGHT;
    desc.ddsCaps.dwCaps = DDSCAPS_OFFSCREENPLAIN | DDSCAPS_SYSTEMMEMORY;
    desc.dwWidth = rect.right;
    desc.dwHeight = rect.bottom;
    if (FAILED(IDirectDraw7_CreateSurface(draw, &desc, &source, NULL))) return 0;
    fx.dwFillColor = 0xff0000;
    IDirectDrawSurface7_Blt(source, NULL, NULL, NULL, DDBLT_COLORFILL | DDBLT_WAIT, &fx);
    MapWindowPoints(window, NULL, (POINT *)&rect, 2);
    result = IDirectDrawSurface7_Blt(primary, &rect, source, NULL, DDBLT_WAIT, NULL);
    IDirectDrawSurface7_Release(source);
    IDirectDrawClipper_Release(clipper);
    IDirectDrawSurface7_Release(primary);
    IDirectDraw7_Release(draw);
    return SUCCEEDED(result);
}
#endif

#ifdef INPUT_D3D9
static IDirect3DDevice9 *device;
static BOOL windowed = TRUE;
static BOOL small;
static RECT windowed_client;
static POINT windowed_origin;
static const RECT fullscreen_client = {0, 0, 800, 600};

static D3DPRESENT_PARAMETERS parameters(HWND window, BOOL windowed)
{
    D3DPRESENT_PARAMETERS params = {0};
    params.Windowed = windowed;
    params.SwapEffect = D3DSWAPEFFECT_DISCARD;
    params.BackBufferFormat = D3DFMT_X8R8G8B8;
    params.hDeviceWindow = window;
    if (!windowed)
    {
        params.BackBufferWidth = fullscreen_client.right;
        params.BackBufferHeight = fullscreen_client.bottom;
    }
    return params;
}

static int present_d3d9_frame(void)
{
    /* The host waits for a distinct frame after each mode or size change. */
    DWORD color = windowed ? 0xffff0000 : (small ? 0xff0000ff : 0xff00ff00);
    return SUCCEEDED(IDirect3DDevice9_Clear(device, 0, NULL, D3DCLEAR_TARGET, color, 1.0f, 0))
        && SUCCEEDED(IDirect3DDevice9_Present(device, NULL, NULL, NULL, NULL));
}

static int present(HWND window)
{
    IDirect3D9 *d3d = Direct3DCreate9(D3D_SDK_VERSION);
    D3DPRESENT_PARAMETERS params = parameters(window, windowed);
    HRESULT result;
    if (!d3d) return 0;
    result = IDirect3D9_CreateDevice(d3d, 0, D3DDEVTYPE_HAL, window,
                                     D3DCREATE_SOFTWARE_VERTEXPROCESSING, &params, &device);
    IDirect3D9_Release(d3d);
    GetClientRect(window, &windowed_client);
    ClientToScreen(window, &windowed_origin);
    return SUCCEEDED(result) && present_d3d9_frame();
}

static int toggle_mode(HWND window)
{
    POINT origin = {0};
    RECT client;
    const RECT *expected_client = windowed ? &fullscreen_client : &windowed_client;
    POINT expected_origin = windowed ? (POINT){0} : windowed_origin;
    D3DPRESENT_PARAMETERS params = parameters(window, !windowed);
    HRESULT result;
    /* Entering fullscreen shows and activates even a hidden window. */
    if (windowed) ShowWindow(window, SW_HIDE);
    result = IDirect3DDevice9_Reset(device, &params);
    if (!IsWindowVisible(window) || GetForegroundWindow() != window
        || GetActiveWindow() != window || GetFocus() != window)
    {
        printf("inactive after reset=%08lx\n", result);
        fflush(stdout);
        return 0;
    }
    if (FAILED(result))
    {
        printf("reset=%08lx\n", result);
        fflush(stdout);
        return 0;
    }
    windowed = !windowed;
    if (!ClipCursor(windowed ? NULL : &fullscreen_client)
        || !ClientToScreen(window, &origin) || !GetClientRect(window, &client)) return 0;
    printf("geometry=%ld,%ld %ldx%ld backbuffer=%ux%u\n", origin.x, origin.y, client.right,
           client.bottom, params.BackBufferWidth, params.BackBufferHeight);
    if (origin.x != expected_origin.x || origin.y != expected_origin.y
        || !EqualRect(&client, expected_client)
        || params.BackBufferWidth != (UINT)client.right || params.BackBufferHeight != (UINT)client.bottom
        || !present_d3d9_frame())
    {
        fflush(stdout);
        return 0;
    }
    /* Direct3D undoes the first size once the window handles messages, even
     * when input was polled before the window got it. */
    GetAsyncKeyState(VK_LBUTTON);
    if (!windowed && !SetWindowPos(window, NULL, 0, 0, 400, 300, SWP_NOMOVE | SWP_NOZORDER)) return 0;
    printf("mode=%s\n", windowed ? "windowed" : "fullscreen");
    fflush(stdout);
    return 1;
}

/* A later resize stays, while the frame still covers the whole screen. */
static int toggle_size(HWND window)
{
    static RECT full;
    int width = 400, height = 300;
    RECT rect;
    GetWindowRect(window, &rect);
    if (!small) full = rect;
    else
    {
        if (rect.right - rect.left != width || rect.bottom - rect.top != height) return 0;
        width = full.right - full.left;
        height = full.bottom - full.top;
    }
    small = !small;
    if (!SetWindowPos(window, NULL, 0, 0, width, height, SWP_NOMOVE | SWP_NOZORDER)
        || !present_d3d9_frame()) return 0;
    printf("mode=%s\n", small ? "small" : "full");
    fflush(stdout);
    return 1;
}
#endif

int main(void)
{
    WNDCLASSW class = {0};
    HWND window;
    RECT rect;
    POINT client = {0, 0};
    MSG message;
    int left = 70;
#ifdef INPUT_D3D9
    left = 920;
#endif

    class.lpfnWndProc = procedure;
    class.hInstance = GetModuleHandleW(NULL);
    class.lpszClassName = L"input-probe";
    class.hbrBackground = (HBRUSH)(COLOR_WINDOW + 1);
    if (!RegisterClassW(&class)) return 2;
    window = CreateWindowExW(0, class.lpszClassName, L"probe", WS_OVERLAPPEDWINDOW,
                             left, 90, 240, 180, NULL, NULL, class.hInstance, NULL);
    if (!window) return 3;
    ShowWindow(window, SW_SHOW);
    SetForegroundWindow(window);
    SetFocus(window);
    UpdateWindow(window);
    GetWindowRect(window, &rect);
    ClientToScreen(window, &client);
    while (PeekMessageW(&message, NULL, 0, 0, PM_REMOVE)) DispatchMessageW(&message);
#if defined(INPUT_DDRAW) || defined(INPUT_D3D9)
    if (!present(window)) return 4;
    printf("ready=0,0\n");
#else
    printf("ready=%ld,%ld\n", client.x - rect.left, client.y - rect.top);
#endif
    fflush(stdout);
    while (GetMessageW(&message, NULL, 0, 0) > 0)
        DispatchMessageW(&message);
#ifdef INPUT_D3D9
    IDirect3DDevice9_Release(device);
#endif
    DestroyWindow(window);
    return (int)message.wParam;
}
