/* Build: i686-w64-mingw32-gcc -O2 -Wall media_mf_d3d11_shared.c -o media_mf_d3d11_shared.exe -ld3d11 -lmfreadwrite -lmfplat -lmfuuid -lole32 -luuid */
#define COBJMACROS
#include <windows.h>
#include <d3d11.h>
#include <dxgi.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mfreadwrite.h>
#include <stdio.h>

static void check(HRESULT hr, const char *where)
{
    if (FAILED(hr)) {
        printf("FAIL %s %08lx\n", where, (unsigned long)hr);
        ExitProcess(1);
    }
}

int main(void)
{
    ID3D11Device *mf_dev = NULL, *render_dev = NULL;
    ID3D11DeviceContext *mf_ctx = NULL, *render_ctx = NULL;
    IMFDXGIDeviceManager *manager = NULL;
    IMFAttributes *reader_attrs = NULL, *out_attrs = NULL;
    IMFSourceReader *reader = NULL;
    IMFMediaType *type = NULL;
    IMFTransform *transform = NULL;
    UINT token = 0;
    unsigned frames = 0;

    CoInitialize(NULL);
    check(MFStartup(MF_VERSION, MFSTARTUP_FULL), "startup");
    check(D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, 0, NULL, 0,
            D3D11_SDK_VERSION, &mf_dev, NULL, &mf_ctx), "mf_dev");
    check(D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, 0, NULL, 0,
            D3D11_SDK_VERSION, &render_dev, NULL, &render_ctx), "render_dev");
    check(MFCreateDXGIDeviceManager(&token, &manager), "manager");
    check(IMFDXGIDeviceManager_ResetDevice(manager, (IUnknown *)mf_dev, token), "reset");

    check(MFCreateAttributes(&reader_attrs, 4), "reader_attrs");
    check(IMFAttributes_SetUnknown(reader_attrs, &MF_SOURCE_READER_D3D_MANAGER, (IUnknown *)manager), "set_mgr");
    check(IMFAttributes_SetUINT32(reader_attrs, &MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1), "adv_vp");
    check(IMFAttributes_SetUINT32(reader_attrs, &MF_SOURCE_READER_D3D11_BIND_FLAGS, D3D11_BIND_SHADER_RESOURCE), "bind");
    check(MFCreateSourceReaderFromURL(L"synthetic.wmv", reader_attrs, &reader), "reader");
    IMFAttributes_Release(reader_attrs);

    check(MFCreateMediaType(&type), "type");
    check(IMFMediaType_SetGUID(type, &MF_MT_MAJOR_TYPE, &MFMediaType_Video), "major");
    check(IMFMediaType_SetGUID(type, &MF_MT_SUBTYPE, &MFVideoFormat_RGB32), "subtype");
    check(IMFSourceReader_SetCurrentMediaType(reader, MF_SOURCE_READER_FIRST_VIDEO_STREAM, NULL, type), "set_type");
    IMFMediaType_Release(type);

    check(IMFSourceReader_GetServiceForStream(reader, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
            &GUID_NULL, &IID_IMFTransform, (void **)&transform), "get_transform");
    check(IMFTransform_GetOutputStreamAttributes(transform, 0, &out_attrs), "out_attrs");
    check(IMFAttributes_SetUINT32(out_attrs, &MF_SA_D3D11_SHARED_WITHOUT_MUTEX, 1), "set_shared");
    IMFAttributes_Release(out_attrs);
    IMFTransform_Release(transform);

    for (;;) {
        IMFSample *sample = NULL;
        DWORD stream = 0, flags = 0;
        LONGLONG time = 0;
        check(IMFSourceReader_ReadSample(reader, MF_SOURCE_READER_FIRST_VIDEO_STREAM, 0,
                &stream, &flags, &time, &sample), "read_sample");
        if (flags & MF_SOURCE_READERF_ENDOFSTREAM) break;
        if (sample) {
            IMFMediaBuffer *buffer = NULL;
            IMFDXGIBuffer *dxgi_buf = NULL;
            ID3D11Texture2D *tex = NULL, *opened = NULL;
            IDXGIResource *dxgi_res = NULL;
            D3D11_TEXTURE2D_DESC desc = {0};
            HANDLE shared = NULL;

            check(IMFSample_GetBufferByIndex(sample, 0, &buffer), "get_buffer");
            check(IMFMediaBuffer_QueryInterface(buffer, &IID_IMFDXGIBuffer, (void **)&dxgi_buf), "qi_dxgi_buf");
            check(IMFDXGIBuffer_GetResource(dxgi_buf, &IID_ID3D11Texture2D, (void **)&tex), "get_tex");
            ID3D11Texture2D_GetDesc(tex, &desc);
            if (!(desc.MiscFlags & D3D11_RESOURCE_MISC_SHARED)) {
                printf("FAIL non-shared misc=%#x bind=%#x\n", (unsigned)desc.MiscFlags, (unsigned)desc.BindFlags);
                ExitProcess(2);
            }
            check(ID3D11Texture2D_QueryInterface(tex, &IID_IDXGIResource, (void **)&dxgi_res), "qi_res");
            check(IDXGIResource_GetSharedHandle(dxgi_res, &shared), "get_shared");
            if (!shared) {
                printf("FAIL null shared handle\n");
                ExitProcess(3);
            }
            check(ID3D11Device_OpenSharedResource(render_dev, shared, &IID_ID3D11Texture2D, (void **)&opened), "open_shared");
            ID3D11Texture2D_Release(opened);
            IDXGIResource_Release(dxgi_res);
            ID3D11Texture2D_Release(tex);
            IMFDXGIBuffer_Release(dxgi_buf);
            IMFMediaBuffer_Release(buffer);
            IMFSample_Release(sample);
            frames++;
        }
    }

    IMFSourceReader_Release(reader);
    IMFDXGIDeviceManager_Release(manager);
    ID3D11DeviceContext_Release(render_ctx);
    ID3D11Device_Release(render_dev);
    ID3D11DeviceContext_Release(mf_ctx);
    ID3D11Device_Release(mf_dev);
    MFShutdown();
    CoUninitialize();

    if (frames == 0) {
        printf("FAIL zero frames\n");
        return 4;
    }
    printf("media mf d3d11 shared ok frames=%u\n", frames);
    return 0;
}
