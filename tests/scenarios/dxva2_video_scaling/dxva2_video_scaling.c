/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 dxva2_video_scaling.c -o dxva2_video_scaling.exe -ld3d9 -ldxva2 */
/* The video processor scales a frame into its service's surface, as a video
 * renderer does for a window of another size than the clip. StretchRect may
 * not scale into the same surface. */
#define COBJMACROS
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <initguid.h>
#include <d3d9.h>
#include <dxva2api.h>

#define CHECK(code, condition) do { if (!(condition)) return (code); } while (0)

int main(void) {
    HWND window = CreateWindowA("STATIC", "video", WS_POPUP, 0, 0, 640, 480, NULL, NULL,
                                GetModuleHandleA(NULL), NULL);
    IDirect3D9 *factory = Direct3DCreate9(D3D_SDK_VERSION);
    IDirect3DDevice9 *device = NULL;
    IDirectXVideoProcessorService *service = NULL;
    IDirectXVideoProcessor *processor = NULL;
    IDirect3DSurface9 *frame = NULL, *target = NULL, *back = NULL, *read = NULL;
    IDirect3DSwapChain9 *chain = NULL;
    D3DPRESENT_PARAMETERS p = {0};
    DXVA2_VideoDesc format = {0};
    DXVA2_VideoProcessBltParams blit = {0};
    DXVA2_VideoSample sample = {0};
    D3DSURFACE_DESC desc;
    D3DLOCKED_RECT lock;
    const RECT whole = {0, 0, 640, 480}, source = {0, 0, 64, 48};

    CHECK(1, window && factory);
    p.SwapEffect = D3DSWAPEFFECT_COPY;
    p.Windowed = TRUE;
    p.hDeviceWindow = window;
    p.PresentationInterval = D3DPRESENT_INTERVAL_IMMEDIATE;
    p.Flags = D3DPRESENTFLAG_VIDEO;
    CHECK(2, SUCCEEDED(IDirect3D9_CreateDevice(factory, 0, D3DDEVTYPE_HAL, GetDesktopWindow(),
        D3DCREATE_SOFTWARE_VERTEXPROCESSING | D3DCREATE_FPU_PRESERVE, &p, &device)));
    p.BackBufferWidth = p.BackBufferHeight = 0;
    p.hDeviceWindow = window;
    CHECK(3, SUCCEEDED(IDirect3DDevice9_CreateAdditionalSwapChain(device, &p, &chain)));
    CHECK(4, SUCCEEDED(DXVA2CreateVideoService(device, &IID_IDirectXVideoProcessorService, (void **)&service)));
    CHECK(5, SUCCEEDED(IDirectXVideoProcessorService_CreateSurface(service, 64, 48, 0, D3DFMT_X8R8G8B8,
        D3DPOOL_DEFAULT, 0, DXVA2_VideoSoftwareRenderTarget, &frame, NULL)));
    CHECK(6, SUCCEEDED(IDirectXVideoProcessorService_CreateSurface(service, 640, 480, 0, D3DFMT_X8R8G8B8,
        D3DPOOL_DEFAULT, 0, DXVA2_VideoProcessorRenderTarget, &target, NULL)));
    CHECK(7, SUCCEEDED(IDirect3DSurface9_GetDesc(target, &desc)) && desc.Usage == 0);

    /* Red on the left half, blue on the right. */
    CHECK(8, SUCCEEDED(IDirect3DSurface9_LockRect(frame, &lock, NULL, 0)));
    for (unsigned y = 0; y < 48; ++y)
        for (unsigned x = 0; x < 64; ++x)
            ((DWORD *)((BYTE *)lock.pBits + y * lock.Pitch))[x] = x < 32 ? 0xffff0000 : 0xff0000ff;
    IDirect3DSurface9_UnlockRect(frame);
    CHECK(9, IDirect3DDevice9_StretchRect(device, frame, NULL, target, NULL, D3DTEXF_POINT) == D3DERR_INVALIDCALL);

    format.SampleWidth = 64;
    format.SampleHeight = 48;
    format.Format = D3DFMT_X8R8G8B8;
    format.SampleFormat.SampleFormat = DXVA2_SampleProgressiveFrame;
    format.InputSampleFreq.Numerator = format.OutputFrameFreq.Numerator = 25;
    format.InputSampleFreq.Denominator = format.OutputFrameFreq.Denominator = 1;
    CHECK(10, SUCCEEDED(IDirectXVideoProcessorService_CreateVideoProcessor(service,
        &DXVA2_VideoProcSoftwareDevice, &format, D3DFMT_X8R8G8B8, 0, &processor)));
    blit.TargetRect = whole;
    blit.BackgroundColor.Alpha = 0xffff;
    blit.Alpha = DXVA2_Fixed32OpaqueAlpha();
    sample.SampleFormat = format.SampleFormat;
    sample.SrcSurface = frame;
    sample.SrcRect = source;
    sample.DstRect = whole;
    sample.PlanarAlpha = DXVA2_Fixed32OpaqueAlpha();
    CHECK(11, SUCCEEDED(IDirectXVideoProcessor_VideoProcessBlt(processor, target, &blit, &sample, 1, NULL)));
    CHECK(12, IDirect3DDevice9_StretchRect(device, frame, NULL, target, NULL, D3DTEXF_POINT) == D3DERR_INVALIDCALL);

    CHECK(13, SUCCEEDED(IDirect3DSwapChain9_GetBackBuffer(chain, 0, D3DBACKBUFFER_TYPE_MONO, &back)));
    CHECK(14, SUCCEEDED(IDirect3DDevice9_StretchRect(device, target, NULL, back, NULL, D3DTEXF_POINT)));
    CHECK(15, SUCCEEDED(IDirect3DSwapChain9_Present(chain, NULL, NULL, NULL, NULL, 0)));
    CHECK(16, SUCCEEDED(IDirect3DDevice9_CreateOffscreenPlainSurface(device, 640, 480, D3DFMT_A8R8G8B8,
        D3DPOOL_SYSTEMMEM, &read, NULL)));
    CHECK(17, SUCCEEDED(IDirect3DSwapChain9_GetFrontBufferData(chain, read)));
    CHECK(18, SUCCEEDED(IDirect3DSurface9_LockRect(read, &lock, NULL, D3DLOCK_READONLY)));
    for (unsigned y = 0; y < 480; y += 479) {
        const DWORD *row = (const DWORD *)((const BYTE *)lock.pBits + y * lock.Pitch);
        CHECK(19, row[0] == 0xffff0000 && row[300] == 0xffff0000 && row[340] == 0xff0000ff && row[639] == 0xff0000ff);
    }
    IDirect3DSurface9_UnlockRect(read);
    return 0;
}
