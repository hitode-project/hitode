//! Win64 GDI, DirectDraw, Direct3D, DirectSound, waveOut, XAudio2, DirectShow
//! and input fronts.
//!
//! These fronts decode the Microsoft x64 ABI and draw, mix and decode through
//! the shared `adv-device` store. They do not add a second device stack.

// Keep the virtual monitor independent of the last window or backbuffer size.
pub(super) const DESKTOP: (u32, u32) = (1920, 1080);

mod d3d9_pipeline;
pub(crate) use d3d9_pipeline::{d3d_draw_profile_summary, set_d3d_draw_profile_enabled};
mod d3d9_surface;
mod d3d9_swapchain;
mod dshow;
mod dxgi;
#[cfg(feature = "gpu")]
mod modern;
pub(super) use dxgi::dxgi_calls;
#[cfg(feature = "gpu")]
pub(super) use modern::{ModernOutcome, modern_calls};
mod dsound_buffer;
pub(super) use dshow::graph_calls;
mod gdi_text;
mod winmm_wave;
mod xaudio2;

use super::surface::guest_memory;
use crate::user_core::{
    DefWindowProcAction, InputTarget, PostedMessage, RAWINPUT_HEADER_SIZE, RawInputDevice,
    UserCore, WM_QUIT, def_window_proc_action, pack_point,
};
use adv_abi::types::D3DCAPS9;
use adv_cpu::amd64::GuestAddressSpace;
use adv_device::AudioControl;
use adv_device::surface::{
    Access, Blt, BltError, BltFailure, BltSurface, MemoryClass, PixelFormat, Rect, Snapshot,
    SurfaceStore,
};
use std::collections::{HashMap, HashSet};
use std::time::Instant;

const PAGE: u64 = 4096;
const D3DERR_INVALIDCALL: u64 = 0x8876_086c;
const D3DERR_DEVICELOST: u64 = 0x8876_0868;
const D3DERR_DEVICENOTRESET: u64 = 0x8876_0869;
const D3DERR_NOTAVAILABLE: u64 = 0x8876_086a;
const D3DERR_INVALIDDEVICE: u64 = 0x8876_086b;
/// {2270EAF5-ED98-4C2D-AE2B-97007FF345C1}, the emulated default playback
/// device, matching the Win32 DirectSound front's fixed identity.
pub const PLAYBACK_DEVICE_GUID: [u8; 16] = [
    0xf5, 0xea, 0x70, 0x22, 0x98, 0xed, 0x2d, 0x4c, 0xae, 0x2b, 0x97, 0x00, 0x7f, 0xf3, 0x45, 0xc1,
];
/// `DSDEVID_DefaultPlayback` and `DSDEVID_DefaultVoicePlayback`.
pub const DEFAULT_PLAYBACK_GUIDS: [[u8; 16]; 2] = [
    [
        0x00, 0x00, 0xf0, 0xde, 0x6d, 0x9c, 0xed, 0x47, 0xaa, 0xf1, 0x4d, 0xda, 0x8f, 0x2b, 0x5c,
        0x03,
    ],
    [
        0x02, 0x00, 0xf0, 0xde, 0x6d, 0x9c, 0xed, 0x47, 0xaa, 0xf1, 0x4d, 0xda, 0x8f, 0x2b, 0x5c,
        0x03,
    ],
];
const D3DFMT_UNKNOWN: u32 = 0;
const D3DFMT_A8R8G8B8: u32 = 21;
const D3DFMT_X8R8G8B8: u32 = 22;
const D3DFMT_R5G6B5: u32 = 23;

fn d3d_color_format(format: u32) -> bool {
    matches!(format, D3DFMT_A8R8G8B8 | D3DFMT_X8R8G8B8)
}

fn d3d_offscreen_format(format: u32) -> Option<PixelFormat> {
    match format {
        D3DFMT_A8R8G8B8 | D3DFMT_X8R8G8B8 => Some(PixelFormat::Bgra32),
        D3DFMT_R5G6B5 => Some(PixelFormat::Rgb565),
        _ => None,
    }
}

// Color-only transfer policy for the software StretchRect front. RGB565 is
// decoded by the shared SurfaceStore; the X byte is not destination alpha.
fn d3d_stretch_formats(source: u32, destination: u32) -> bool {
    (source == destination && d3d_offscreen_format(source).is_some())
        || matches!(
            (source, destination),
            (D3DFMT_R5G6B5, D3DFMT_X8R8G8B8) | (D3DFMT_X8R8G8B8, D3DFMT_R5G6B5)
        )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrontCall {
    GdiCreateCompatibleDc,
    GdiGetDeviceCaps,
    GdiCreateDibSection,
    GdiBitBlt,
    GdiPatBlt,
    GdiFillRect,
    GdiGetStockObject,
    GdiSelectObject,
    GdiGetGlyphOutlineA,
    GdiGetGlyphOutlineW,
    GdiGetTextMetricsA,
    GdiGetTextMetricsW,
    GdiGetTextExtentPoint32W,
    GdiTextOutW,
    GdiSetTextColor,
    GdiSetBkColor,
    GdiSetBkMode,
    GdiAddFontMemResourceEx,
    GdiRemoveFontMemResourceEx,
    GdiDeleteObject,
    GdiCreatePatternBrush,
    UserRegisterClass,
    UserRegisterClassA,
    UserCreateWindow,
    UserCreateWindowA,
    UserShowWindow,
    UserGetDc,
    UserGetDesktopWindow,
    UserReleaseDc,
    UserBeginPaint,
    UserEndPaint,
    UserDefWindowProc,
    UserDefWindowProcA,
    UserGetMessage,
    UserPeekMessage,
    UserDispatchMessage,
    UserPostMessage,
    UserSendMessage,
    UserSendMessageA,
    UserCallWindowProc,
    UserDestroyWindow,
    UserPostQuitMessage,
    UserGetWindowRect,
    UserGetClientRect,
    UserSetWindowPos,
    UserMoveWindow,
    UserGetAsyncKeyState,
    UserGetKeyState,
    UserGetCursorPos,
    UserGetMessagePos,
    UserScreenToClient,
    UserClientToScreen,
    UserGetKeyboardState,
    UserRegisterRawInputDevices,
    UserGetRawInputData,
    UserGetRawInputBuffer,
    UserGetRawInputDeviceInfo,
    UserGetRawInputDeviceList,
    UserGetRegisteredRawInputDevices,
    UserMsgWaitForMultipleObjectsEx,
    UserMessageBoxA,
    UserMessageBoxW,
    DdCreate,
    DdQuery,
    DdAddRef,
    DdRelease,
    DdCreateSurface,
    DdSetCooperative,
    DdGetSurfaceDesc,
    DdLock,
    DdUnlock,
    DdBlt,
    DdSurfaceQuery,
    DdSurfaceAddRef,
    DdSurfaceRelease,
    D3dCreate9,
    D3dCreate9Ex,
    D3dQuery,
    D3dAddRef,
    D3dRelease,
    D3dAdapterMonitor,
    D3dAdapterCount,
    D3dAdapterModeCount,
    D3dEnumAdapterModes,
    D3dAdapterDisplayMode,
    D3dAdapterDisplayModeEx,
    D3dGetAdapterLuid,
    D3dCheckDeviceType,
    D3dCheckDeviceFormat,
    D3dCheckDeviceMultiSampleType,
    D3dCheckDepthStencilMatch,
    D3dCheckDeviceFormatConversion,
    D3dGetDeviceCaps,
    D3dCreateDevice,
    D3dCreateDeviceEx,
    DevQuery,
    DevAddRef,
    DevRelease,
    DevGetDirect3D,
    DevGetDeviceCaps,
    DevGetDisplayMode,
    DevGetCreationParameters,
    DevCreateAdditionalChain,
    DevGetSwapChain,
    DevCountSwapChains,
    ChainQuery,
    ChainAddRef,
    ChainRelease,
    ChainPresent,
    ChainGetBackBuffer,
    ChainGetDisplayMode,
    ChainGetDevice,
    ChainGetPresentParameters,
    DevGetBackBuffer,
    DevCreateUnsupportedTarget,
    DevSetRenderTarget,
    DevGetRenderTarget,
    DevSetDepthStencil,
    DevGetDepthStencil,
    DevCreateOffscreen,
    DevStretchRect,
    DevColorFill,
    DevUpdateSurface,
    DevReadback,
    SurfQuery,
    SurfAddRef,
    SurfRelease,
    SurfGetDevice,
    SurfGetType,
    SurfGetDesc,
    SurfLockRect,
    SurfUnlockRect,
    SurfGetDc,
    SurfReleaseDc,
    DevSetRenderState,
    DevGetRenderState,
    DevSetScissor,
    DevGetScissor,
    DevBeginScene,
    DevEndScene,
    DevClear,
    DevTestCooperativeLevel,
    DevReset,
    DevSetViewport,
    DevGetViewport,
    DevCreateTexture,
    DevUpdateTexture,
    DevCreateVertexBuffer,
    DevCreateIndexBuffer,
    DevCreateRenderTarget,
    DevSetTransform,
    DevGetTransform,
    DevSetTexture,
    DevGetTexture,
    DevSetTextureStageState,
    DevGetTextureStageState,
    DevSetSamplerState,
    DevGetSamplerState,
    DevSetFvf,
    DevGetFvf,
    DevSetStreamSource,
    DevGetStreamSource,
    DevSetIndices,
    DevGetIndices,
    DevCreateVertexDeclaration,
    DevSetVertexDeclaration,
    DevGetVertexDeclaration,
    DevCreateVertexShader,
    DevSetVertexShader,
    DevGetVertexShader,
    DevCreatePixelShader,
    DevSetPixelShader,
    DevGetPixelShader,
    DevDrawPrimitive,
    DevDrawIndexedPrimitive,
    DevDrawPrimitiveUp,
    DevDrawIndexedPrimitiveUp,
    TexQuery,
    TexAddRef,
    TexRelease,
    TexGetDevice,
    TexGetType,
    TexGetLevelCount,
    TexGetLevelDesc,
    TexGetSurfaceLevel,
    TexLockRect,
    TexUnlockRect,
    TexAddDirtyRect,
    BufQuery,
    BufAddRef,
    BufRelease,
    BufGetDevice,
    BufGetType,
    BufLock,
    BufUnlock,
    BufGetDesc,
    DummyComQuery,
    DummyComAddRef,
    DummyComRelease,
    DummyComDevice,
    NotImplemented,
    DevPresent,
    DsCreate,
    DsEnumerateA,
    DsEnumerateW,
    DsGetDeviceId,
    DsQuery,
    DsAddRef,
    DsRelease,
    DsCreateBuffer,
    DsGetCaps,
    DsDuplicateBuffer,
    DsSetCooperativeLevel,
    DsCompact,
    DsGetSpeakerConfig,
    DsSetSpeakerConfig,
    DsBufQuery,
    DsBufAddRef,
    DsBufRelease,
    DsBufCaps,
    DsBufPosition,
    DsBufFormat,
    DsBufSetFormat,
    DsBufStatus,
    DsBufSeek,
    DsBufStop,
    DsBufGetVolume,
    DsBufGetPan,
    DsBufGetFrequency,
    DsBufVolume,
    DsBufPan,
    DsBufFrequency,
    DsBufLock,
    DsBufUnlock,
    DsBufPlay,
    DsNotifyQuery,
    DsNotifyAddRef,
    DsNotifyRelease,
    DsNotifySetPositions,
    CoInitialize,
    CoUninitialize,
    CoCreateInstance,
    MfRenderer(bool),
    MfVideo(&'static str),
    MfGetService,
    MfCreateMediaSession,
    MfSessionGetService,
    MfAudioVol(&'static str),
    MfCallback(&'static str),
    Graph(&'static str),
    Dxgi(&'static str),
    #[cfg(feature = "gpu")]
    Modern(&'static str, &'static str),
    WaveOut(&'static str),
    XaCreate,
    XaQuery,
    XaAddRef,
    XaRelease,
    XaCreateSource,
    XaCreateMaster,
    XaStartEngine,
    XaStopEngine,
    XaVoiceQuery,
    XaSetVolume,
    XaDestroyVoice,
    XaVoiceStart,
    XaVoiceStop,
    XaSubmitBuffer,
    XaGetState,
    ReturnZero,
}

pub const FRONT_CALLS: &[FrontCall] = &[
    FrontCall::GdiCreateCompatibleDc,
    FrontCall::GdiGetDeviceCaps,
    FrontCall::GdiCreateDibSection,
    FrontCall::GdiBitBlt,
    FrontCall::GdiPatBlt,
    FrontCall::GdiFillRect,
    FrontCall::GdiGetStockObject,
    FrontCall::GdiSelectObject,
    FrontCall::GdiGetGlyphOutlineA,
    FrontCall::GdiGetGlyphOutlineW,
    FrontCall::GdiGetTextMetricsA,
    FrontCall::GdiGetTextMetricsW,
    FrontCall::GdiGetTextExtentPoint32W,
    FrontCall::GdiTextOutW,
    FrontCall::GdiSetTextColor,
    FrontCall::GdiSetBkColor,
    FrontCall::GdiSetBkMode,
    FrontCall::GdiAddFontMemResourceEx,
    FrontCall::GdiRemoveFontMemResourceEx,
    FrontCall::GdiDeleteObject,
    FrontCall::GdiCreatePatternBrush,
    FrontCall::UserRegisterClass,
    FrontCall::UserRegisterClassA,
    FrontCall::UserCreateWindow,
    FrontCall::UserCreateWindowA,
    FrontCall::UserShowWindow,
    FrontCall::UserGetDc,
    FrontCall::UserGetDesktopWindow,
    FrontCall::UserReleaseDc,
    FrontCall::UserBeginPaint,
    FrontCall::UserEndPaint,
    FrontCall::UserDefWindowProc,
    FrontCall::UserDefWindowProcA,
    FrontCall::UserGetMessage,
    FrontCall::UserPeekMessage,
    FrontCall::UserDispatchMessage,
    FrontCall::UserPostMessage,
    FrontCall::UserSendMessage,
    FrontCall::UserSendMessageA,
    FrontCall::UserCallWindowProc,
    FrontCall::UserDestroyWindow,
    FrontCall::UserPostQuitMessage,
    FrontCall::UserGetWindowRect,
    FrontCall::UserGetClientRect,
    FrontCall::UserSetWindowPos,
    FrontCall::UserMoveWindow,
    FrontCall::UserGetAsyncKeyState,
    FrontCall::UserGetKeyState,
    FrontCall::UserGetCursorPos,
    FrontCall::UserGetMessagePos,
    FrontCall::UserScreenToClient,
    FrontCall::UserClientToScreen,
    FrontCall::UserGetKeyboardState,
    FrontCall::UserRegisterRawInputDevices,
    FrontCall::UserGetRawInputData,
    FrontCall::UserGetRawInputBuffer,
    FrontCall::UserGetRawInputDeviceInfo,
    FrontCall::UserGetRawInputDeviceList,
    FrontCall::UserGetRegisteredRawInputDevices,
    FrontCall::UserMsgWaitForMultipleObjectsEx,
    FrontCall::UserMessageBoxA,
    FrontCall::UserMessageBoxW,
    FrontCall::DdCreate,
    FrontCall::DdQuery,
    FrontCall::DdAddRef,
    FrontCall::DdRelease,
    FrontCall::DdCreateSurface,
    FrontCall::DdSetCooperative,
    FrontCall::DdGetSurfaceDesc,
    FrontCall::DdLock,
    FrontCall::DdUnlock,
    FrontCall::DdBlt,
    FrontCall::DdSurfaceQuery,
    FrontCall::DdSurfaceAddRef,
    FrontCall::DdSurfaceRelease,
    FrontCall::D3dCreate9,
    FrontCall::D3dCreate9Ex,
    FrontCall::D3dQuery,
    FrontCall::D3dAddRef,
    FrontCall::D3dRelease,
    FrontCall::D3dAdapterCount,
    FrontCall::D3dAdapterModeCount,
    FrontCall::D3dEnumAdapterModes,
    FrontCall::D3dAdapterDisplayMode,
    FrontCall::D3dAdapterDisplayModeEx,
    FrontCall::D3dGetAdapterLuid,
    FrontCall::D3dCheckDeviceType,
    FrontCall::D3dCheckDeviceFormat,
    FrontCall::D3dCheckDeviceMultiSampleType,
    FrontCall::D3dCheckDepthStencilMatch,
    FrontCall::D3dCheckDeviceFormatConversion,
    FrontCall::D3dGetDeviceCaps,
    FrontCall::D3dCreateDevice,
    FrontCall::D3dCreateDeviceEx,
    FrontCall::DevQuery,
    FrontCall::DevAddRef,
    FrontCall::DevRelease,
    FrontCall::DevGetDirect3D,
    FrontCall::DevGetDeviceCaps,
    FrontCall::DevGetDisplayMode,
    FrontCall::DevGetCreationParameters,
    FrontCall::DevCreateAdditionalChain,
    FrontCall::DevGetSwapChain,
    FrontCall::DevCountSwapChains,
    FrontCall::ChainQuery,
    FrontCall::ChainAddRef,
    FrontCall::ChainRelease,
    FrontCall::ChainPresent,
    FrontCall::ChainGetBackBuffer,
    FrontCall::ChainGetDisplayMode,
    FrontCall::ChainGetDevice,
    FrontCall::ChainGetPresentParameters,
    FrontCall::DevGetBackBuffer,
    FrontCall::DevCreateUnsupportedTarget,
    FrontCall::DevSetRenderTarget,
    FrontCall::DevGetRenderTarget,
    FrontCall::DevSetDepthStencil,
    FrontCall::DevGetDepthStencil,
    FrontCall::DevCreateOffscreen,
    FrontCall::DevStretchRect,
    FrontCall::DevColorFill,
    FrontCall::DevUpdateSurface,
    FrontCall::DevReadback,
    FrontCall::SurfQuery,
    FrontCall::SurfAddRef,
    FrontCall::SurfRelease,
    FrontCall::SurfGetDevice,
    FrontCall::SurfGetType,
    FrontCall::SurfGetDesc,
    FrontCall::SurfLockRect,
    FrontCall::SurfUnlockRect,
    FrontCall::SurfGetDc,
    FrontCall::SurfReleaseDc,
    FrontCall::DevSetRenderState,
    FrontCall::DevGetRenderState,
    FrontCall::DevSetScissor,
    FrontCall::DevGetScissor,
    FrontCall::DevBeginScene,
    FrontCall::DevEndScene,
    FrontCall::DevClear,
    FrontCall::DevTestCooperativeLevel,
    FrontCall::DevReset,
    FrontCall::DevSetViewport,
    FrontCall::DevGetViewport,
    FrontCall::DevCreateTexture,
    FrontCall::DevUpdateTexture,
    FrontCall::DevCreateVertexBuffer,
    FrontCall::DevCreateIndexBuffer,
    FrontCall::DevCreateRenderTarget,
    FrontCall::DevSetTransform,
    FrontCall::DevGetTransform,
    FrontCall::DevSetTexture,
    FrontCall::DevGetTexture,
    FrontCall::DevSetTextureStageState,
    FrontCall::DevGetTextureStageState,
    FrontCall::DevSetSamplerState,
    FrontCall::DevGetSamplerState,
    FrontCall::DevSetFvf,
    FrontCall::DevGetFvf,
    FrontCall::DevSetStreamSource,
    FrontCall::DevGetStreamSource,
    FrontCall::DevSetIndices,
    FrontCall::DevGetIndices,
    FrontCall::DevCreateVertexDeclaration,
    FrontCall::DevSetVertexDeclaration,
    FrontCall::DevGetVertexDeclaration,
    FrontCall::DevCreateVertexShader,
    FrontCall::DevSetVertexShader,
    FrontCall::DevGetVertexShader,
    FrontCall::DevCreatePixelShader,
    FrontCall::DevSetPixelShader,
    FrontCall::DevGetPixelShader,
    FrontCall::DevDrawPrimitive,
    FrontCall::DevDrawIndexedPrimitive,
    FrontCall::DevDrawPrimitiveUp,
    FrontCall::DevDrawIndexedPrimitiveUp,
    FrontCall::TexQuery,
    FrontCall::TexAddRef,
    FrontCall::TexRelease,
    FrontCall::TexGetDevice,
    FrontCall::TexGetType,
    FrontCall::TexGetLevelCount,
    FrontCall::TexGetLevelDesc,
    FrontCall::TexGetSurfaceLevel,
    FrontCall::TexLockRect,
    FrontCall::TexUnlockRect,
    FrontCall::TexAddDirtyRect,
    FrontCall::BufQuery,
    FrontCall::BufAddRef,
    FrontCall::BufRelease,
    FrontCall::BufGetDevice,
    FrontCall::BufGetType,
    FrontCall::BufLock,
    FrontCall::BufUnlock,
    FrontCall::BufGetDesc,
    FrontCall::DummyComQuery,
    FrontCall::DummyComAddRef,
    FrontCall::DummyComRelease,
    FrontCall::DummyComDevice,
    FrontCall::NotImplemented,
    FrontCall::DevPresent,
    FrontCall::DsCreate,
    FrontCall::DsEnumerateA,
    FrontCall::DsEnumerateW,
    FrontCall::DsGetDeviceId,
    FrontCall::DsQuery,
    FrontCall::DsAddRef,
    FrontCall::DsRelease,
    FrontCall::DsCreateBuffer,
    FrontCall::DsGetCaps,
    FrontCall::DsDuplicateBuffer,
    FrontCall::DsSetCooperativeLevel,
    FrontCall::DsCompact,
    FrontCall::DsGetSpeakerConfig,
    FrontCall::DsSetSpeakerConfig,
    FrontCall::DsBufQuery,
    FrontCall::DsBufAddRef,
    FrontCall::DsBufRelease,
    FrontCall::DsBufCaps,
    FrontCall::DsBufPosition,
    FrontCall::DsBufFormat,
    FrontCall::DsBufSetFormat,
    FrontCall::DsBufStatus,
    FrontCall::DsBufSeek,
    FrontCall::DsBufStop,
    FrontCall::DsBufGetVolume,
    FrontCall::DsBufGetPan,
    FrontCall::DsBufGetFrequency,
    FrontCall::DsBufVolume,
    FrontCall::DsBufPan,
    FrontCall::DsBufFrequency,
    FrontCall::DsBufLock,
    FrontCall::DsBufUnlock,
    FrontCall::DsBufPlay,
    FrontCall::DsNotifyQuery,
    FrontCall::DsNotifyAddRef,
    FrontCall::DsNotifyRelease,
    FrontCall::DsNotifySetPositions,
    FrontCall::CoInitialize,
    FrontCall::CoUninitialize,
    FrontCall::CoCreateInstance,
    FrontCall::D3dAdapterMonitor,
    FrontCall::MfVideo("Create"),
    FrontCall::MfVideo("QueryInterface"),
    FrontCall::MfVideo("AddRef"),
    FrontCall::MfVideo("Release"),
    FrontCall::MfVideo("InitializeRenderer"),
    FrontCall::MfVideo("SinkGetCharacteristics"),
    FrontCall::MfVideo("SinkAddStreamSink"),
    FrontCall::MfVideo("SinkRemoveStreamSink"),
    FrontCall::MfVideo("SinkGetStreamSinkCount"),
    FrontCall::MfVideo("SinkGetStreamSinkByIndex"),
    FrontCall::MfVideo("SinkGetStreamSinkById"),
    FrontCall::MfVideo("SinkSetPresentationClock"),
    FrontCall::MfVideo("SinkGetPresentationClock"),
    FrontCall::MfVideo("SinkShutdown"),
    FrontCall::MfVideo("GetService"),
    FrontCall::MfVideo("GetNativeVideoSize"),
    FrontCall::MfVideo("GetIdealVideoSize"),
    FrontCall::MfVideo("SetVideoPosition"),
    FrontCall::MfVideo("GetVideoPosition"),
    FrontCall::MfVideo("SetAspectRatioMode"),
    FrontCall::MfVideo("GetAspectRatioMode"),
    FrontCall::MfVideo("SetVideoWindow"),
    FrontCall::MfVideo("GetVideoWindow"),
    FrontCall::MfVideo("RepaintVideo"),
    FrontCall::MfVideo("GetCurrentImage"),
    FrontCall::MfVideo("SetBorderColor"),
    FrontCall::MfVideo("GetBorderColor"),
    FrontCall::MfVideo("SetRenderingPrefs"),
    FrontCall::MfVideo("GetRenderingPrefs"),
    FrontCall::MfVideo("SetFullscreen"),
    FrontCall::MfVideo("GetFullscreen"),
    FrontCall::MfGetService,
    FrontCall::MfCreateMediaSession,
    FrontCall::MfSessionGetService,
    FrontCall::MfAudioVol("QueryInterface"),
    FrontCall::MfAudioVol("AddRef"),
    FrontCall::MfAudioVol("Release"),
    FrontCall::MfAudioVol("GetChannelCount"),
    FrontCall::MfAudioVol("SetChannelVolume"),
    FrontCall::MfAudioVol("GetChannelVolume"),
    FrontCall::MfAudioVol("SetAllVolumes"),
    FrontCall::MfAudioVol("GetAllVolumes"),
    FrontCall::MfAudioVol("SetMasterVolume"),
    FrontCall::MfAudioVol("GetMasterVolume"),
    FrontCall::MfAudioVol("SetMute"),
    FrontCall::MfAudioVol("GetMute"),
    FrontCall::MfRenderer(true),
    FrontCall::MfRenderer(false),
    FrontCall::MfCallback("QueryInterface"),
    FrontCall::MfCallback("AddRef"),
    FrontCall::MfCallback("Release"),
    FrontCall::MfCallback("OnClockStart"),
    FrontCall::MfCallback("OnClockStop"),
    FrontCall::MfCallback("OnClockPause"),
    FrontCall::MfCallback("OnClockRestart"),
    FrontCall::MfCallback("OnProcessSample"),
    FrontCall::MfCallback("OnShutdown"),
    FrontCall::WaveOut("waveOutGetNumDevs"),
    FrontCall::WaveOut("waveOutOpen"),
    FrontCall::WaveOut("waveOutClose"),
    FrontCall::WaveOut("waveOutPrepareHeader"),
    FrontCall::WaveOut("waveOutUnprepareHeader"),
    FrontCall::WaveOut("waveOutWrite"),
    FrontCall::WaveOut("waveOutPause"),
    FrontCall::WaveOut("waveOutRestart"),
    FrontCall::WaveOut("waveOutReset"),
    FrontCall::WaveOut("waveOutGetPosition"),
    FrontCall::WaveOut("waveOutGetVolume"),
    FrontCall::WaveOut("waveOutSetVolume"),
    FrontCall::WaveOut("waveOutGetDevCapsA"),
    FrontCall::WaveOut("waveOutGetDevCapsW"),
    FrontCall::WaveOut("waveOutGetID"),
    FrontCall::WaveOut("waveOutBreakLoop"),
    FrontCall::XaCreate,
    FrontCall::XaQuery,
    FrontCall::XaAddRef,
    FrontCall::XaRelease,
    FrontCall::XaCreateSource,
    FrontCall::XaCreateMaster,
    FrontCall::XaStartEngine,
    FrontCall::XaStopEngine,
    FrontCall::XaVoiceQuery,
    FrontCall::XaSetVolume,
    FrontCall::XaDestroyVoice,
    FrontCall::XaVoiceStart,
    FrontCall::XaVoiceStop,
    FrontCall::XaSubmitBuffer,
    FrontCall::XaGetState,
    FrontCall::ReturnZero,
];

pub struct Fronts {
    pub store: SurfaceStore,
    pub(crate) audio_out: AudioControl,
    audio_tick_ms: Option<u64>,
    waves: winmm_wave::Waves,
    xaudio_engines: HashMap<u64, xaudio2::Engine>,
    xaudio_voice_objs: HashMap<u64, u64>,
    xaudio_generation: u64,
    next_handle: u64,
    kmt_adapters: HashSet<u32>,
    kmt_devices: HashSet<u32>,
    dcs: HashMap<u64, Dc>,
    fonts: gdi_text::Fonts,
    codepage: u32,
    windows: HashMap<u64, Window>,
    top_level_order: Vec<u64>,
    window_seq: u64,
    classes: HashMap<u16, u64>,
    class_names: HashMap<String, u16>,
    class_display: HashMap<u16, String>,
    cursor_counts: HashMap<u32, i32>,
    next_class_atom: u16,
    d3d_factories: HashMap<u64, u32>,
    d3d_devices: HashMap<u64, D3dDevice>,
    d3d_surfaces: HashMap<u64, d3d9_surface::Resource>,
    d3d_chains: HashMap<u64, d3d9_swapchain::Chain>,
    d3d_textures: HashMap<u64, d3d9_pipeline::Texture>,
    d3d_buffers: HashMap<u64, d3d9_pipeline::Buffer>,
    d3d_dummies: HashMap<u64, d3d9_pipeline::DummyObject>,
    d3d_buf_cursor: u64,
    desktop: u64,
    activated: u64,
    dibs: HashMap<u64, u32>,
    pattern_brushes: HashMap<u64, u32>,
    cursors: HashSet<u64>,
    cursor_cache: HashMap<u64, u64>,
    menus: HashSet<u64>,
    accelerators: HashSet<u64>,
    presented_window: u64,
    user: UserCore,
    process_dpi_context: Option<u32>,
    sound_devices: HashMap<u64, dsound_buffer::Device>,
    sound_primaries: HashMap<u64, dsound_buffer::Primary>,
    sound_buffers: HashMap<u64, dsound_buffer::Buffer>,
    notify_objects: HashMap<u64, (u64, u32)>,
    notify_events: HashMap<u64, u32>,
    notify_guest: HashMap<u32, u64>,
    next_notify_event: u32,
    pending_audio_notices: Vec<(u64, u64, u64, u64, bool)>,
    pub(crate) pending_event_signals: Vec<u64>,
    graphs: HashMap<u64, dshow::Graph>,
    sinks: HashMap<u64, dshow::SampleSink>,
    mf_audio_vols: HashMap<u64, dshow::AudioVolumeObj>,
    dxgi: HashMap<u64, dxgi::Object>,
    #[cfg(feature = "gpu")]
    modern: Option<Box<modern::Runtime>>,
    #[cfg(feature = "gpu")]
    modern_wait_deadline: Option<std::time::Instant>,
    #[cfg(feature = "gpu")]
    modern_host_closed: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    #[cfg(feature = "gpu")]
    d3d9_gpu: Option<std::cell::RefCell<adv_device::gpu::Gpu>>,
    #[cfg(feature = "gpu")]
    native_present: bool,
    #[cfg(feature = "gpu")]
    presented_native: u64,
    presented: u64,
    thunks: HashMap<FrontCall, u64>,
}

fn write_msg64(m: PostedMessage, memory: &mut GuestAddressSpace, out: u64) -> Result<(), String> {
    if input_trace_enabled() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static MOVE_COUNT: AtomicU64 = AtomicU64::new(0);
        let is_btn = matches!(m.id, 0x201..=0x209 | 0x0084 | 0x0021 | 0x00ff);
        let is_sampled_move = m.id == 0x200
            && MOVE_COUNT
                .fetch_add(1, Ordering::Relaxed)
                .is_multiple_of(60);
        if is_btn || is_sampled_move {
            let lx = m.lparam as i16 as i32;
            let ly = (m.lparam >> 16) as i16 as i32;
            eprintln!(
                "[win64-input] dequeue hwnd={:#x} msg={:#x} wp={:#x} lp=({lx},{ly}) pt=({},{})",
                m.hwnd, m.id, m.wparam, m.point[0], m.point[1]
            );
        }
    }
    // MSG on Win64: HWND, message, padding, WPARAM, LPARAM, time, POINT, padding.
    let mut msg = [0u8; 48];
    msg[0..8].copy_from_slice(&m.hwnd.to_le_bytes());
    msg[8..12].copy_from_slice(&m.id.to_le_bytes());
    msg[16..24].copy_from_slice(&m.wparam.to_le_bytes());
    msg[24..32].copy_from_slice(&m.lparam.to_le_bytes());
    msg[32..36].copy_from_slice(&m.time.to_le_bytes());
    msg[36..40].copy_from_slice(&m.point[0].to_le_bytes());
    msg[40..44].copy_from_slice(&m.point[1].to_le_bytes());
    memory.write(out, &msg).map_err(|e| format!("{e:?}"))
}

// Stock brush handles are stable, distinct from bitmap and DC identities.
const STOCK_BRUSH_BASE: u64 = 0x300;
const PATCOPY: u32 = 0x00f0_0021;
const BLACKNESS: u32 = 0x0000_0042;
const WHITENESS: u32 = 0x00ff_0062;
fn stock_brush(index: u32) -> Option<u64> {
    (index <= 5).then(|| STOCK_BRUSH_BASE + u64::from(index) * 4)
}
fn stock_color(handle: u64) -> Option<Option<u32>> {
    let offset = handle.checked_sub(STOCK_BRUSH_BASE)?;
    if offset % 4 != 0 {
        return None;
    }
    match offset / 4 {
        0 => Some(Some(0xffff_ffff)),
        1 => Some(Some(0xffc0_c0c0)),
        2 => Some(Some(0xff80_8080)),
        3 => Some(Some(0xff40_4040)),
        4 => Some(Some(0xff00_0000)),
        5 => Some(None), // NULL_BRUSH (hollow)
        _ => None,
    }
}

struct Dc {
    surface: u32,
    default_bitmap: Option<u64>,
    selected_bitmap: Option<u64>,
    selected_brush: u64,
    selected_font: u64,
    text_color: u32,
    background_color: u32,
    background_mode: u32,
    window: Option<u64>,
}

/// Non-client frame insets `(left, top, right, bottom)` at 96 DPI matching
/// Wine's `dlls/win32u/defwnd.c:adjust_window_rect` and `system_metric()`.
pub(crate) fn window_frame_insets(
    style: u32,
    ex_style: u32,
    has_menu: bool,
) -> (i32, i32, i32, i32) {
    const WS_CAPTION: u32 = 0x00c0_0000;
    const WS_BORDER: u32 = 0x0080_0000;
    const WS_DLGFRAME: u32 = 0x0040_0000;
    const WS_THICKFRAME: u32 = 0x0004_0000;
    const WS_EX_DLGMODALFRAME: u32 = 0x0000_0001;
    const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    const WS_EX_CLIENTEDGE: u32 = 0x0000_0200;
    const WS_EX_STATICEDGE: u32 = 0x0002_0000;

    let mut adjust = 0i32;
    if (ex_style & (WS_EX_STATICEDGE | WS_EX_DLGMODALFRAME)) == WS_EX_STATICEDGE {
        adjust = 1;
    } else if (ex_style & WS_EX_DLGMODALFRAME) != 0 || (style & (WS_THICKFRAME | WS_DLGFRAME)) != 0
    {
        adjust = 2;
    }
    if (style & WS_THICKFRAME) != 0 {
        adjust += 1; // iBorderWidth (1) + iPaddedBorderWidth (0)
    }
    if (style & (WS_BORDER | WS_DLGFRAME)) != 0 || (ex_style & WS_EX_DLGMODALFRAME) != 0 {
        adjust += 1;
    }
    let mut left = adjust;
    let mut top = adjust;
    let mut right = adjust;
    let mut bottom = adjust;
    if (style & WS_CAPTION) == WS_CAPTION {
        if (ex_style & WS_EX_TOOLWINDOW) != 0 {
            top += 16; // SM_CYSMCAPTION
        } else {
            top += 19; // SM_CYCAPTION
        }
    }
    if has_menu {
        top += 19; // SM_CYMENU
    }
    if (ex_style & WS_EX_CLIENTEDGE) != 0 {
        left += 2;
        top += 2;
        right += 2;
        bottom += 2;
    }
    (left, top, right, bottom)
}

pub(crate) fn input_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("HITODE_WIN64_INPUT_TRACE").is_some())
}

struct Window {
    last_size: Option<(u64, u32, u32)>,
    owner_tid: u32,
    surface: u32,
    visible: bool,
    paint_pending: bool,
    paint_dc: Option<u64>,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    wndproc: u64,
    longs: HashMap<i32, u64>,
    props: HashMap<String, u64>,
    parent: u64,
    owner: u64,
    class_name: String,
    text: String,
    font: u64,
    dialog_info: u64,
    children: Vec<u64>,
    created_us: u64,
    is_unicode: bool,
    check: u32,
    items: Vec<String>,
    selection: i32,
    range: Option<(i32, i32)>,
    value: i32,
}

impl Window {
    fn style(&self) -> u32 {
        self.longs.get(&-16).copied().unwrap_or(0) as u32
    }

    fn ex_style(&self) -> u32 {
        self.longs.get(&-20).copied().unwrap_or(0) as u32
    }

    fn control_id(&self) -> u32 {
        self.longs.get(&-12).copied().unwrap_or(0) as u32
    }

    fn enabled(&self) -> bool {
        self.style() & 0x0800_0000 == 0
    }

    fn control_kind(&self) -> adv_device::ui::ControlKind {
        let list = if self.class_name.eq_ignore_ascii_case("SysListView32") {
            self.style() & 0x1000 == 0
        } else {
            self.style() & (0x8 | 0x800) == 0
                && (self.style() & 0x30 == 0 || self.style() & 0x40 != 0)
        };
        adv_device::ui::kind(&self.class_name, self.style(), list, false)
    }

    /// Client area relative to this window's own origin: `(client_x, client_y, client_w, client_h)`.
    fn client_rect_screen(&self) -> (i32, i32, u32, u32) {
        let (l, t, r, b) = window_frame_insets(self.style(), self.ex_style(), false);
        let h_frame = (l + r).max(0) as u32;
        let v_frame = (t + b).max(0) as u32;
        let (cx, cw) = if self.width > h_frame {
            (self.x.saturating_add(l), self.width - h_frame)
        } else {
            (self.x, self.width.max(1))
        };
        let (cy, ch) = if self.height > v_frame {
            (self.y.saturating_add(t), self.height - v_frame)
        } else {
            (self.y, self.height.max(1))
        };
        (cx, cy, cw, ch)
    }
}

/// One software color buffer per device, retained from Clear through Present.
struct D3dDevice {
    scissor: Rect,
    scissor_enabled: bool,
    in_scene: bool,
    factory: u64,
    copy_swap: bool,
    focus: u64,
    behavior_flags: u32,
    windowed: bool,
    color_format: u32,
    backbuffer_object: Option<u64>,
    swap_chain: Option<u64>,
    present_parameters: Option<[u8; 64]>,
    backbuffer: Option<u32>,
    current_rt: Option<u32>,
    viewport: Rect,
    depth_range: [u32; 2],
    depth: Option<d3d9_swapchain::Depth16>,
    hwnd: u64,
    refs: u32,
    render_states: HashMap<u32, u32>,
    textures: [Option<u64>; 8],
    stage_states: HashMap<(u32, u32), u32>,
    sampler_states: HashMap<(u32, u32), u32>,
    transforms: HashMap<u32, [f32; 16]>,
    fvf: u32,
    vertex_decl: u64,
    streams: [(u64, u32, u32); 4],
    indices: u64,
    vertex_shader: u64,
    pixel_shader: u64,
}

impl Fronts {
    pub fn new(
        memory: &mut GuestAddressSpace,
        arena: u64,
        arena_len: u32,
        thunks: HashMap<FrontCall, u64>,
    ) -> Result<Self, String> {
        memory
            .map_zeroed(
                arena,
                u64::from(arena_len),
                adv_cpu::amd64::Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .map_err(|error| format!("surface arena: {error:?}"))?;
        let snapshot = Snapshot {
            width: 640,
            height: 480,
            bgra: vec![0; 640 * 480 * 4],
            frames: 0,
            ..Default::default()
        };
        let store = SurfaceStore::new(640, 480, arena, arena_len, snapshot)?;
        Ok(Self {
            store,
            audio_out: AudioControl::new(false),
            audio_tick_ms: None,
            waves: winmm_wave::Waves::default(),
            xaudio_engines: HashMap::new(),
            xaudio_voice_objs: HashMap::new(),
            xaudio_generation: 1,
            next_handle: 0x1000,
            kmt_adapters: HashSet::new(),
            kmt_devices: HashSet::new(),
            dcs: HashMap::new(),
            fonts: gdi_text::Fonts::default(),
            codepage: 932,
            windows: HashMap::new(),
            top_level_order: Vec::new(),
            window_seq: 0,
            classes: HashMap::new(),
            class_names: HashMap::new(),
            class_display: HashMap::new(),
            cursor_counts: HashMap::new(),
            next_class_atom: 0xc1a5,
            d3d_factories: HashMap::new(),
            d3d_devices: HashMap::new(),
            d3d_surfaces: HashMap::new(),
            d3d_chains: HashMap::new(),
            d3d_textures: HashMap::new(),
            d3d_buffers: HashMap::new(),
            d3d_dummies: HashMap::new(),
            d3d_buf_cursor: 0x0000_7e00_0000_0000,
            desktop: 0,
            activated: 0,
            dibs: HashMap::new(),
            pattern_brushes: HashMap::new(),
            cursors: HashSet::new(),
            cursor_cache: HashMap::new(),
            menus: HashSet::new(),
            accelerators: HashSet::new(),
            presented_window: 0,
            user: UserCore::new(),
            process_dpi_context: None,
            sound_devices: HashMap::new(),
            sound_primaries: HashMap::new(),
            sound_buffers: HashMap::new(),
            notify_objects: HashMap::new(),
            notify_events: HashMap::new(),
            notify_guest: HashMap::new(),
            next_notify_event: 1,
            pending_audio_notices: Vec::new(),
            pending_event_signals: Vec::new(),
            graphs: HashMap::new(),
            sinks: HashMap::new(),
            mf_audio_vols: HashMap::new(),
            dxgi: HashMap::new(),
            #[cfg(feature = "gpu")]
            modern: None,
            #[cfg(feature = "gpu")]
            modern_wait_deadline: None,
            #[cfg(feature = "gpu")]
            modern_host_closed: None,
            #[cfg(feature = "gpu")]
            d3d9_gpu: None,
            #[cfg(feature = "gpu")]
            native_present: false,
            #[cfg(feature = "gpu")]
            presented_native: 0,
            presented: 0,
            thunks,
        })
    }

    // Wine's public user32 wrapper converts DPI_AWARENESS_CONTEXT pseudo-handles
    // into these versioned NtUser values. The synthetic desktop currently reports 96 DPI.
    const DPI_UNAWARE: u32 = (96 << 8) | (1 << 4);
    const DPI_SYSTEM: u32 = Self::DPI_UNAWARE | 1;
    const DPI_MONITOR: u32 = (1 << 4) | 2;
    const DPI_MONITOR_V2: u32 = (2 << 4) | 2;
    const DPI_GDI_SCALED: u32 = Self::DPI_UNAWARE | 0x4000_0000;

    pub fn set_process_dpi(&mut self, context: u32) -> bool {
        let base = context & !0x8000_0000; // optional process-context tag
        if self.process_dpi_context.is_some()
            || !matches!(
                base,
                Self::DPI_UNAWARE
                    | Self::DPI_SYSTEM
                    | Self::DPI_MONITOR
                    | Self::DPI_MONITOR_V2
                    | Self::DPI_GDI_SCALED
            )
        {
            return false;
        }
        self.process_dpi_context = Some(context);
        true
    }

    pub fn process_dpi(&self, process: u64) -> u32 {
        if process == 0 || process == u64::MAX {
            self.process_dpi_context.unwrap_or(Self::DPI_UNAWARE)
        } else {
            Self::DPI_UNAWARE
        }
    }

    pub fn presented(&self) -> u64 {
        self.presented
    }

    #[cfg(feature = "gpu")]
    pub fn set_native_present(&mut self, enabled: bool) {
        self.native_present = enabled;
    }

    pub fn presented_native(&self) -> u64 {
        #[cfg(feature = "gpu")]
        {
            self.presented_native
        }
        #[cfg(not(feature = "gpu"))]
        {
            0
        }
    }

    pub fn readback_primary_bgra(
        &mut self,
        memory: &GuestAddressSpace,
    ) -> Option<(u32, u32, Vec<u8>)> {
        #[cfg(feature = "gpu")]
        if self.presented != 0
            && self.presented_native == self.presented
            && let Some(modern) = self.modern.as_mut()
            && let Ok(Some(frame)) = modern.readback_present()
        {
            return Some(frame);
        }
        self.read_primary_bgra(memory)
    }

    #[cfg(feature = "gpu")]
    pub(super) fn init_d3d9_gpu(&mut self) -> bool {
        if self.d3d9_gpu.is_none() {
            self.d3d9_gpu = adv_device::gpu::Gpu::request(false)
                .ok()
                .map(std::cell::RefCell::new);
        }
        self.d3d9_gpu.is_some()
    }

    #[cfg(feature = "gpu")]
    pub(super) fn is_native_surface(&self, id: u32) -> bool {
        self.store.native_target(id).is_some()
    }

    #[cfg(feature = "gpu")]
    pub(super) fn readback_native_surface(
        store: &SurfaceStore,
        id: u32,
        gpu: &mut adv_device::gpu::Gpu,
    ) -> Result<Vec<u8>, String> {
        let mut rb = store.readback_native(id, gpu)?;
        if let Some(job) = rb.take_completion_job() {
            job();
        }
        rb.poll()
            .ok_or_else(|| "D3D9 native surface readback incomplete".to_string())?
            .map_err(|e| e.to_string())
    }

    #[cfg(test)]
    pub(super) fn surface_pixel(&self, m: &GuestAddressSpace, id: u32, x: u32, y: u32) -> u32 {
        #[cfg(feature = "gpu")]
        if self.is_native_surface(id) {
            let mut gpu = self.d3d9_gpu.as_ref().unwrap().borrow_mut();
            let bytes = Self::readback_native_surface(&self.store, id, &mut gpu).unwrap();
            let w = self.store[id].width as usize;
            let off = (y as usize * w + x as usize) * 4;
            return u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
        }
        read_i32(m, self.store[id].row(x, y)).unwrap() as u32
    }

    #[cfg(feature = "gpu")]
    pub(super) fn argb_to_f64_rgba(argb: u32) -> [f64; 4] {
        [
            f64::from((argb >> 16) & 0xff) / 255.0,
            f64::from((argb >> 8) & 0xff) / 255.0,
            f64::from(argb & 0xff) / 255.0,
            f64::from((argb >> 24) & 0xff) / 255.0,
        ]
    }

    fn alloc_d3d9_backbuffer(
        &mut self,
        memory: &mut GuestAddressSpace,
        width: u32,
        height: u32,
        has_depth: bool,
        lockable: bool,
        copy_swap: bool,
    ) -> Result<u32, String> {
        #[cfg(feature = "gpu")]
        if !lockable
            && self.init_d3d9_gpu()
            && let Some(gpu_cell) = self.d3d9_gpu.as_ref()
            && let Ok(gpu) = gpu_cell.try_borrow()
        {
            let res = if copy_swap {
                // D3DSWAPEFFECT_COPY preserves backbuffer pixels across Present,
                // so allocate a persistent GPU render target instead of a Swap ring.
                gpu.target(width, height, has_depth)
                    .map_err(|e| e.to_string())
                    .and_then(|target| self.store.insert_native(target))
            } else {
                self.store.create_native(&gpu, width, height, has_depth)
            };
            if let Ok(id) = res {
                return Ok(id);
            }
        }
        let _ = (has_depth, lockable, copy_swap);
        self.store.create(
            width,
            height,
            false,
            PixelFormat::Bgra32,
            &mut guest_memory(memory),
        )
    }

    pub fn read_primary_bgra(&self, memory: &GuestAddressSpace) -> Option<(u32, u32, Vec<u8>)> {
        // Present can publish a backbuffer distinct from the window's GDI
        // surface. Prefer the store's converted pixels, frozen at Present.
        let frame = &self.store.presenter;
        if self.presented != 0 && frame.frames == self.presented {
            return Some((frame.width, frame.height, frame.bgra.clone()));
        }
        let surface_id = self
            .store
            .base_source()
            .or_else(|| self.store.primary_id())
            .or_else(|| {
                self.windows
                    .values()
                    .find(|w| w.visible)
                    .or_else(|| self.windows.values().next())
                    .map(|w| w.surface)
            })
            .or_else(|| self.d3d_devices.values().find_map(|d| d.backbuffer))?;
        let surface = self.store.get(surface_id)?;
        let (width, height) = (surface.width, surface.height);
        if width == 0 || height == 0 {
            return None;
        }
        #[cfg(feature = "gpu")]
        if self.is_native_surface(surface_id)
            && let Some(gpu_cell) = self.d3d9_gpu.as_ref()
            && let Ok(mut gpu) = gpu_cell.try_borrow_mut()
            && let Ok(pixels) = Self::readback_native_surface(&self.store, surface_id, &mut gpu)
        {
            return Some((width, height, pixels));
        }
        let row_bytes = (width as usize).checked_mul(4)?;
        let total = row_bytes.checked_mul(height as usize)?;
        let mut pixels = vec![0u8; total];
        if !surface.bottom_up && surface.pitch as usize == row_bytes {
            memory.read(surface.pixels, &mut pixels).ok()?;
            return Some((width, height, pixels));
        }
        for y in 0..height {
            let src = surface.row(0, y);
            let dst = (y as usize) * row_bytes;
            if memory.read(src, &mut pixels[dst..dst + row_bytes]).is_err() {
                return None;
            }
        }
        Some((width, height, pixels))
    }

    /// Mount the same stream that owns the DirectSound voices. With no
    /// receiver the guest must keep advancing on virtual playback time.
    pub fn attach_audio(&mut self, tx: &std::sync::mpsc::Sender<adv_device::AudioStream>) -> bool {
        let control = AudioControl::new(true);
        if tx.send(control.stream()).is_err() {
            return false;
        }
        self.audio_out = control;
        true
    }

    pub fn sync_audio(&mut self, memory: &mut GuestAddressSpace, elapsed: std::time::Duration) {
        let ms = elapsed.as_millis() as u64;
        let guest_us = elapsed.as_micros() as u64;
        let has_voices = !self.sound_buffers.is_empty()
            || self.waves.active()
            || !self.xaudio_engines.is_empty();
        if has_voices && self.audio_tick_ms != Some(ms) {
            self.audio_tick_ms = Some(ms);
            self.audio_out.sync_clock(guest_us);
        }
        // Drain mixer position notifications and queue the guest events to
        // signal; the session owns the guest event objects, so it sets them.
        let mut owners: Vec<u32> = Vec::new();
        for source in self.sound_buffers.keys() {
            let owner = (*source >> 32) as u32;
            if !owners.contains(&owner) {
                owners.push(owner);
            }
        }
        for owner in owners {
            for event in self.audio_out.take_events_for_owner(owner) {
                if let adv_device::AudioEvent::Notification {
                    source,
                    generation,
                    event: host_id,
                    crossed_us,
                    stop,
                    ..
                } = event
                {
                    let Some(&guest) = self.notify_guest.get(&host_id) else {
                        continue;
                    };
                    self.pending_audio_notices
                        .push((source, guest, crossed_us, generation, stop));
                }
            }
        }
        let now = self.audio_out.playback_clock().now_us(guest_us);
        let sound_buffers = &self.sound_buffers;
        let pending_event_signals = &mut self.pending_event_signals;
        self.pending_audio_notices
            .retain(|&(source, guest, crossed_us, generation, stop)| {
                let Some(buffer) = sound_buffers
                    .get(&source)
                    .filter(|b| b.generation == generation)
                else {
                    return false;
                };
                if !buffer.notifications.iter().any(|&(_, h)| h == guest) {
                    return false;
                }
                match adv_dx::dsound::core::evaluate_notice(
                    now,
                    crossed_us,
                    stop,
                    &buffer.last_play_us,
                ) {
                    Ok(_) => {
                        pending_event_signals.push(guest);
                        false
                    }
                    Err(_) => true,
                }
            });
        if self.waves.active() {
            self.pump_wave_out(memory, now);
        }
    }

    pub fn take_pending_event_signals(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.pending_event_signals)
    }

    pub fn create_menu(&mut self) -> u64 {
        let handle = self.handle();
        self.menus.insert(handle);
        handle
    }

    pub fn destroy_menu(&mut self, handle: u64) -> u64 {
        u64::from(self.menus.remove(&handle))
    }

    pub fn create_accelerator_table(&mut self) -> u64 {
        let handle = self.handle();
        self.accelerators.insert(handle);
        handle
    }

    pub fn destroy_accelerator_table(&mut self, handle: u64) -> u64 {
        u64::from(self.accelerators.remove(&handle))
    }

    pub fn set_current_tid(&mut self, tid: u32) {
        self.user.set_current_tid(tid);
    }

    pub fn window_thread(&self, hwnd: u64) -> Option<u32> {
        self.windows
            .get(&hwnd)
            .map(|w| w.owner_tid)
            .filter(|&tid| tid != 0)
    }

    // The Win64 front handles positioning itself, so DefWindowProc never
    // receives WM_WINDOWPOSCHANGED to generate WM_SIZE. Report the client
    // extent on first display and on changes, without looping on moves
    // requested by a window's own size handler.
    fn post_window_size(&mut self, hwnd: u64) {
        let Some(window) = self.windows.get_mut(&hwnd) else {
            return;
        };
        if hwnd == self.desktop || window.wndproc == 0 || !window.visible {
            return;
        }
        let (_, _, width, height) = window.client_rect_screen();
        let size = if window.style() & 0x2000_0000 != 0 {
            (1, 0, 0) // SIZE_MINIMIZED
        } else {
            (
                if window.style() & 0x0100_0000 != 0 {
                    2
                } else {
                    0
                },
                width,
                height,
            )
        };
        let (kind, w, h) = size;
        let packed = u32::from(w as u16) | (h << 16);
        if window.last_size != Some(size)
            && self
                .user
                .post_message(window.owner_tid, hwnd, 0x0005, kind, packed.into())
        {
            window.last_size = Some(size);
        }
    }

    fn post_activation_messages(&mut self, hwnd: u64) {
        if hwnd == 0 || hwnd == self.desktop {
            return;
        }
        let Some(tid) = self.windows.get(&hwnd).map(|w| w.owner_tid) else {
            return;
        };
        let tid = if tid != 0 {
            tid
        } else {
            self.user.current_tid()
        };
        if self.activated == hwnd {
            return;
        }
        self.activated = hwnd;
        self.user.set_focus(hwnd);
        self.user.post_message(tid, hwnd, 0x001c, 1, 0);
        self.user.post_message(tid, hwnd, 0x0006, 1, 0);
        self.user.post_message(tid, hwnd, 0x0007, 0, 0);
    }

    pub fn set_foreground_window(&mut self, hwnd: u64) -> u64 {
        if !self.has_window(hwnd) {
            return 0;
        }
        if hwnd != self.desktop {
            self.user.set_focus(hwnd);
            self.post_activation_messages(hwnd);
        }
        1
    }

    pub fn set_focus(&mut self, hwnd: u64) -> u64 {
        if hwnd != 0 && !self.has_window(hwnd) {
            return 0;
        }
        self.user.set_focus(hwnd)
    }

    pub fn focus_window(&self) -> u64 {
        let focus = self.user.focus_window();
        if focus != 0 && self.has_window(focus) {
            focus
        } else {
            0
        }
    }

    pub fn set_capture(&mut self, hwnd: u64) -> u64 {
        if hwnd != 0 && !self.has_window(hwnd) {
            return 0;
        }
        self.user.set_capture(hwnd)
    }

    pub fn capture_window(&self) -> u64 {
        let capture = self.user.capture_window();
        if capture != 0 && self.has_window(capture) {
            capture
        } else {
            0
        }
    }

    pub fn release_capture(&mut self) -> u64 {
        u64::from(self.user.release_capture())
    }

    pub fn keyboard_state(&self) -> &[u8; 256] {
        self.user.keyboard_state()
    }

    pub fn set_cursor_pos(&mut self, x: i32, y: i32) -> u64 {
        self.user.set_cursor_pos(x, y);
        1
    }

    pub fn show_cursor(&mut self, show: bool) -> u64 {
        let count = self
            .cursor_counts
            .entry(self.user.current_tid())
            .or_default();
        *count = count.saturating_add(if show { 1 } else { -1 });
        u64::from(*count as u32)
    }

    pub fn get_cursor_info(
        &self,
        memory: &mut GuestAddressSpace,
        info_ptr: u64,
    ) -> Result<u64, String> {
        if info_ptr == 0 {
            return Ok(0);
        }
        let mut cb_buf = [0u8; 4];
        memory
            .read(info_ptr, &mut cb_buf)
            .map_err(|error| format!("{error:?}"))?;
        let cb = u32::from_le_bytes(cb_buf);
        if cb < 24 {
            return Ok(0);
        }
        let cursor = self.user.cursor();
        let mut out = [0u8; 24];
        out[0..4].copy_from_slice(&cb.to_le_bytes());
        let visible = self
            .cursor_counts
            .get(&self.user.current_tid())
            .is_none_or(|&n| n >= 0);
        out[4..8].copy_from_slice(&u32::from(visible).to_le_bytes());
        out[8..16].copy_from_slice(&0x10001u64.to_le_bytes());
        out[16..20].copy_from_slice(&cursor[0].to_le_bytes());
        out[20..24].copy_from_slice(&cursor[1].to_le_bytes());
        memory
            .write(info_ptr, &out)
            .map_err(|error| format!("{error:?}"))?;
        Ok(1)
    }

    pub fn active_window(&self) -> u64 {
        if self.activated != 0
            && self
                .windows
                .get(&self.activated)
                .is_some_and(|w| w.visible && w.parent == 0)
        {
            return self.activated;
        }
        if let Some(&dlg) = self
            .top_level_order
            .iter()
            .rev()
            .find(|&&h| self.is_dialog_window(h))
        {
            return dlg;
        }
        if self.presented_window != 0 && self.windows.contains_key(&self.presented_window) {
            return self.presented_window;
        }
        self.input_window()
    }

    /// Frame dimensions actually delivered to the host canvas by `read_primary_bgra`.
    /// With the `gpu` feature enabled, `SurfaceStore::publish_software` updates
    /// `base_source()` without touching the CPU `presenter` (which remains at the
    /// initial 640x480), so we must query the same source as `read_primary_bgra`.
    fn presented_frame_size(&self) -> Option<[u32; 2]> {
        let frame = &self.store.presenter;
        if self.presented != 0
            && frame.frames == self.presented
            && frame.width != 0
            && frame.height != 0
        {
            return Some([frame.width, frame.height]);
        }
        if let Some(surface) = self
            .store
            .base_source()
            .or_else(|| self.store.primary_id())
            .and_then(|id| self.store.get(id))
            && surface.width != 0
            && surface.height != 0
        {
            return Some([surface.width, surface.height]);
        }
        (frame.width != 0 && frame.height != 0).then_some([frame.width, frame.height])
    }

    fn input_target(&self) -> Option<InputTarget> {
        let hwnd = self.input_window();
        let w = self.windows.get(&hwnd)?;
        let (cx, cy, cw, ch) = w.client_rect_screen();
        let scale_from = (hwnd == self.presented_window)
            .then(|| self.presented_frame_size())
            .flatten();
        Some(InputTarget {
            hwnd,
            tid: w.owner_tid,
            origin: [cx, cy],
            window_size: [cw, ch],
            scale_from,
        })
    }

    pub fn release_host_input(&mut self) {
        let target = self.input_target();
        let windows = &self.windows;
        self.user
            .release_host_input(target, |hwnd| windows.get(&hwnd).map_or(0, |w| w.owner_tid));
    }

    fn input_window(&self) -> u64 {
        let capture = self.user.capture_window();
        if capture != 0 && self.windows.contains_key(&capture) {
            return capture;
        }
        if self.presented_window != 0 && self.windows.contains_key(&self.presented_window) {
            return self.presented_window;
        }
        self.windows
            .iter()
            .filter(|(h, w)| **h != self.desktop && w.parent == 0)
            .max_by_key(|(h, w)| (w.visible, w.wndproc != 0, **h))
            .map_or(0, |(&h, _)| h)
    }

    pub fn inject_host_input(&mut self, message: u32, wparam: u32, lparam: u32) {
        let target = self.input_target();
        let windows = &self.windows;
        self.user
            .inject_host_input(target, message, wparam, lparam, |hwnd| {
                windows.get(&hwnd).map_or(0, |w| w.owner_tid)
            });
        if input_trace_enabled() && matches!(message, 0x201..=0x209 | 0x100 | 0x101) {
            let raw_x = lparam as i16 as i32;
            let raw_y = (lparam >> 16) as i16 as i32;
            let cursor = self.user.cursor();
            let msg_pos = self.user.message_pos();
            eprintln!(
                "[win64-input] inject msg={message:#x} wp={wparam:#x} host=({raw_x},{raw_y}) cursor=({},{}) msg_pos=({},{}) target={target:?} raw_devs={}",
                cursor[0],
                cursor[1],
                msg_pos[0],
                msg_pos[1],
                self.user.raw_devices().len()
            );
        }
    }

    pub fn create_bitmap(
        &mut self,
        memory: &mut GuestAddressSpace,
        width: u32,
        height: u32,
    ) -> Result<u64, String> {
        let surface = self.store.create(
            width.max(1),
            height.max(1),
            false,
            PixelFormat::Bgra32,
            &mut guest_memory(memory),
        )?;
        let handle = self.handle();
        self.dibs.insert(handle, surface);
        Ok(handle)
    }

    pub fn write_bitmap_object(
        &self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        count: u32,
        buffer: u64,
    ) -> Result<u64, String> {
        if buffer == 0 || count < 32 {
            return Ok(32);
        }
        let (width, height, pitch, bits) = if let Some(&surface) = self.dibs.get(&handle) {
            let entry = &self.store[surface];
            (
                entry.width as i32,
                entry.height as i32,
                entry.pitch as i32,
                entry.pixels,
            )
        } else {
            (64, 64, 256, 0)
        };
        memory
            .write(buffer, &0i32.to_le_bytes())
            .map_err(|error| format!("{error:?}"))?;
        memory
            .write(buffer + 4, &width.to_le_bytes())
            .map_err(|error| format!("{error:?}"))?;
        memory
            .write(buffer + 8, &height.to_le_bytes())
            .map_err(|error| format!("{error:?}"))?;
        memory
            .write(buffer + 12, &pitch.to_le_bytes())
            .map_err(|error| format!("{error:?}"))?;
        memory
            .write(buffer + 16, &1u16.to_le_bytes())
            .map_err(|error| format!("{error:?}"))?;
        memory
            .write(buffer + 18, &32u16.to_le_bytes())
            .map_err(|error| format!("{error:?}"))?;
        write_u64(memory, buffer + 24, bits)?;
        Ok(32)
    }

    pub fn create_cursor(&mut self) -> u64 {
        let handle = self.handle();
        self.cursors.insert(handle);
        handle
    }

    pub fn find_cursor(&self, key: u64) -> u64 {
        self.cursor_cache.get(&key).copied().unwrap_or(0)
    }

    pub fn set_cursor_data(
        &mut self,
        memory: &GuestAddressSpace,
        handle: u64,
        desc: u64,
    ) -> Result<u64, String> {
        if !self.cursors.contains(&handle) {
            return Ok(0);
        }
        if desc != 0 {
            let rsrc = read_u64(memory, desc + 40)?;
            if rsrc != 0 {
                self.cursor_cache.insert(rsrc, handle);
            }
        }
        Ok(1)
    }

    pub fn destroy_cursor(&mut self, handle: u64) -> u64 {
        u64::from(self.cursors.remove(&handle))
    }

    pub fn desktop_window(&mut self, memory: &mut GuestAddressSpace) -> Result<u64, String> {
        if self.desktop != 0 {
            return Ok(self.desktop);
        }
        let hwnd = self.create_window(
            memory,
            &[0, 0, 0, 0, 0, 0, DESKTOP.0.into(), DESKTOP.1.into()],
        )?;
        self.desktop = hwnd;
        Ok(hwnd)
    }

    pub fn write_screen_rect(
        &self,
        memory: &mut GuestAddressSpace,
        rect: u64,
    ) -> Result<u64, String> {
        if rect != 0 {
            memory
                .write(rect, &0i32.to_le_bytes())
                .map_err(|error| format!("{error:?}"))?;
            memory
                .write(rect + 4, &0i32.to_le_bytes())
                .map_err(|error| format!("{error:?}"))?;
            memory
                .write(rect + 8, &DESKTOP.0.to_le_bytes())
                .map_err(|error| format!("{error:?}"))?;
            memory
                .write(rect + 12, &DESKTOP.1.to_le_bytes())
                .map_err(|error| format!("{error:?}"))?;
        }
        Ok(1)
    }

    pub fn system_metric(&self, index: u32) -> u64 {
        let w = u64::from(DESKTOP.0);
        let h = u64::from(DESKTOP.1);
        match index {
            // SM_CXSCREEN / SM_CXFULLSCREEN / SM_CXVIRTUALSCREEN
            0 | 16 | 78 => w,
            // SM_CYSCREEN / SM_CYFULLSCREEN / SM_CYVIRTUALSCREEN
            1 | 17 | 79 => h,
            // SM_CXVSCROLL / SM_CYHSCROLL / SM_CYVTHUMB / SM_CXHTHUMB / SM_CYVSCROLL / SM_CXHSCROLL
            2 | 3 | 9 | 10 | 20 | 21 => 16,
            // SM_CYCAPTION
            4 => 19,
            // SM_CXBORDER / SM_CYBORDER / SM_CXFOCUSBORDER / SM_CYFOCUSBORDER
            5 | 6 | 83 | 84 => 1,
            // SM_CXFIXEDFRAME / SM_CYFIXEDFRAME
            7 | 8 => 3,
            // SM_CXICON / SM_CYICON / SM_CXCURSOR / SM_CYCURSOR
            11..=14 => 32,
            // SM_CYMENU
            15 => 19,
            // SM_MOUSEPRESENT / SM_MOUSEWHEELPRESENT / SM_CMONITORS / SM_SAMEDISPLAYFORMAT
            19 | 75 | 80 | 81 => 1,
            // SM_SWAPBUTTON (must be 0; returning 1 swaps left/right buttons)
            23 => 0,
            // SM_CXMIN / SM_CXMINTRACK
            28 | 34 => 112,
            // SM_CYMIN / SM_CYMINTRACK
            29 | 35 => 27,
            // SM_CXSIZE / SM_CYSIZE / SM_CXMENUSIZE / SM_CYMENUSIZE
            30 | 31 | 54 | 55 => 18,
            // SM_CXFRAME / SM_CYFRAME / SM_CXDOUBLECLK / SM_CYDOUBLECLK / SM_CXDRAG / SM_CYDRAG
            32 | 33 | 36 | 37 | 68 | 69 => 4,
            // SM_CXICONSPACING / SM_CYICONSPACING
            38 | 39 => 75,
            // SM_CMOUSEBUTTONS
            43 => 3,
            // SM_CXEDGE / SM_CYEDGE
            45 | 46 => 2,
            // SM_CXMINSPACING / SM_CYMINSPACING
            47 => 160,
            48 => 24,
            // SM_CXSMICON / SM_CYSMICON / SM_CYSMCAPTION
            49..=51 => 16,
            // SM_CXSMSIZE / SM_CYSMSIZE
            52 | 53 => 15,
            // SM_CXMAXTRACK / SM_CYMAXTRACK
            59 => w + 12,
            60 => h + 12,
            // SM_CXMAXIMIZED / SM_CYMAXIMIZED
            61 => w + 8,
            62 => h + 8,
            // SM_CXMENUCHECK / SM_CYMENUCHECK
            71 | 72 => 13,
            // SM_XVIRTUALSCREEN / SM_YVIRTUALSCREEN / SM_CXPADDEDBORDER
            76 | 77 | 92 => 0,
            _ => 0,
        }
    }

    pub fn get_monitor_info(
        &self,
        memory: &mut GuestAddressSpace,
        info_ptr: u64,
    ) -> Result<u64, String> {
        if info_ptr == 0 {
            return Ok(0);
        }
        let mut cb_bytes = [0u8; 4];
        memory
            .read(info_ptr, &mut cb_bytes)
            .map_err(|error| format!("{error:?}"))?;
        let cb = u32::from_le_bytes(cb_bytes);
        if cb < 40 {
            return Ok(0);
        }
        let w = DESKTOP.0 as i32;
        let h = DESKTOP.1 as i32;
        let mut body = [0u8; 36];
        // rcMonitor (offset 4) and rcWork (offset 20)
        for off in [0usize, 16usize] {
            body[off + 8..off + 12].copy_from_slice(&w.to_le_bytes());
            body[off + 12..off + 16].copy_from_slice(&h.to_le_bytes());
        }
        // dwFlags = MONITORINFOF_PRIMARY (1)
        body[32..36].copy_from_slice(&1u32.to_le_bytes());
        memory
            .write(info_ptr + 4, &body)
            .map_err(|error| format!("{error:?}"))?;
        if cb >= 104 {
            let mut dev = [0u8; 64];
            for (i, unit) in r"\\.\DISPLAY1".encode_utf16().enumerate() {
                dev[i * 2..i * 2 + 2].copy_from_slice(&unit.to_le_bytes());
            }
            memory
                .write(info_ptr + 40, &dev)
                .map_err(|error| format!("{error:?}"))?;
        } else if cb >= 72 {
            let mut dev = [0u8; 32];
            let name = br"\\.\DISPLAY1";
            dev[..name.len()].copy_from_slice(name);
            memory
                .write(info_ptr + 40, &dev)
                .map_err(|error| format!("{error:?}"))?;
        }
        Ok(1)
    }

    pub fn adjust_window_rect(
        &self,
        memory: &mut GuestAddressSpace,
        rect_ptr: u64,
        params_ptr: u64,
    ) -> Result<u64, String> {
        if rect_ptr == 0 || params_ptr == 0 {
            return Ok(0);
        }
        let mut pbuf = [0u8; 16];
        memory
            .read(params_ptr, &mut pbuf)
            .map_err(|error| format!("{error:?}"))?;
        let style = u32::from_le_bytes(pbuf[0..4].try_into().unwrap());
        let ex_style = u32::from_le_bytes(pbuf[4..8].try_into().unwrap());
        let has_menu = u32::from_le_bytes(pbuf[8..12].try_into().unwrap()) != 0;
        let (l, t, r, b) = window_frame_insets(style, ex_style, has_menu);

        let mut rbuf = [0u8; 16];
        memory
            .read(rect_ptr, &mut rbuf)
            .map_err(|error| format!("{error:?}"))?;
        let left = i32::from_le_bytes(rbuf[0..4].try_into().unwrap()).saturating_sub(l);
        let top = i32::from_le_bytes(rbuf[4..8].try_into().unwrap()).saturating_sub(t);
        let right = i32::from_le_bytes(rbuf[8..12].try_into().unwrap()).saturating_add(r);
        let bottom = i32::from_le_bytes(rbuf[12..16].try_into().unwrap()).saturating_add(b);
        rbuf[0..4].copy_from_slice(&left.to_le_bytes());
        rbuf[4..8].copy_from_slice(&top.to_le_bytes());
        rbuf[8..12].copy_from_slice(&right.to_le_bytes());
        rbuf[12..16].copy_from_slice(&bottom.to_le_bytes());
        memory
            .write(rect_ptr, &rbuf)
            .map_err(|error| format!("{error:?}"))?;
        Ok(1)
    }

    pub(super) fn kmt(
        &mut self,
        m: &mut GuestAddressSpace,
        name: &str,
        desc: u64,
    ) -> Result<u64, String> {
        const INVALID: u64 = 0xc000_000d;
        if desc == 0 {
            return Ok(INVALID);
        }
        let (offset, size) = match name {
            "OpenDisplay" => (64, 16),
            "NtGdiDdDDIOpenAdapterFromLuid" => {
                if Self::raw_read_u32(m, desc)? != 1 || Self::raw_read_u32(m, desc + 4)? != 0 {
                    return Ok(INVALID);
                }
                (8, 4)
            }
            "NtGdiDdDDICreateDevice" => {
                if !self.kmt_adapters.contains(&Self::raw_read_u32(m, desc)?) {
                    return Ok(INVALID);
                }
                (12, 4)
            }
            "NtGdiDdDDICloseAdapter" | "NtGdiDdDDIDestroyDevice" => {
                let handles = if name == "NtGdiDdDDICloseAdapter" {
                    &mut self.kmt_adapters
                } else {
                    &mut self.kmt_devices
                };
                return Ok(if handles.remove(&Self::raw_read_u32(m, desc)?) {
                    0
                } else {
                    INVALID
                });
            }
            _ => return Ok(INVALID),
        };
        let mut out = [0; 16];
        let handle = self.handle() as u32;
        out[..4].copy_from_slice(&handle.to_le_bytes());
        // D3DKMT_HANDLE, LUID and source ID are all ULONG-aligned on Win64.
        out[4..8].copy_from_slice(&1u32.to_le_bytes());
        if desc
            .checked_add(offset)
            .is_none_or(|addr| m.write(addr, &out[..size]).is_err())
        {
            return Ok(0xc000_0005);
        }
        if name == "NtGdiDdDDICreateDevice" {
            self.kmt_devices.insert(handle);
        } else {
            self.kmt_adapters.insert(handle);
        }
        Ok(0)
    }

    fn handle(&mut self) -> u64 {
        let handle = self.next_handle;
        self.next_handle += 4;
        handle
    }

    fn page_handle(&mut self) -> u64 {
        let handle = (self.next_handle + PAGE - 1) & !(PAGE - 1);
        self.next_handle = handle + PAGE;
        handle
    }

    fn thunk(&self, call: FrontCall) -> u64 {
        self.thunks
            .get(&call)
            .copied()
            .or_else(|| self.thunks.get(&FrontCall::ReturnZero).copied())
            .unwrap_or(0)
    }

    pub fn dispatch(
        &mut self,
        call: FrontCall,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u64, String> {
        match call {
            FrontCall::GdiCreateCompatibleDc => self.create_dc(memory, 0),
            FrontCall::GdiGetDeviceCaps => Ok(if self.dcs.contains_key(&args[0]) {
                match args[1] as i32 {
                    8 | 118 => DESKTOP.0.into(),
                    10 | 117 => DESKTOP.1.into(),
                    12 => 32,
                    14 => 1,
                    88 | 90 => 96,
                    116 => 60, // VREFRESH, as in EnumDisplaySettings
                    _ => 1,
                }
            } else {
                0
            }),
            FrontCall::GdiCreateDibSection => self.create_dib(memory, args),
            FrontCall::GdiBitBlt => self.bit_blt(memory, args),
            FrontCall::GdiPatBlt => self.pat_blt(memory, args),
            FrontCall::GdiFillRect => self.fill_rect(memory, args),
            FrontCall::GdiGetStockObject => {
                let index = args[0] as u32;
                if let Some(handle) = gdi_text::stock_handle(index) {
                    return Ok(handle);
                }
                // The other stock object families still use their legacy
                // placeholder; they are not recognized as solid brushes.
                Ok(stock_brush(index).unwrap_or(if (6..=19).contains(&index) { 0x200 } else { 0 }))
            }
            FrontCall::GdiGetGlyphOutlineA
            | FrontCall::GdiGetGlyphOutlineW
            | FrontCall::GdiGetTextMetricsA
            | FrontCall::GdiGetTextMetricsW
            | FrontCall::GdiGetTextExtentPoint32W
            | FrontCall::GdiTextOutW
            | FrontCall::GdiSetTextColor
            | FrontCall::GdiSetBkColor
            | FrontCall::GdiSetBkMode
            | FrontCall::GdiAddFontMemResourceEx
            | FrontCall::GdiRemoveFontMemResourceEx => Ok(self.font_call(call, memory, args)),
            FrontCall::GdiSelectObject => {
                if self.fonts.handles.contains_key(&args[1]) {
                    return Ok(self.select_font(args[0], args[1]));
                }
                if stock_color(args[1]).is_some() || self.pattern_brushes.contains_key(&args[1]) {
                    Ok(self
                        .dcs
                        .get_mut(&args[0])
                        .map_or(0, |dc| std::mem::replace(&mut dc.selected_brush, args[1])))
                } else {
                    Ok(self.select_bitmap(args[0], args[1]))
                }
            }
            FrontCall::GdiDeleteObject => Ok(self.delete_gdi_object(args[0])),
            FrontCall::GdiCreatePatternBrush => self.create_pattern_brush(memory, args[0]),
            FrontCall::UserRegisterClass => self.register_class(memory, args[0], true),
            FrontCall::UserRegisterClassA => self.register_class(memory, args[0], false),
            FrontCall::UserCreateWindowA => self.create_window_encoded(memory, args, false),
            FrontCall::UserCreateWindow => self.create_window(memory, args),
            FrontCall::UserShowWindow => {
                let Some(window) = self.windows.get_mut(&args[0]) else {
                    return Ok(0);
                };
                let was_visible = window.visible;
                let cmd = args[1] as i32;
                let now_visible = cmd != 0;
                let activate = now_visible && !matches!(cmd, 4 | 8);
                window.visible = now_visible;
                let style = window.longs.entry(-16).or_insert(0);
                if now_visible {
                    *style |= 0x1000_0000;
                } else {
                    *style &= !0x1000_0000;
                }
                if now_visible && !was_visible {
                    window.paint_pending = true;
                }
                // WS_VISIBLE can be set by a style change or a nonactivating
                // show. Neither means that the window received WM_ACTIVATE.
                if activate && window.style() & 0x4000_0000 == 0 {
                    self.post_activation_messages(args[0]);
                } else if !now_visible && self.activated == args[0] {
                    self.activated = 0;
                }
                self.post_window_size(args[0]);
                Ok(u64::from(was_visible))
            }
            FrontCall::UserGetDc => self.get_window_dc(memory, args[0]),
            FrontCall::UserGetDesktopWindow => self.desktop_window(memory),
            FrontCall::UserBeginPaint => self.begin_paint(memory, args[0], args[1]),
            FrontCall::UserReleaseDc => Ok(self.release_window_dc(args[0], args[1])),
            FrontCall::UserEndPaint => self.end_paint(memory, args[0], args[1]),
            FrontCall::UserDefWindowProc => Ok(self.def_window_proc_full(
                memory,
                args[0],
                args[1] as u32,
                args[2],
                args[3],
                true,
            )),
            FrontCall::UserDefWindowProcA => Ok(self.def_window_proc_full(
                memory,
                args[0],
                args[1] as u32,
                args[2],
                args[3],
                false,
            )),
            FrontCall::UserDispatchMessage => Ok(0),
            FrontCall::UserGetMessage | FrontCall::UserPeekMessage => {
                let get = call == FrontCall::UserGetMessage;
                let remove = get || args[4] & 1 != 0;
                let caller_tid = self.user.current_tid();
                let message = self.user.dequeue_message_with(
                    caller_tid,
                    args[1],
                    args[2] as u32,
                    args[3] as u32,
                    remove,
                    |m| write_msg64(m, memory, args[0]),
                )?;
                let Some(message) = message else {
                    if get {
                        // No host wake source is attached to this front yet: don't invent WM_QUIT.
                        return Err(
                            "Win64 GetMessage: blocking on the host event pump is not supported"
                                .into(),
                        );
                    }
                    return Ok(0);
                };
                Ok(u64::from(!get || message.id != WM_QUIT))
            }
            FrontCall::UserPostMessage => {
                if args[0] != 0 && !self.windows.contains_key(&args[0]) {
                    return Ok(0);
                }
                let tid = if args[0] != 0 {
                    self.windows.get(&args[0]).map_or(0, |w| w.owner_tid)
                } else {
                    self.user.current_tid()
                };
                Ok(u64::from(self.user.post_message(
                    tid,
                    args[0],
                    args[1] as u32,
                    args[2],
                    args[3],
                )))
            }
            FrontCall::UserSendMessage
            | FrontCall::UserSendMessageA
            | FrontCall::UserCallWindowProc => Ok(0),
            FrontCall::UserDestroyWindow => Ok(self.destroy_window(args[0])),
            FrontCall::UserPostQuitMessage => {
                self.post_quit_message(args[0]);
                Ok(0)
            }
            FrontCall::UserGetWindowRect => self.get_window_rect(memory, args[0], args[1]),
            FrontCall::UserGetClientRect => self.get_client_rect(memory, args[0], args[1]),
            FrontCall::UserSetWindowPos => self.set_window_pos(
                memory,
                args[0],
                args[2] as i32,
                args[3] as i32,
                args[4] as i32,
                args[5] as i32,
                args[6] as u32,
            ),
            FrontCall::UserMoveWindow => self.set_window_pos(
                memory,
                args[0],
                args[1] as i32,
                args[2] as i32,
                args[3] as i32,
                args[4] as i32,
                0,
            ),
            FrontCall::UserGetAsyncKeyState | FrontCall::UserGetKeyState => {
                let is_async = call == FrontCall::UserGetAsyncKeyState;
                let vk = args[0] as usize;
                let val = self.user.key_state(vk, is_async);
                if input_trace_enabled() && matches!(vk, 1 | 2) {
                    use std::sync::atomic::{AtomicU64, Ordering};
                    static LAST: [AtomicU64; 4] = [
                        AtomicU64::new(u64::MAX),
                        AtomicU64::new(u64::MAX),
                        AtomicU64::new(u64::MAX),
                        AtomicU64::new(u64::MAX),
                    ];
                    let idx = (usize::from(is_async) << 1) | (vk - 1);
                    let prev = LAST[idx].swap(val, Ordering::Relaxed);
                    if prev != val {
                        eprintln!(
                            "[win64-input] {} vk={vk} -> {val:#x}",
                            if is_async {
                                "get_async_key_state"
                            } else {
                                "get_key_state"
                            }
                        );
                    }
                }
                Ok(val)
            }
            FrontCall::UserGetCursorPos => {
                let cursor = self.user.cursor();
                if input_trace_enabled() {
                    use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
                    static CALLS: AtomicU64 = AtomicU64::new(0);
                    static LAST_XY: AtomicI64 = AtomicI64::new(i64::MIN);
                    let n = CALLS.fetch_add(1, Ordering::Relaxed);
                    let packed = (i64::from(cursor[0]) << 32) | (cursor[1] as u32 as i64);
                    let prev = LAST_XY.load(Ordering::Relaxed);
                    let dx = cursor[0]
                        .saturating_sub((prev >> 32) as i32)
                        .saturating_abs();
                    let dy = cursor[1].saturating_sub(prev as i32).saturating_abs();
                    if n < 5 || prev == i64::MIN || dx > 24 || dy > 24 {
                        LAST_XY.store(packed, Ordering::Relaxed);
                        eprintln!(
                            "[win64-input] get_cursor_pos #{n} -> ({},{})",
                            cursor[0], cursor[1]
                        );
                    }
                }
                let mut point = [0u8; 8];
                point[..4].copy_from_slice(&cursor[0].to_le_bytes());
                point[4..].copy_from_slice(&cursor[1].to_le_bytes());
                Ok(u64::from(
                    args[0] != 0 && memory.write(args[0], &point).is_ok(),
                ))
            }
            FrontCall::UserGetMessagePos => Ok(u64::from(pack_point(self.user.message_pos()))),
            FrontCall::UserClientToScreen | FrontCall::UserScreenToClient => self.client_to_screen(
                memory,
                args[0],
                args[1],
                call == FrontCall::UserClientToScreen,
            ),
            FrontCall::UserMessageBoxA | FrontCall::UserMessageBoxW => {
                if input_trace_enabled() {
                    let wide = call == FrontCall::UserMessageBoxW;
                    let text =
                        super::wine::message_string(memory, args[1], wide).unwrap_or_default();
                    let caption =
                        super::wine::message_string(memory, args[2], wide).unwrap_or_default();
                    eprintln!(
                        "[win64-input] {} hwnd={:#x} flags={:#x} caption={caption:?} text={text:?}",
                        if wide {
                            "message_box_w"
                        } else {
                            "message_box_a"
                        },
                        args[0],
                        args[3]
                    );
                }
                Ok(1)
            }
            FrontCall::UserGetKeyboardState => {
                if args[0] != 0 {
                    memory
                        .write(args[0], self.user.keyboard_state())
                        .map_err(|error| format!("{error:?}"))?;
                }
                Ok(1)
            }
            FrontCall::UserRegisterRawInputDevices => {
                self.register_raw_input_devices(memory, args[0], args[1] as u32, args[2] as u32)
            }
            FrontCall::UserGetRawInputData => self.get_raw_input_data(
                memory,
                args[0],
                args[1] as u32,
                args[2],
                args[3],
                args[4] as u32,
            ),
            FrontCall::UserGetRawInputBuffer => {
                self.get_raw_input_buffer(memory, args[0], args[1], args[2] as u32)
            }
            FrontCall::UserGetRawInputDeviceInfo => {
                self.get_raw_input_device_info(memory, args[0], args[1] as u32, args[2], args[3])
            }
            FrontCall::UserGetRawInputDeviceList => {
                self.get_raw_input_device_list(memory, args[0], args[1], args[2] as u32)
            }
            FrontCall::UserGetRegisteredRawInputDevices => {
                self.get_registered_raw_input_devices(memory, args[0], args[1], args[2] as u32)
            }
            // The cooperative scheduler has no host wake source for a pure
            // handle wait yet; reporting the queue signaled lets the caller's
            // PeekMessage loop drain posted input, as with a zero-handle wait.
            FrontCall::UserMsgWaitForMultipleObjectsEx => Ok(args[0]),
            FrontCall::DdCreate => self.factory(memory, args[1], DD_VTBL),
            FrontCall::D3dCreate9 => {
                if !matches!(args[0] as u32 & !0x8000_0000, 31 | 32) {
                    return Ok(0);
                }
                let factory = self.create_object(memory, 0xd3d9, D3D_VTBL)?;
                self.d3d_factories.insert(factory, 1);
                Ok(factory)
            }
            FrontCall::D3dCreate9Ex => {
                if args[1] == 0 {
                    return Ok(D3DERR_INVALIDCALL);
                }
                write_u64(memory, args[1], 0)?;
                if !matches!(args[0] as u32 & !0x8000_0000, 31 | 32) {
                    return Ok(D3DERR_NOTAVAILABLE);
                }
                let factory = self.create_object(memory, 0xd3d9, D3D9EX_VTBL)?;
                self.d3d_factories.insert(factory, 1);
                write_u64(memory, args[1], factory)?;
                Ok(0)
            }
            FrontCall::D3dAdapterDisplayModeEx => {
                if !self.d3d_factories.contains_key(&args[0]) || args[1] != 0 || args[2] == 0 {
                    return Ok(D3DERR_INVALIDCALL);
                }
                // D3DDISPLAYMODEEX: Size (24), Width, Height, RefreshRate, Format, ScanLineOrdering
                let mut mode = [0u8; 24];
                mode[0..4].copy_from_slice(&24u32.to_le_bytes());
                mode[4..8].copy_from_slice(&self.store.width.to_le_bytes());
                mode[8..12].copy_from_slice(&self.store.height.to_le_bytes());
                mode[12..16].copy_from_slice(&60u32.to_le_bytes());
                mode[16..20].copy_from_slice(&22u32.to_le_bytes()); // D3DFMT_X8R8G8B8
                mode[20..24].copy_from_slice(&1u32.to_le_bytes()); // PROGRESSIVE
                memory
                    .write(args[2], &mode)
                    .map_err(|error| format!("{error:?}"))?;
                if args[3] != 0 {
                    memory
                        .write(args[3], &1u32.to_le_bytes())
                        .map_err(|error| format!("{error:?}"))?;
                }
                Ok(0)
            }
            FrontCall::D3dGetAdapterLuid => {
                if !self.d3d_factories.contains_key(&args[0]) || args[1] != 0 || args[2] == 0 {
                    return Ok(D3DERR_INVALIDCALL);
                }
                let mut luid = [0u8; 8];
                luid[0..4].copy_from_slice(&1u32.to_le_bytes());
                memory
                    .write(args[2], &luid)
                    .map_err(|error| format!("{error:?}"))?;
                Ok(0)
            }
            FrontCall::D3dCreateDeviceEx => {
                let mut forwarded = *args;
                forwarded[6] = args[7];
                self.create_d3d_device(memory, &forwarded)
            }
            FrontCall::D3dQuery
            | FrontCall::D3dAddRef
            | FrontCall::D3dRelease
            | FrontCall::D3dAdapterMonitor
            | FrontCall::D3dAdapterCount
            | FrontCall::D3dAdapterModeCount
            | FrontCall::D3dEnumAdapterModes
            | FrontCall::D3dAdapterDisplayMode
            | FrontCall::D3dGetDeviceCaps => self.d3d_factory_call(call, memory, args),
            FrontCall::D3dCheckDeviceType
            | FrontCall::D3dCheckDeviceFormat
            | FrontCall::D3dCheckDeviceMultiSampleType
            | FrontCall::D3dCheckDepthStencilMatch
            | FrontCall::D3dCheckDeviceFormatConversion => {
                Ok(self.d3d_check_capability(call, memory, args))
            }
            FrontCall::DsCreate => self.create_sound_device(memory, args),
            FrontCall::DsQuery
            | FrontCall::DsAddRef
            | FrontCall::DsRelease
            | FrontCall::DsGetCaps
            | FrontCall::DsSetCooperativeLevel
            | FrontCall::DsGetSpeakerConfig
            | FrontCall::DsSetSpeakerConfig
            | FrontCall::DsCompact => self.sound_device_call(call, memory, args),
            FrontCall::DsDuplicateBuffer => self.duplicate_sound_buffer(memory, args),
            FrontCall::WaveOut(name) => self.wave_out_call(name, memory, args),
            FrontCall::XaCreate => self.xaudio2_create(memory, args),
            FrontCall::XaQuery
            | FrontCall::XaAddRef
            | FrontCall::XaRelease
            | FrontCall::XaCreateSource
            | FrontCall::XaCreateMaster
            | FrontCall::XaStartEngine
            | FrontCall::XaStopEngine
            | FrontCall::XaVoiceQuery
            | FrontCall::XaSetVolume
            | FrontCall::XaDestroyVoice
            | FrontCall::XaVoiceStart
            | FrontCall::XaVoiceStop
            | FrontCall::XaSubmitBuffer
            | FrontCall::XaGetState => self.xaudio2_call(call, memory, args),
            FrontCall::CoInitialize | FrontCall::CoUninitialize => Ok(0),
            FrontCall::CoCreateInstance => self.create_graph(memory, args),
            FrontCall::DdQuery | FrontCall::DdSurfaceQuery => self.query(memory, args),
            FrontCall::DdAddRef | FrontCall::DdSurfaceAddRef => Ok(2),
            FrontCall::DdRelease | FrontCall::DdSurfaceRelease => Ok(1),
            FrontCall::DdSetCooperative => Ok(0),
            FrontCall::DdCreateSurface => self.dd_create_surface(memory, args),
            FrontCall::DdLock => self.dd_lock(memory, args),
            FrontCall::DdUnlock => self.dd_unlock(memory, args),
            FrontCall::DdGetSurfaceDesc => self.dd_get_desc(memory, args),
            FrontCall::DdBlt => self.dd_blt(memory, args),
            FrontCall::D3dCreateDevice => self.create_d3d_device(memory, args),
            FrontCall::DevQuery => {
                let Some(device) = self.d3d_devices.get_mut(&args[0]) else {
                    return Ok(D3DERR_INVALIDCALL);
                };
                if args[1] == 0 || args[2] == 0 {
                    return Ok(0x8000_4003); // E_POINTER
                }
                let mut iid = [0u8; 16];
                memory
                    .read(args[1], &mut iid)
                    .map_err(|e| format!("{e:?}"))?;
                // IID_IUnknown and IID_IDirect3DDevice9, in Windows GUID byte order.
                if iid != [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46]
                    && iid
                        != [
                            0x96, 0x3b, 0x22, 0xd0, 0x7a, 0xbf, 0xfd, 0x43, 0x92, 0xbd, 0xa4, 0x3b,
                            0x0d, 0x82, 0xb9, 0xeb,
                        ]
                {
                    write_u64(memory, args[2], 0)?;
                    return Ok(0x8000_4002); // E_NOINTERFACE
                }
                write_u64(memory, args[2], args[0])?;
                device.refs = device.refs.saturating_add(1);
                Ok(0)
            }
            FrontCall::DevAddRef => Ok(self.d3d_devices.get_mut(&args[0]).map_or(0, |d| {
                d.refs = d.refs.saturating_add(1);
                u64::from(d.refs)
            })),
            FrontCall::DevRelease => Ok(self.release_device(args[0])),
            FrontCall::DevGetDirect3D
            | FrontCall::DevGetDeviceCaps
            | FrontCall::DevGetDisplayMode
            | FrontCall::DevGetCreationParameters => self.dev_metadata(call, memory, args),
            FrontCall::DevCreateAdditionalChain
            | FrontCall::DevGetSwapChain
            | FrontCall::DevCountSwapChains
            | FrontCall::ChainQuery
            | FrontCall::ChainAddRef
            | FrontCall::ChainRelease
            | FrontCall::ChainPresent
            | FrontCall::ChainGetBackBuffer
            | FrontCall::ChainGetDisplayMode
            | FrontCall::ChainGetDevice
            | FrontCall::ChainGetPresentParameters => self.swap_chain_call(call, memory, args),
            FrontCall::DevGetBackBuffer
            | FrontCall::DevCreateUnsupportedTarget
            | FrontCall::DevSetRenderTarget
            | FrontCall::DevGetRenderTarget
            | FrontCall::DevSetDepthStencil
            | FrontCall::DevGetDepthStencil
            | FrontCall::DevCreateOffscreen
            | FrontCall::DevStretchRect
            | FrontCall::DevColorFill
            | FrontCall::DevUpdateSurface
            | FrontCall::DevReadback
            | FrontCall::SurfQuery
            | FrontCall::SurfAddRef
            | FrontCall::SurfRelease
            | FrontCall::SurfGetDevice
            | FrontCall::SurfGetType
            | FrontCall::SurfGetDesc
            | FrontCall::SurfLockRect
            | FrontCall::SurfGetDc
            | FrontCall::SurfReleaseDc
            | FrontCall::SurfUnlockRect => self.d3d_surface_call(call, memory, args),
            FrontCall::DevTestCooperativeLevel => Ok(match self.d3d_devices.get(&args[0]) {
                None => D3DERR_INVALIDCALL,
                Some(d) if d.backbuffer.is_none() => D3DERR_DEVICENOTRESET,
                Some(_) => 0,
            }),
            FrontCall::DevReset => self.dev_reset(memory, args),
            FrontCall::DevSetRenderState
            | FrontCall::DevGetRenderState
            | FrontCall::DevSetScissor
            | FrontCall::DevGetScissor => self.dev_scissor(call, memory, args),
            FrontCall::DevBeginScene | FrontCall::DevEndScene => {
                let Some(device) = self.d3d_devices.get_mut(&args[0]) else {
                    return Ok(D3DERR_INVALIDCALL);
                };
                if device.backbuffer.is_none() {
                    return Ok(D3DERR_DEVICELOST);
                }
                let begin = call == FrontCall::DevBeginScene;
                if device.in_scene == begin {
                    return Ok(D3DERR_INVALIDCALL);
                }
                device.in_scene = begin;
                Ok(0)
            }
            FrontCall::DevClear => self.dev_clear(memory, args),
            FrontCall::DevSetViewport | FrontCall::DevGetViewport => {
                self.dev_viewport(memory, args, call)
            }
            FrontCall::DevCreateTexture
            | FrontCall::DevUpdateTexture
            | FrontCall::DevCreateVertexBuffer
            | FrontCall::DevCreateIndexBuffer
            | FrontCall::DevCreateRenderTarget
            | FrontCall::DevSetTransform
            | FrontCall::DevGetTransform
            | FrontCall::DevSetTexture
            | FrontCall::DevGetTexture
            | FrontCall::DevSetTextureStageState
            | FrontCall::DevGetTextureStageState
            | FrontCall::DevSetSamplerState
            | FrontCall::DevGetSamplerState
            | FrontCall::DevSetFvf
            | FrontCall::DevGetFvf
            | FrontCall::DevSetStreamSource
            | FrontCall::DevGetStreamSource
            | FrontCall::DevSetIndices
            | FrontCall::DevGetIndices
            | FrontCall::DevCreateVertexDeclaration
            | FrontCall::DevSetVertexDeclaration
            | FrontCall::DevGetVertexDeclaration
            | FrontCall::DevCreateVertexShader
            | FrontCall::DevSetVertexShader
            | FrontCall::DevGetVertexShader
            | FrontCall::DevCreatePixelShader
            | FrontCall::DevSetPixelShader
            | FrontCall::DevGetPixelShader
            | FrontCall::DevDrawPrimitive
            | FrontCall::DevDrawIndexedPrimitive
            | FrontCall::DevDrawPrimitiveUp
            | FrontCall::DevDrawIndexedPrimitiveUp
            | FrontCall::TexQuery
            | FrontCall::TexAddRef
            | FrontCall::TexRelease
            | FrontCall::TexGetDevice
            | FrontCall::TexGetType
            | FrontCall::TexGetLevelCount
            | FrontCall::TexGetLevelDesc
            | FrontCall::TexGetSurfaceLevel
            | FrontCall::TexLockRect
            | FrontCall::TexUnlockRect
            | FrontCall::TexAddDirtyRect
            | FrontCall::BufQuery
            | FrontCall::BufAddRef
            | FrontCall::BufRelease
            | FrontCall::BufGetDevice
            | FrontCall::BufGetType
            | FrontCall::BufLock
            | FrontCall::BufUnlock
            | FrontCall::BufGetDesc
            | FrontCall::DummyComQuery
            | FrontCall::DummyComAddRef
            | FrontCall::DummyComRelease
            | FrontCall::DummyComDevice => self.d3d_pipeline_call(call, memory, args),
            FrontCall::NotImplemented => Ok(0x8000_4001),
            FrontCall::DevPresent => self.dev_present(memory, args),
            FrontCall::DsCreateBuffer => self.create_sound_buffer(memory, args),
            FrontCall::DsGetDeviceId => self.get_device_id(memory, args),
            // Enumeration needs guest callbacks, so the session intercepts
            // these thunks before dispatch; this only guards direct calls.
            FrontCall::DsEnumerateA | FrontCall::DsEnumerateW => Ok(0),
            FrontCall::DsBufQuery
            | FrontCall::DsBufAddRef
            | FrontCall::DsBufRelease
            | FrontCall::DsBufLock
            | FrontCall::DsBufUnlock
            | FrontCall::DsBufPlay
            | FrontCall::DsBufCaps
            | FrontCall::DsBufPosition
            | FrontCall::DsBufFormat
            | FrontCall::DsBufSetFormat
            | FrontCall::DsBufStatus
            | FrontCall::DsBufSeek
            | FrontCall::DsBufStop
            | FrontCall::DsBufGetVolume
            | FrontCall::DsBufGetPan
            | FrontCall::DsBufGetFrequency
            | FrontCall::DsBufVolume
            | FrontCall::DsBufPan
            | FrontCall::DsBufFrequency => self.sound_buffer_call(call, memory, args),
            FrontCall::DsNotifyQuery
            | FrontCall::DsNotifyAddRef
            | FrontCall::DsNotifyRelease
            | FrontCall::DsNotifySetPositions => self.notify_call(call, memory, args),
            #[cfg(feature = "gpu")]
            FrontCall::Modern(_, _) => unreachable!("D3D11 entries require stack arguments"),
            FrontCall::Dxgi(method) => self.dxgi_call(memory, method, args),
            FrontCall::MfVideo(_)
            | FrontCall::MfGetService
            | FrontCall::MfCreateMediaSession
            | FrontCall::MfSessionGetService
            | FrontCall::MfAudioVol(_)
            | FrontCall::MfRenderer(_)
            | FrontCall::MfCallback(_)
            | FrontCall::Graph(_) => {
                unreachable!("graph methods require the NT session")
            }
            FrontCall::ReturnZero => Ok(0),
        }
    }

    fn create_dc(&mut self, memory: &mut GuestAddressSpace, window: u64) -> Result<u64, String> {
        let (surface, default_bitmap) = if let Some(window) = self.windows.get(&window) {
            (window.surface, None)
        } else {
            let surface = self.store.create(
                64,
                64,
                false,
                PixelFormat::Bgra32,
                &mut guest_memory(memory),
            )?;
            let bitmap = self.handle();
            self.dibs.insert(bitmap, surface);
            (surface, Some(bitmap))
        };
        Ok(self.register_dc(
            surface,
            default_bitmap,
            self.windows.contains_key(&window).then_some(window),
        ))
    }

    fn register_dc(
        &mut self,
        surface: u32,
        default_bitmap: Option<u64>,
        window: Option<u64>,
    ) -> u64 {
        let handle = self.handle();
        self.dcs.insert(
            handle,
            Dc {
                surface,
                default_bitmap,
                selected_bitmap: default_bitmap,
                selected_brush: STOCK_BRUSH_BASE,
                selected_font: gdi_text::SYSTEM_FONT,
                text_color: 0,
                background_color: 0xffffff,
                background_mode: 2,
                window,
            },
        );
        handle
    }

    fn select_bitmap(&mut self, dc: u64, bitmap: u64) -> u64 {
        let Some(current) = self.dcs.get(&dc) else {
            return 0;
        };
        // Keep the existing stock-object path; bitmap selection is separate.
        if bitmap == 0x200 {
            return bitmap;
        }
        let Some(previous) = current.selected_bitmap else {
            return 0; // A window DC cannot select a bitmap.
        };
        let Some(&surface) = self.dibs.get(&bitmap) else {
            return 0;
        };
        if self.dcs.iter().any(|(&other, d)| {
            other != dc && (d.selected_bitmap == Some(bitmap) || d.default_bitmap == Some(bitmap))
        }) {
            return 0;
        }
        let current = self.dcs.get_mut(&dc).unwrap();
        current.surface = surface;
        current.selected_bitmap = Some(bitmap);
        previous
    }

    fn delete_gdi_object(&mut self, handle: u64) -> u64 {
        if self.fonts.handles.contains_key(&handle) {
            if !gdi_text::is_stock(handle) {
                if self.dcs.values().any(|dc| dc.selected_font == handle) {
                    return 0;
                }
                self.fonts.handles.remove(&handle);
                self.fonts.raw_logfonts.remove(&handle);
            }
            return 1;
        }
        if stock_color(handle).is_some() {
            return 1;
        } // stock lifetime is session-wide
        if let Some(surface) = self.pattern_brushes.remove(&handle) {
            for dc in self.dcs.values_mut() {
                if dc.selected_brush == handle {
                    dc.selected_brush = STOCK_BRUSH_BASE;
                }
            }
            return u64::from(self.store.delete(surface));
        }
        // Both window DCs and Direct3D surface DCs borrow pixels; only their
        // owning API may retire the handle. Memory DCs own a default bitmap.
        if self
            .dcs
            .get(&handle)
            .is_some_and(|dc| dc.default_bitmap.is_none())
        {
            return 0;
        }
        if let Some(dc) = self.dcs.remove(&handle) {
            if let Some(bitmap) = dc.default_bitmap
                && let Some(surface) = self.dibs.remove(&bitmap)
            {
                self.store.delete(surface);
            }
            return 1;
        }
        if self
            .dcs
            .values()
            .any(|d| d.selected_bitmap == Some(handle) || d.default_bitmap == Some(handle))
        {
            return 0;
        }
        self.dibs
            .remove(&handle)
            .map_or(0, |id| u64::from(self.store.delete(id)))
    }

    pub fn create_pattern_brush(
        &mut self,
        memory: &mut GuestAddressSpace,
        hbitmap: u64,
    ) -> Result<u64, String> {
        let (width, height, src_surface) = if let Some(&surface) = self.dibs.get(&hbitmap) {
            let entry = &self.store[surface];
            (entry.width.max(1), entry.height.max(1), Some(surface))
        } else {
            (1, 1, None)
        };
        let cloned = self.store.create(
            width,
            height,
            false,
            PixelFormat::Bgra32,
            &mut guest_memory(memory),
        )?;
        if let Some(src) = src_surface {
            let rect = Rect {
                x: 0,
                y: 0,
                w: width,
                h: height,
            };
            self.store
                .copy(src, rect, cloned, rect, &mut guest_memory(memory))?;
        }
        let handle = self.handle();
        self.pattern_brushes.insert(handle, cloned);
        Ok(handle)
    }

    fn tile_pattern(
        &mut self,
        memory: &mut GuestAddressSpace,
        dst: u32,
        pat: u32,
        rect: Rect,
    ) -> Result<(), String> {
        if rect.empty() {
            return Ok(());
        }
        let Some(p) = self.store.get(pat) else {
            return Ok(());
        };
        let (pw, ph) = (p.width.max(1), p.height.max(1));
        let mut y = rect.y;
        let end_y = rect.y + rect.h;
        let end_x = rect.x + rect.w;
        while y < end_y {
            let sy = y % ph;
            let th = (ph - sy).min(end_y - y);
            let mut x = rect.x;
            while x < end_x {
                let sx = x % pw;
                let tw = (pw - sx).min(end_x - x);
                self.store.copy(
                    pat,
                    Rect {
                        x: sx,
                        y: sy,
                        w: tw,
                        h: th,
                    },
                    dst,
                    Rect { x, y, w: tw, h: th },
                    &mut guest_memory(memory),
                )?;
                x += tw;
            }
            y += th;
        }
        Ok(())
    }

    fn create_dib(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u64, String> {
        let export_bmi = bitmap_info(memory, args[1]);
        let info = if export_bmi { args[1] } else { args[3] };
        let width = read_i32(memory, info + 4)?.unsigned_abs().max(1);
        let height = read_i32(memory, info + 8)?.unsigned_abs().max(1);
        let surface = self.store.create(
            width,
            height,
            false,
            PixelFormat::Bgra32,
            &mut guest_memory(memory),
        )?;
        let pixels = self.store[surface].pixels;
        // CreateDIBSection keeps ppvBits in r9. The syscall form needs a ninth argument.
        let bits_out = if export_bmi { args[3] } else { 0 };
        if bits_out != 0 {
            write_u64(memory, bits_out, pixels)?;
        }
        let handle = self.handle();
        self.dibs.insert(handle, surface);
        Ok(handle)
    }

    fn bit_blt(&mut self, memory: &mut GuestAddressSpace, args: &[u64; 8]) -> Result<u64, String> {
        let (Some(dst), Some(src)) = (self.dcs.get(&args[0]), self.dcs.get(&args[5])) else {
            return Ok(0);
        };
        let (dst, src) = (dst.surface, src.surface);
        let (Some(d), Some(s)) = (self.store.get(dst), self.store.get(src)) else {
            return Ok(0);
        };
        // Pairwise clipping preserves the translation between source and destination.
        // The current frontend still implements only the existing ordinary pixel copy.
        let axis = |source: u64, dest: u64, length: u64, sw: u32, dw: u32| {
            let (source, dest, length) = (
                source as i32 as i64,
                dest as i32 as i64,
                length as i32 as i64,
            );
            let start = 0.max(-source).max(-dest);
            let end = length.min(i64::from(sw) - source).min(i64::from(dw) - dest);
            (end > start).then(|| {
                (
                    (source + start) as u32,
                    (dest + start) as u32,
                    (end - start) as u32,
                )
            })
        };
        let Some((sx, dx, w)) = axis(args[6], args[1], args[3], s.width, d.width) else {
            return Ok(1);
        };
        let Some((sy, dy, h)) = axis(args[7], args[2], args[4], s.height, d.height) else {
            return Ok(1);
        };
        self.store.copy(
            src,
            Rect { x: sx, y: sy, w, h },
            dst,
            Rect { x: dx, y: dy, w, h },
            &mut guest_memory(memory),
        )?;
        Ok(1)
    }

    fn pat_blt(&mut self, memory: &mut GuestAddressSpace, args: &[u64; 8]) -> Result<u64, String> {
        let Some(dc) = self.dcs.get(&args[0]) else {
            return Ok(0);
        };
        let surface = dc.surface;
        let selected_brush = dc.selected_brush;
        let Some(bounds) = self.store.get(surface).map(|s| s.rect()) else {
            return Ok(0);
        };
        let (x, y, w, h) = (
            args[1] as i32 as i64,
            args[2] as i32 as i64,
            args[3] as i32 as i64,
            args[4] as i32 as i64,
        );
        let Some(rect) = clip_gdi_rect(bounds, [x, y, x + w, y + h]) else {
            return Ok(0);
        };
        let color = match args[5] as u32 {
            PATCOPY => {
                if let Some(&pat) = self.pattern_brushes.get(&selected_brush) {
                    self.tile_pattern(memory, surface, pat, rect)?;
                    return Ok(1);
                }
                let Some(color) = stock_color(selected_brush) else {
                    return Ok(0);
                };
                color
            }
            BLACKNESS => Some(0xff00_0000),
            WHITENESS => Some(0xffff_ffff),
            _ => return Ok(0), // no substitution for an unimplemented raster operation
        };
        if let Some(color) = color
            && !rect.empty()
        {
            self.store
                .fill_raw(surface, rect, color, &mut guest_memory(memory))?;
        }
        Ok(1)
    }

    fn fill_rect(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u64, String> {
        let Some(dc) = self.dcs.get(&args[0]) else {
            return Ok(0);
        };
        if args[1] == 0 {
            return Ok(0);
        }
        let surface = dc.surface;
        let Some(bounds) = self.store.get(surface).map(|s| s.rect()) else {
            return Ok(0);
        };
        let Some(rect) = clip_gdi_rect(bounds, rect_words(memory, args[1])?.map(i64::from)) else {
            return Ok(0);
        };
        if let Some(&pat) = self.pattern_brushes.get(&args[2]) {
            self.tile_pattern(memory, surface, pat, rect)?;
            return Ok(1);
        }
        let Some(color) = stock_color(args[2]) else {
            return Ok(0);
        };
        if let Some(color) = color
            && !rect.empty()
        {
            self.store
                .fill_raw(surface, rect, color, &mut guest_memory(memory))?;
        }
        Ok(1)
    }

    fn get_window_dc(&mut self, memory: &mut GuestAddressSpace, hwnd: u64) -> Result<u64, String> {
        let hwnd = if hwnd == 0 {
            self.desktop_window(memory)?
        } else {
            hwnd
        };
        if !self.windows.contains_key(&hwnd) {
            return Ok(0);
        }
        self.create_dc(memory, hwnd)
    }

    fn release_window_dc(&mut self, hwnd: u64, dc: u64) -> u64 {
        let owner = if hwnd == 0 { self.desktop } else { hwnd };
        if owner == 0
            || !self.windows.contains_key(&owner)
            || self.dcs.get(&dc).is_none_or(|d| d.window != Some(owner))
            || self.windows[&owner].paint_dc == Some(dc)
        {
            return 0;
        }
        self.dcs.remove(&dc);
        1
    }

    fn begin_paint(
        &mut self,
        memory: &mut GuestAddressSpace,
        hwnd: u64,
        out: u64,
    ) -> Result<u64, String> {
        use adv_cpu::amd64::Access as GuestAccess;
        let Some(w) = self.windows.get(&hwnd) else {
            return Ok(0);
        };
        if w.paint_dc.is_some() || out == 0 || memory.check(out, 72, GuestAccess::Write).is_err() {
            return Ok(0);
        }
        let bounds = self.store[w.surface].rect();
        let dirty = w.paint_pending;
        let dc = self.create_dc(memory, hwnd)?;
        // PAINTSTRUCT on Win64: HDC, BOOL, RECT, two BOOLs, reserved bytes.
        let mut paint = [0; 72];
        paint[..8].copy_from_slice(&dc.to_le_bytes());
        if dirty {
            paint[20..24].copy_from_slice(&(bounds.w as i32).to_le_bytes());
            paint[24..28].copy_from_slice(&(bounds.h as i32).to_le_bytes());
        }
        if let Err(e) = memory.write(out, &paint) {
            self.dcs.remove(&dc);
            return Err(format!("{e:?}"));
        }
        self.windows.get_mut(&hwnd).unwrap().paint_dc = Some(dc);
        Ok(dc)
    }

    fn end_paint(
        &mut self,
        memory: &GuestAddressSpace,
        hwnd: u64,
        paint: u64,
    ) -> Result<u64, String> {
        let Some(w) = self.windows.get_mut(&hwnd) else {
            return Ok(0);
        };
        let Some(dc) = w.paint_dc else {
            return Ok(0);
        };
        if paint == 0 || read_u64(memory, paint).ok() != Some(dc) {
            return Ok(0);
        }
        w.paint_dc = None;
        w.paint_pending = false;
        self.dcs.remove(&dc);
        Ok(1)
    }

    fn destroy_window(&mut self, hwnd: u64) -> u64 {
        if hwnd == self.desktop {
            return 0;
        }
        let Some(children) = self.windows.get(&hwnd).map(|w| w.children.clone()) else {
            return 0;
        };
        for child in children {
            let _ = self.destroy_window(child);
        }
        if self.activated == hwnd {
            self.activated = 0;
        }
        if self.presented_window == hwnd {
            self.presented_window = 0;
        }
        let Some(window) = self.windows.remove(&hwnd) else {
            return 0;
        };
        if window.parent != 0
            && let Some(parent) = self.windows.get_mut(&window.parent)
        {
            parent.children.retain(|&c| c != hwnd);
        }
        self.top_level_order.retain(|&h| h != hwnd);
        self.dcs.retain(|_, dc| dc.window != Some(hwnd));
        self.user.on_window_destroyed(hwnd);
        self.store.delete(window.surface);
        1
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_window_pos(
        &mut self,
        memory: &mut GuestAddressSpace,
        hwnd: u64,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> Result<u64, String> {
        const SWP_NOSIZE: u32 = 0x1;
        const SWP_NOMOVE: u32 = 0x2;
        const SWP_SHOWWINDOW: u32 = 0x40;
        const SWP_HIDEWINDOW: u32 = 0x80;

        let Some(window) = self.windows.get(&hwnd) else {
            return Ok(0);
        };
        let old_surface = window.surface;
        // SetWindowLongPtr may already have changed the frame insets.
        // Only the backing surface describes the pixels available to copy.
        let old = self.store[old_surface].rect();
        let (old_cw, old_ch) = (old.w, old.h);
        let style = window.style();
        let ex_style = window.ex_style();
        let mut new_x = window.x;
        let mut new_y = window.y;
        let mut new_w = window.width;
        let mut new_h = window.height;
        let was_visible = window.visible;
        let mut visible = was_visible;
        let mut paint_pending = window.paint_pending;
        if flags & SWP_NOMOVE == 0 {
            new_x = x;
            new_y = y;
        }
        if flags & SWP_NOSIZE == 0 {
            new_w = cx.max(1) as u32;
            new_h = cy.max(1) as u32;
        }
        if flags & SWP_SHOWWINDOW != 0 && !visible {
            visible = true;
            paint_pending = true;
        }
        if flags & SWP_HIDEWINDOW != 0 {
            visible = false;
        }
        let (fl, ft, fr, fb) = window_frame_insets(style, ex_style, false);
        let h_frame = (fl + fr).max(0) as u32;
        let v_frame = (ft + fb).max(0) as u32;
        let new_cw = if new_w > h_frame {
            new_w - h_frame
        } else {
            new_w.max(1)
        };
        let new_ch = if new_h > v_frame {
            new_h - v_frame
        } else {
            new_h.max(1)
        };
        if input_trace_enabled() {
            eprintln!(
                "[win64-input] set_window_pos hwnd={hwnd:#x} outer=({new_x},{new_y},{new_w}x{new_h}) client=({new_cw}x{new_ch}) flags={flags:#x}"
            );
        }
        let mut new_surface = old_surface;
        if new_cw != old_cw || new_ch != old_ch {
            new_surface = self.store.create(
                new_cw,
                new_ch,
                false,
                PixelFormat::Bgra32,
                &mut guest_memory(memory),
            )?;
            let copy_w = old_cw.min(new_cw);
            let copy_h = old_ch.min(new_ch);
            let rect = Rect {
                x: 0,
                y: 0,
                w: copy_w,
                h: copy_h,
            };
            if !rect.empty() {
                self.store.copy(
                    old_surface,
                    rect,
                    new_surface,
                    rect,
                    &mut guest_memory(memory),
                )?;
            }
            for dc in self.dcs.values_mut() {
                if dc.window == Some(hwnd) && dc.surface == old_surface {
                    dc.surface = new_surface;
                }
            }
            self.store.delete(old_surface);
            paint_pending = true;
        }
        let window = self.windows.get_mut(&hwnd).unwrap();
        window.surface = new_surface;
        window.x = new_x;
        window.y = new_y;
        window.width = new_w;
        window.height = new_h;
        window.visible = visible;
        let style = window.longs.entry(-16).or_insert(0);
        if visible {
            *style |= 0x1000_0000;
        } else {
            *style &= !0x1000_0000;
        }
        let style_bits = *style as u32;
        window.paint_pending = paint_pending;
        if visible && flags & 0x0010 == 0 && style_bits & 0x4000_0000 == 0 {
            self.post_activation_messages(hwnd);
        } else if !visible && self.activated == hwnd {
            self.activated = 0;
        }
        self.post_window_size(hwnd);
        Ok(1)
    }

    #[cfg(feature = "gpu")]
    fn resize_window_client(
        &mut self,
        memory: &mut GuestAddressSpace,
        hwnd: u64,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        const SWP_NOMOVE: u32 = 0x0002;
        const SWP_NOZORDER: u32 = 0x0004;
        const SWP_NOACTIVATE: u32 = 0x0010;
        let Some(window) = self.windows.get(&hwnd) else {
            return Ok(());
        };
        let (fl, ft, fr, fb) = window_frame_insets(window.style(), window.ex_style(), false);
        let outer_w = width.clamp(1, i32::MAX as u32) as i32;
        let outer_h = height.clamp(1, i32::MAX as u32) as i32;
        let _ = self.set_window_pos(
            memory,
            hwnd,
            0,
            0,
            outer_w.saturating_add(fl + fr),
            outer_h.saturating_add(ft + fb),
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        )?;
        Ok(())
    }

    pub fn register_class_ex(
        &mut self,
        memory: &GuestAddressSpace,
        wc_ptr: u64,
        name_us: u64,
    ) -> Result<u64, String> {
        let atom = self.register_class(memory, wc_ptr, true)? as u16;
        if name_us >= 0x10000 {
            let buf = read_u64(memory, name_us + 8).unwrap_or(0);
            if buf >= 0x10000
                && let Some(raw) =
                    super::wine::message_string(memory, buf, true).filter(|s| !s.is_empty())
            {
                self.class_names.insert(raw.to_lowercase(), atom);
                self.class_display.insert(atom, raw);
            }
        }
        Ok(u64::from(atom))
    }

    pub fn init_client_pfn_arrays(
        &mut self,
        memory: &GuestAddressSpace,
        _pfn_a: u64,
        pfn_w: u64,
    ) -> u64 {
        if pfn_w == 0 {
            return 0;
        }
        // Wine 11 user32!winproc_init PFNCLIENTW slot layout.
        const BUILTINS: &[(u16, &str, usize)] = &[
            (0x0084, "ScrollBar", 0),
            (0x8000, "#32768", 2),
            (0x8001, "#32769", 3),
            (0x8003, "#32771", 5),
            (0x0080, "Button", 7),
            (0x0085, "ComboBox", 8),
            (0xc009, "ComboLBox", 9),
            (0x8002, "#32770", 10),
            (0x0081, "Edit", 11),
            (0x0083, "ListBox", 12),
            (0xc00d, "MDIClient", 13),
            (0x0082, "Static", 14),
            (0xc00f, "IME", 15),
        ];
        for &(atom, name, slot) in BUILTINS {
            let Ok(proc_va) = read_u64(memory, pfn_w + slot as u64 * 8) else {
                continue;
            };
            if proc_va != 0 {
                self.classes.insert(atom, proc_va);
                self.class_names.insert(name.to_lowercase(), atom);
                self.class_display.insert(atom, name.to_string());
            }
        }
        0
    }

    pub fn get_class_info_ex(
        &self,
        memory: &mut GuestAddressSpace,
        class_us: u64,
        wc_out: u64,
    ) -> Result<u64, String> {
        let ptr = if class_us >= 0x10000 {
            read_u64(memory, class_us + 8).unwrap_or(0)
        } else {
            class_us
        };
        let atom = if ptr != 0 && ptr < 0x10000 {
            let a = ptr as u16;
            self.classes.contains_key(&a).then_some(a)
        } else if ptr >= 0x10000 {
            read_class_name(memory, ptr, true).and_then(|name| self.class_names.get(&name).copied())
        } else {
            None
        };
        let Some(atom) = atom else {
            return Ok(0);
        };
        let wndproc = self.classes.get(&atom).copied().unwrap_or(0);
        if wc_out != 0 {
            let _ = write_u64(memory, wc_out + 8, wndproc);
        }
        Ok(u64::from(atom))
    }

    fn register_class(
        &mut self,
        memory: &GuestAddressSpace,
        wc_ptr: u64,
        wide: bool,
    ) -> Result<u64, String> {
        if wc_ptr == 0 {
            return Ok(0xc1a5);
        }
        let wndproc = read_u64(memory, wc_ptr + 8).unwrap_or(0);
        // On x64 WNDCLASS has four padding bytes after style. Both it
        // and WNDCLASSEX place lpszMenuName at 56 and lpszClassName at 64.
        let name_ptr = read_u64(memory, wc_ptr + 64).unwrap_or(0);
        let atom = self.next_class_atom;
        self.next_class_atom = self.next_class_atom.wrapping_add(1).max(0xc000);
        self.classes.insert(atom, wndproc);
        if name_ptr >= 0x10000
            && let Some(raw) =
                super::wine::message_string(memory, name_ptr, wide).filter(|s| !s.is_empty())
        {
            self.class_names.insert(raw.to_lowercase(), atom);
            self.class_display.insert(atom, raw);
        }
        Ok(u64::from(atom))
    }

    #[cfg(test)]
    pub fn try_get_message(
        &mut self,
        memory: &mut GuestAddressSpace,
        msg_ptr: u64,
        hwnd: u64,
        min: u32,
        max: u32,
    ) -> Result<Option<u64>, String> {
        self.try_get_message_for_tid(self.user.current_tid(), memory, msg_ptr, hwnd, min, max)
    }

    pub fn try_get_message_for_tid(
        &mut self,
        caller_tid: u32,
        memory: &mut GuestAddressSpace,
        msg_ptr: u64,
        hwnd: u64,
        min: u32,
        max: u32,
    ) -> Result<Option<u64>, String> {
        let message = self
            .user
            .dequeue_message_with(caller_tid, hwnd, min, max, true, |m| {
                write_msg64(m, memory, msg_ptr)
            })?;
        Ok(message.map(|m| u64::from(m.id != WM_QUIT)))
    }

    pub fn has_pending_message_for_tid(&self, caller_tid: u32, wake_mask: u32) -> bool {
        self.user.has_pending_message(caller_tid, wake_mask, || {
            self.windows.values().any(|w| {
                w.visible
                    && w.paint_pending
                    && (caller_tid == 0 || w.owner_tid == 0 || w.owner_tid == caller_tid)
            })
        })
    }

    pub fn queue_status_for_tid(&self, caller_tid: u32, flags: u32) -> u32 {
        self.user.queue_status(caller_tid, flags, || {
            self.windows.values().any(|w| {
                w.visible
                    && w.paint_pending
                    && (caller_tid == 0 || w.owner_tid == 0 || w.owner_tid == caller_tid)
            })
        })
    }

    fn raw_read_u32(memory: &GuestAddressSpace, address: u64) -> Result<u32, String> {
        let mut bytes = [0u8; 4];
        memory
            .read(address, &mut bytes)
            .map_err(|error| format!("{error:?}"))?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn raw_write_u32(
        memory: &mut GuestAddressSpace,
        address: u64,
        value: u32,
    ) -> Result<(), String> {
        memory
            .write(address, &value.to_le_bytes())
            .map_err(|error| format!("{error:?}"))
    }

    pub fn register_raw_input_devices(
        &mut self,
        memory: &GuestAddressSpace,
        devices: u64,
        count: u32,
        size: u32,
    ) -> Result<u64, String> {
        if size != 16 || (count != 0 && devices == 0) {
            return Ok(0);
        }
        let mut parsed = Vec::with_capacity(count as usize);
        for i in 0..u64::from(count) {
            let at = devices + i * 16;
            let mut raw = [0u8; 16];
            memory
                .read(at, &mut raw)
                .map_err(|error| format!("{error:?}"))?;
            parsed.push(RawInputDevice {
                usage_page: u16::from_le_bytes(raw[0..2].try_into().unwrap()),
                usage: u16::from_le_bytes(raw[2..4].try_into().unwrap()),
                flags: u32::from_le_bytes(raw[4..8].try_into().unwrap()),
                target: u64::from_le_bytes(raw[8..16].try_into().unwrap()),
            });
        }
        Ok(u64::from(self.user.register_raw_input_devices(&parsed)))
    }

    pub fn get_raw_input_data(
        &self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        command: u32,
        data: u64,
        size_ptr: u64,
        header_size: u32,
    ) -> Result<u64, String> {
        const INVALID: u64 = u32::MAX as u64;
        if header_size as usize != RAWINPUT_HEADER_SIZE || size_ptr == 0 {
            return Ok(INVALID);
        }
        let Some(bytes) = self.user.raw_input_bytes(handle, command) else {
            return Ok(INVALID);
        };
        let needed = bytes.len();
        if data == 0 {
            Self::raw_write_u32(memory, size_ptr, needed as u32)?;
            return Ok(0);
        }
        let capacity = Self::raw_read_u32(memory, size_ptr).unwrap_or(0) as usize;
        if capacity < needed {
            Self::raw_write_u32(memory, size_ptr, needed as u32)?;
            return Ok(INVALID);
        }
        memory
            .write(data, bytes)
            .map_err(|error| format!("{error:?}"))?;
        Ok(needed as u64)
    }

    pub fn get_raw_input_buffer(
        &mut self,
        memory: &mut GuestAddressSpace,
        data: u64,
        size_ptr: u64,
        header_size: u32,
    ) -> Result<u64, String> {
        const INVALID: u64 = u32::MAX as u64;
        if header_size as usize != RAWINPUT_HEADER_SIZE || size_ptr == 0 {
            return Ok(INVALID);
        }
        let total = self.user.raw_input_buffer_total_bytes();
        if data == 0 {
            Self::raw_write_u32(memory, size_ptr, total as u32)?;
            return Ok(0);
        }
        let capacity = Self::raw_read_u32(memory, size_ptr).unwrap_or(0) as usize;
        let (count, written) = self.user.drain_raw_input_buffer(capacity, |out| {
            memory
                .write(data, out)
                .map_err(|error| format!("{error:?}"))
        })?;
        if count == 0 {
            Self::raw_write_u32(memory, size_ptr, total as u32)?;
            return Ok(0);
        }
        Self::raw_write_u32(memory, size_ptr, written as u32)?;
        Ok(count)
    }

    pub fn get_raw_input_device_info(
        &self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        command: u32,
        data: u64,
        size_ptr: u64,
    ) -> Result<u64, String> {
        const INVALID: u64 = u32::MAX as u64;
        if size_ptr == 0 {
            return Ok(INVALID);
        }
        let Some(required) = UserCore::raw_input_device_info(handle, command) else {
            return Ok(INVALID);
        };
        if data == 0 {
            Self::raw_write_u32(memory, size_ptr, required.len() as u32)?;
            return Ok(0);
        }
        let capacity = Self::raw_read_u32(memory, size_ptr).unwrap_or(0) as usize;
        if capacity < required.len() {
            Self::raw_write_u32(memory, size_ptr, required.len() as u32)?;
            return Ok(INVALID);
        }
        if !required.is_empty() {
            memory
                .write(data, &required)
                .map_err(|error| format!("{error:?}"))?;
        }
        Self::raw_write_u32(memory, size_ptr, required.len() as u32)?;
        Ok(required.len() as u64)
    }

    pub fn get_raw_input_device_list(
        &self,
        memory: &mut GuestAddressSpace,
        list: u64,
        count_ptr: u64,
        entry_size: u32,
    ) -> Result<u64, String> {
        const INVALID: u64 = u32::MAX as u64;
        if entry_size != 16 || count_ptr == 0 {
            return Ok(INVALID);
        }
        let devices = UserCore::raw_input_device_list();
        if list == 0 {
            Self::raw_write_u32(memory, count_ptr, devices.len() as u32)?;
            return Ok(0);
        }
        let capacity = Self::raw_read_u32(memory, count_ptr).unwrap_or(0) as usize;
        if capacity < devices.len() {
            Self::raw_write_u32(memory, count_ptr, devices.len() as u32)?;
            return Ok(INVALID);
        }
        let mut raw = Vec::with_capacity(devices.len() * 16);
        for (handle, dw_type) in devices {
            raw.extend_from_slice(&handle.to_le_bytes());
            raw.extend_from_slice(&dw_type.to_le_bytes());
            raw.extend_from_slice(&0u32.to_le_bytes());
        }
        memory
            .write(list, &raw)
            .map_err(|error| format!("{error:?}"))?;
        Self::raw_write_u32(memory, count_ptr, devices.len() as u32)?;
        Ok(devices.len() as u64)
    }

    pub fn get_registered_raw_input_devices(
        &self,
        memory: &mut GuestAddressSpace,
        devices: u64,
        count_ptr: u64,
        size: u32,
    ) -> Result<u64, String> {
        const INVALID: u64 = u32::MAX as u64;
        if size != 16 || count_ptr == 0 {
            return Ok(INVALID);
        }
        let raw_devices = self.user.raw_devices();
        let required = raw_devices.len();
        if devices == 0 {
            Self::raw_write_u32(memory, count_ptr, required as u32)?;
            return Ok(0);
        }
        let capacity = Self::raw_read_u32(memory, count_ptr).unwrap_or(0) as usize;
        if capacity == 0 || capacity < required {
            Self::raw_write_u32(memory, count_ptr, required as u32)?;
            return Ok(INVALID);
        }
        let mut raw = Vec::with_capacity(required * 16);
        for device in raw_devices {
            raw.extend_from_slice(&device.usage_page.to_le_bytes());
            raw.extend_from_slice(&device.usage.to_le_bytes());
            raw.extend_from_slice(&device.flags.to_le_bytes());
            raw.extend_from_slice(&device.target.to_le_bytes());
        }
        if !raw.is_empty() {
            memory
                .write(devices, &raw)
                .map_err(|error| format!("{error:?}"))?;
        }
        Self::raw_write_u32(memory, count_ptr, required as u32)?;
        Ok(required as u64)
    }

    pub fn set_timer(&mut self, hwnd: u64, id: u64, timeout_ms: u32, proc: u64) -> u64 {
        if hwnd != 0 && !self.windows.contains_key(&hwnd) {
            return 0;
        }
        let tid = if hwnd != 0 {
            self.windows
                .get(&hwnd)
                .map_or(self.user.current_tid(), |w| w.owner_tid)
        } else {
            self.user.current_tid()
        };
        self.user.set_timer(tid, hwnd, id, timeout_ms, proc)
    }

    pub fn kill_timer(&mut self, hwnd: u64, id: u64) -> u64 {
        self.user.kill_timer(hwnd, id)
    }

    pub fn nearest_timer_deadline(&self) -> Option<Instant> {
        self.user.nearest_timer_deadline()
    }

    pub fn message_tick_ms(&self) -> u32 {
        self.user.message_tick_ms()
    }

    pub fn def_window_proc(&mut self, hwnd: u64, msg: u32) -> u64 {
        match def_window_proc_action(msg) {
            DefWindowProcAction::Return(value) => value,
            DefWindowProcAction::DestroyWindow => {
                self.destroy_window(hwnd);
                0
            }
        }
    }

    pub fn def_window_proc_full(
        &mut self,
        memory: &mut GuestAddressSpace,
        hwnd: u64,
        msg: u32,
        wparam: u64,
        lparam: u64,
        wide: bool,
    ) -> u64 {
        match msg {
            // WM_SETTEXT
            0x000c => {
                if let Some(text) = super::wine::message_string(memory, lparam, wide)
                    && let Some(w) = self.windows.get_mut(&hwnd)
                {
                    w.text = text;
                    return 1;
                }
                0
            }
            // WM_GETTEXT
            0x000d => {
                let max_len = wparam as u32 as usize;
                if max_len == 0 || lparam == 0 {
                    return 0;
                }
                let Some(text) = self.windows.get(&hwnd).map(|w| w.text.clone()) else {
                    return 0;
                };
                if wide {
                    let units: Vec<u16> = text.encode_utf16().take(max_len - 1).collect();
                    let mut bytes = Vec::with_capacity((units.len() + 1) * 2);
                    for u in &units {
                        bytes.extend_from_slice(&u.to_le_bytes());
                    }
                    bytes.extend_from_slice(&[0, 0]);
                    if memory.write(lparam, &bytes).is_err() {
                        return 0;
                    }
                    units.len() as u64
                } else {
                    let encoded = adv_os::nls::Codec::new(self.codepage).encode(&text);
                    let take = encoded.len().min(max_len - 1);
                    let mut bytes = Vec::with_capacity(take + 1);
                    bytes.extend_from_slice(&encoded[..take]);
                    bytes.push(0);
                    if memory.write(lparam, &bytes).is_err() {
                        return 0;
                    }
                    take as u64
                }
            }
            // WM_GETTEXTLENGTH
            0x000e => {
                let Some(w) = self.windows.get(&hwnd) else {
                    return 0;
                };
                if wide {
                    w.text.encode_utf16().count() as u64
                } else {
                    adv_os::nls::Codec::new(self.codepage).encode(&w.text).len() as u64
                }
            }
            // WM_SETFONT
            0x0030 => {
                if let Some(w) = self.windows.get_mut(&hwnd) {
                    w.font = wparam;
                }
                0
            }
            // WM_GETFONT
            0x0031 => self.windows.get(&hwnd).map_or(0, |w| w.font),
            // WM_SYSCOMMAND (SC_CLOSE)
            0x0112 if (wparam as u32 & 0xfff0) == 0xf060 => {
                let tid = self.windows.get(&hwnd).map_or(0, |w| w.owner_tid);
                self.user.post_message(tid, hwnd, 0x0010, 0, 0);
                0
            }
            _ => self.def_window_proc(hwnd, msg),
        }
    }

    pub fn note_window_message(
        &mut self,
        memory: &GuestAddressSpace,
        hwnd: u64,
        msg: u32,
        wparam: u64,
        lparam: u64,
        wide: bool,
    ) {
        match msg {
            // WM_SETTEXT
            0x000c => {
                if let Some(text) = super::wine::message_string(memory, lparam, wide)
                    && let Some(w) = self.windows.get_mut(&hwnd)
                {
                    w.text = text;
                }
            }
            // WM_SETFONT
            0x0030 => {
                if let Some(w) = self.windows.get_mut(&hwnd) {
                    w.font = wparam;
                }
            }
            // BM_SETCHECK
            0x00f1 => {
                if let Some(w) = self.windows.get_mut(&hwnd) {
                    w.check = (wparam as u32) & 3;
                }
            }
            _ => {}
        }
    }

    pub fn attach_window_extra(&mut self, hwnd: u64, parent_arg: u64, menu: u64, instance: u64) {
        let Some((style, valid_parent)) = self.windows.get(&hwnd).map(|w| {
            let valid = parent_arg != 0 && parent_arg != hwnd && self.has_window(parent_arg);
            (w.style(), valid)
        }) else {
            return;
        };
        let is_child = (style & 0x4000_0000) != 0;
        let (parent, owner) = if is_child {
            (if valid_parent { parent_arg } else { 0 }, 0)
        } else {
            (
                0,
                if valid_parent && parent_arg != self.desktop {
                    parent_arg
                } else {
                    0
                },
            )
        };
        if let Some(w) = self.windows.get_mut(&hwnd) {
            w.parent = parent;
            w.owner = owner;
            w.longs.insert(-12, menu);
            w.longs.insert(-8, if is_child { parent } else { owner });
            w.longs.insert(-6, instance);
        }
        if parent != 0 {
            if let Some(p) = self.windows.get_mut(&parent)
                && !p.children.contains(&hwnd)
            {
                p.children.push(hwnd);
            }
        } else if hwnd != self.desktop && !self.top_level_order.contains(&hwnd) {
            self.top_level_order.push(hwnd);
        }
    }

    pub fn get_dialog_info(&self, hwnd: u64) -> u64 {
        self.windows.get(&hwnd).map_or(0, |w| w.dialog_info)
    }

    pub fn set_dialog_info(&mut self, hwnd: u64, info: u64) -> u64 {
        if let Some(w) = self.windows.get_mut(&hwnd) {
            w.dialog_info = info;
            1
        } else {
            0
        }
    }

    pub fn get_parent(&self, hwnd: u64) -> u64 {
        let Some(w) = self.windows.get(&hwnd) else {
            return 0;
        };
        if w.style() & 0x4000_0000 != 0 {
            w.parent
        } else {
            w.owner
        }
    }

    pub fn get_ancestor(&self, hwnd: u64, flags: u32) -> u64 {
        let Some(w) = self.windows.get(&hwnd) else {
            return 0;
        };
        match flags {
            // GA_PARENT
            1 => {
                if w.parent != 0 {
                    w.parent
                } else if hwnd == self.desktop {
                    0
                } else {
                    self.desktop
                }
            }
            // GA_ROOT
            2 => {
                let mut cur = hwnd;
                for _ in 0..64 {
                    let Some(p) = self.windows.get(&cur).map(|win| win.parent) else {
                        break;
                    };
                    if p == 0 || p == self.desktop {
                        break;
                    }
                    cur = p;
                }
                cur
            }
            // GA_ROOTOWNER
            3 => {
                let mut cur = hwnd;
                for _ in 0..64 {
                    let next = self.get_parent(cur);
                    if next == 0 || next == self.desktop || next == cur {
                        break;
                    }
                    cur = next;
                }
                cur
            }
            _ => 0,
        }
    }

    pub fn get_window_relative(&self, hwnd: u64, cmd: u32) -> u64 {
        let Some(w) = self.windows.get(&hwnd) else {
            return 0;
        };
        let siblings: &[u64] = if w.parent != 0 {
            self.windows
                .get(&w.parent)
                .map_or(&[], |p| p.children.as_slice())
        } else {
            self.top_level_order.as_slice()
        };
        match cmd {
            // GW_HWNDFIRST
            0 => siblings.first().copied().unwrap_or(0),
            // GW_HWNDLAST
            1 => siblings.last().copied().unwrap_or(0),
            // GW_HWNDNEXT
            2 => siblings
                .iter()
                .position(|&h| h == hwnd)
                .and_then(|i| siblings.get(i + 1).copied())
                .unwrap_or(0),
            // GW_HWNDPREV
            3 => siblings
                .iter()
                .position(|&h| h == hwnd)
                .and_then(|i| i.checked_sub(1).and_then(|p| siblings.get(p).copied()))
                .unwrap_or(0),
            // GW_OWNER
            4 => w.owner,
            // GW_CHILD
            5 => w.children.first().copied().unwrap_or(0),
            _ => 0,
        }
    }

    pub fn is_child(&self, parent: u64, child: u64) -> bool {
        if parent == 0 || child == 0 || parent == child {
            return false;
        }
        let mut cur = child;
        for _ in 0..64 {
            let Some(p) = self.windows.get(&cur).map(|w| w.parent) else {
                return false;
            };
            if p == 0 {
                return false;
            }
            if p == parent {
                return true;
            }
            cur = p;
        }
        false
    }

    pub fn enable_window(&mut self, hwnd: u64, enable: bool) -> u64 {
        let Some(w) = self.windows.get_mut(&hwnd) else {
            return 0;
        };
        let style = w.longs.entry(-16).or_insert(0);
        let was_disabled = (*style & 0x0800_0000) != 0;
        if enable {
            *style &= !0x0800_0000;
        } else {
            *style |= 0x0800_0000;
        }
        u64::from(was_disabled)
    }

    pub fn is_window_enabled(&self, hwnd: u64) -> bool {
        if hwnd == self.desktop {
            return true;
        }
        self.windows.get(&hwnd).is_some_and(Window::enabled)
    }

    pub fn is_window_visible_tree(&self, hwnd: u64) -> bool {
        if hwnd == 0 {
            return false;
        }
        if hwnd == self.desktop {
            return true;
        }
        let mut cur = hwnd;
        for _ in 0..64 {
            let Some(w) = self.windows.get(&cur) else {
                return false;
            };
            if !w.visible {
                return false;
            }
            if w.parent == 0 || w.parent == self.desktop {
                return true;
            }
            cur = w.parent;
        }
        false
    }

    pub fn is_window_unicode(&self, hwnd: u64) -> bool {
        self.windows.get(&hwnd).is_some_and(|w| w.is_unicode)
    }

    pub fn get_class_name(
        &self,
        memory: &mut GuestAddressSpace,
        hwnd: u64,
        us_ptr: u64,
    ) -> Result<u64, String> {
        let Some(w) = self.windows.get(&hwnd) else {
            return Ok(0);
        };
        if us_ptr == 0 {
            return Ok(0);
        }
        let mut hdr = [0u8; 16];
        memory
            .read(us_ptr, &mut hdr)
            .map_err(|e| format!("{e:?}"))?;
        let max_bytes = u16::from_le_bytes(hdr[2..4].try_into().unwrap()) as usize;
        let buf = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
        if buf == 0 || max_bytes < 2 {
            return Ok(0);
        }
        let max_units = max_bytes / 2;
        let units: Vec<u16> = w.class_name.encode_utf16().take(max_units - 1).collect();
        let mut raw = Vec::with_capacity((units.len() + 1) * 2);
        for u in &units {
            raw.extend_from_slice(&u.to_le_bytes());
        }
        raw.extend_from_slice(&[0, 0]);
        memory.write(buf, &raw).map_err(|e| format!("{e:?}"))?;
        let byte_len = (units.len() * 2) as u16;
        memory
            .write(us_ptr, &byte_len.to_le_bytes())
            .map_err(|e| format!("{e:?}"))?;
        Ok(units.len() as u64)
    }

    pub fn internal_get_window_text(
        &self,
        memory: &mut GuestAddressSpace,
        hwnd: u64,
        buf: u64,
        max_count: i32,
    ) -> Result<u64, String> {
        let Some(w) = self.windows.get(&hwnd) else {
            return Ok(0);
        };
        if buf == 0 || max_count <= 0 {
            return Ok(0);
        }
        let max_units = max_count as usize;
        let units: Vec<u16> = w.text.encode_utf16().take(max_units - 1).collect();
        let mut raw = Vec::with_capacity((units.len() + 1) * 2);
        for u in &units {
            raw.extend_from_slice(&u.to_le_bytes());
        }
        raw.extend_from_slice(&[0, 0]);
        memory.write(buf, &raw).map_err(|e| format!("{e:?}"))?;
        Ok(units.len() as u64)
    }

    fn window_screen_origin(&self, hwnd: u64) -> (i32, i32) {
        let mut x = 0i32;
        let mut y = 0i32;
        let mut cur = hwnd;
        for step in 0..64 {
            let Some(w) = self.windows.get(&cur) else {
                break;
            };
            x = x.saturating_add(w.x);
            y = y.saturating_add(w.y);
            if step > 0 {
                let (fl, ft, _, _) = window_frame_insets(w.style(), w.ex_style(), false);
                x = x.saturating_add(fl);
                y = y.saturating_add(ft);
            }
            if w.parent == 0 || w.parent == self.desktop {
                break;
            }
            cur = w.parent;
        }
        (x, y)
    }

    fn window_client_screen_rect(&self, hwnd: u64) -> (i32, i32, u32, u32) {
        let Some(w) = self.windows.get(&hwnd) else {
            return (0, 0, 1, 1);
        };
        let (sx, sy) = self.window_screen_origin(hwnd);
        let (l, t, r, b) = window_frame_insets(w.style(), w.ex_style(), false);
        let h_frame = (l + r).max(0) as u32;
        let v_frame = (t + b).max(0) as u32;
        let (cx, cw) = if w.width > h_frame {
            (sx.saturating_add(l), w.width - h_frame)
        } else {
            (sx, w.width.max(1))
        };
        let (cy, ch) = if w.height > v_frame {
            (sy.saturating_add(t), w.height - v_frame)
        } else {
            (sy, w.height.max(1))
        };
        (cx, cy, cw, ch)
    }

    fn is_dialog_window(&self, hwnd: u64) -> bool {
        let Some(w) = self.windows.get(&hwnd) else {
            return false;
        };
        if w.parent != 0 || !w.visible || hwnd == self.desktop {
            return false;
        }
        if w.class_name.eq_ignore_ascii_case("#32770") {
            let mut pending: Vec<u64> = w.children.clone();
            let mut has_control = false;
            while let Some(child_hwnd) = pending.pop() {
                let Some(child) = self.windows.get(&child_hwnd) else {
                    continue;
                };
                if child.visible {
                    match child.control_kind() {
                        adv_device::ui::ControlKind::Unavailable => return false,
                        adv_device::ui::ControlKind::Container => {}
                        _ => has_control = true,
                    }
                    pending.extend(child.children.iter().copied());
                }
            }
            return has_control;
        }
        !w.children.is_empty()
            && w.children.iter().all(|c| {
                self.windows
                    .get(c)
                    .is_some_and(|ch| ch.control_kind() != adv_device::ui::ControlKind::Unavailable)
            })
            && w.children.iter().any(|c| {
                self.windows.get(c).is_some_and(|ch| {
                    ch.class_name.eq_ignore_ascii_case("Button") && ch.style() & 0xf <= 1
                })
            })
    }

    pub fn dialog_refresh_targets(&self) -> Vec<(u64, u32, String, u32)> {
        let mut out = Vec::new();
        for &top in &self.top_level_order {
            if !self.is_dialog_window(top) {
                continue;
            }
            let mut pending = std::collections::VecDeque::new();
            if let Some(w) = self.windows.get(&top) {
                pending.extend(w.children.iter().copied());
            }
            while let Some(ch_hwnd) = pending.pop_front() {
                if let Some(ch) = self.windows.get(&ch_hwnd) {
                    out.push((ch_hwnd, ch.owner_tid, ch.class_name.clone(), ch.style()));
                    pending.extend(ch.children.iter().copied());
                }
            }
        }
        out
    }

    pub fn update_dialog_control_state(
        &mut self,
        hwnd: u64,
        check: Option<u32>,
        items: Option<Vec<String>>,
        selection: Option<i32>,
        text: Option<String>,
        font: Option<u64>,
    ) {
        let Some(w) = self.windows.get_mut(&hwnd) else {
            return;
        };
        if let Some(c) = check {
            w.check = c & 3;
        }
        if let Some(list) = items {
            w.items = list;
        }
        if let Some(sel) = selection {
            w.selection = sel;
        }
        if let Some(t) = text {
            w.text = t;
        }
        if let Some(f) = font
            && f != 0
        {
            w.font = f;
        }
    }

    pub fn build_dialog_set(&self) -> adv_device::ui::DialogSet {
        use adv_device::ui::{
            DialogControl, DialogSet, DialogTarget, DialogWindow, Rect as UiRect,
        };
        let mut set = DialogSet {
            active: self.active_window() as u32,
            blocks_game: self.presented_window != 0
                && !self.is_window_enabled(self.presented_window),
            dialogs: Vec::new(),
        };
        for &top in &self.top_level_order {
            if !self.is_dialog_window(top) {
                continue;
            }
            let Some(dialog) = self.windows.get(&top) else {
                continue;
            };
            let mut controls = Vec::new();
            let mut pending: std::collections::VecDeque<(u64, bool)> =
                dialog.children.iter().map(|&c| (c, true)).collect();
            while let Some((ch_hwnd, shown)) = pending.pop_front() {
                let Some(ch) = self.windows.get(&ch_hwnd) else {
                    continue;
                };
                let shown = shown && ch.visible;
                for &grand in &ch.children {
                    pending.push_back((grand, shown));
                }
                controls.push(DialogControl {
                    target: DialogTarget {
                        dialog: top as u32,
                        hwnd: ch_hwnd as u32,
                        parent: ch.parent as u32,
                        id: ch.control_id(),
                        created_us: ch.created_us,
                    },
                    class: ch.class_name.clone(),
                    style: ch.style(),
                    ex_style: ch.ex_style(),
                    text: ch.text.clone(),
                    rect: UiRect {
                        left: ch.x,
                        top: ch.y,
                        right: ch.x.saturating_add(ch.width as i32),
                        bottom: ch.y.saturating_add(ch.height as i32),
                    },
                    visible: shown,
                    enabled: ch.enabled(),
                    check: ch.check & 3,
                    items: ch.items.clone(),
                    selection: ch.selection,
                    range: ch.range,
                    value: ch.value,
                    font: self.dialog_font(ch.font),
                    kind: ch.control_kind(),
                    image: None,
                });
            }
            let (sx, sy) = self.window_screen_origin(top);
            let (_, _, cw, ch) = self.window_client_screen_rect(top);
            let owner_enabled = dialog.owner == 0 || self.is_window_enabled(dialog.owner);
            set.dialogs.push(DialogWindow {
                target: DialogTarget {
                    dialog: top as u32,
                    hwnd: top as u32,
                    parent: 0,
                    id: 0,
                    created_us: dialog.created_us,
                },
                owner: dialog.owner as u32,
                owner_enabled,
                class: dialog.class_name.clone(),
                style: dialog.style(),
                ex_style: dialog.ex_style(),
                text: dialog.text.clone(),
                rect: UiRect {
                    left: sx,
                    top: sy,
                    right: sx.saturating_add(dialog.width as i32),
                    bottom: sy.saturating_add(dialog.height as i32),
                },
                client_size: (cw as i32, ch as i32),
                visible: true,
                enabled: dialog.enabled(),
                modal: dialog.owner != 0 && !owner_enabled,
                focus: self.focus_window() as u32,
                font: self.dialog_font(dialog.font),
                controls,
            });
        }
        set
    }

    pub fn build_hwnd_list(
        &self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u64, String> {
        let hwnd = args[1];
        let children = args[2] != 0;
        let tid = args[4] as u32;
        let max_count = args[5] as u32;
        let list_ptr = args[6];
        let out_count_ptr = args[7];
        let raw: Vec<u64> = if hwnd == 0 || hwnd == self.desktop {
            self.top_level_order.clone()
        } else if children {
            self.windows
                .get(&hwnd)
                .map_or_else(Vec::new, |w| w.children.clone())
        } else if let Some(w) = self.windows.get(&hwnd) {
            let siblings: &[u64] = if w.parent != 0 {
                self.windows
                    .get(&w.parent)
                    .map_or(&[], |p| p.children.as_slice())
            } else {
                self.top_level_order.as_slice()
            };
            siblings
                .iter()
                .position(|&h| h == hwnd)
                .map_or_else(|| vec![hwnd], |i| siblings[i..].to_vec())
        } else {
            Vec::new()
        };
        let filtered: Vec<u64> = raw
            .into_iter()
            .filter(|h| {
                tid == 0
                    || self
                        .windows
                        .get(h)
                        .is_some_and(|w| w.owner_tid == tid || w.owner_tid == 0)
            })
            .collect();
        let needed = (filtered.len() + 1) as u32;
        if out_count_ptr != 0 {
            Self::raw_write_u32(memory, out_count_ptr, needed)?;
        }
        if needed > max_count {
            return Ok(0xc000_0023);
        }
        if list_ptr != 0 {
            for (i, h) in filtered.iter().enumerate() {
                write_u64(memory, list_ptr + i as u64 * 8, *h)?;
            }
            write_u64(memory, list_ptr + filtered.len() as u64 * 8, 0)?;
        }
        Ok(0)
    }

    pub fn window_hwnd_from_u32(&self, low: u32) -> Option<u64> {
        let cand = u64::from(low);
        self.windows.contains_key(&cand).then_some(cand)
    }

    pub fn post_window_message(&mut self, hwnd: u64, msg: u32, wparam: u64, lparam: u64) -> bool {
        let Some(tid) = self.windows.get(&hwnd).map(|w| w.owner_tid) else {
            return false;
        };
        self.user.post_message(tid, hwnd, msg, wparam, lparam)
    }

    pub fn has_window(&self, hwnd: u64) -> bool {
        hwnd != 0 && (hwnd == self.desktop || self.windows.contains_key(&hwnd))
    }

    pub fn window_proc(&self, hwnd: u64) -> Option<u64> {
        self.windows
            .get(&hwnd)
            .map(|w| w.wndproc)
            .filter(|&p| p != 0)
    }

    pub fn set_window_long_ptr(&mut self, hwnd: u64, offset: i32, value: u64) -> u64 {
        let Some(w) = self.windows.get_mut(&hwnd) else {
            return 0;
        };
        if offset == -4 {
            let prev = w.wndproc;
            w.wndproc = value;
            return prev;
        }
        if offset == -16 {
            w.visible = (value & 0x1000_0000) != 0;
        }
        w.longs.insert(offset, value).unwrap_or(0)
    }

    pub fn get_window_long_ptr(&self, hwnd: u64, offset: i32) -> u64 {
        let Some(w) = self.windows.get(&hwnd) else {
            return 0;
        };
        if offset == -4 {
            return w.wndproc;
        }
        w.longs.get(&offset).copied().unwrap_or(0)
    }

    fn prop_key(memory: &GuestAddressSpace, name: u64) -> Option<String> {
        if name == 0 {
            return None;
        }
        if name < 0x10000 {
            return Some(format!("#{}", name as u16));
        }
        super::wine::message_string(memory, name, true)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase())
    }

    pub fn set_prop(&mut self, memory: &GuestAddressSpace, hwnd: u64, name: u64, data: u64) -> u64 {
        let Some(key) = Self::prop_key(memory, name) else {
            return 0;
        };
        let Some(w) = self.windows.get_mut(&hwnd) else {
            return 0;
        };
        w.props.insert(key, data);
        1
    }

    pub fn get_prop(&self, memory: &GuestAddressSpace, hwnd: u64, name: u64) -> u64 {
        let Some(key) = Self::prop_key(memory, name) else {
            return 0;
        };
        self.windows
            .get(&hwnd)
            .and_then(|w| w.props.get(&key).copied())
            .unwrap_or(0)
    }

    pub fn remove_prop(&mut self, memory: &GuestAddressSpace, hwnd: u64, name: u64) -> u64 {
        let Some(key) = Self::prop_key(memory, name) else {
            return 0;
        };
        self.windows
            .get_mut(&hwnd)
            .and_then(|w| w.props.remove(&key))
            .unwrap_or(0)
    }

    pub fn register_window_message(&mut self, memory: &GuestAddressSpace, name_us: u64) -> u64 {
        let ptr = if name_us >= 0x10000 {
            read_u64(memory, name_us + 8).unwrap_or(0)
        } else {
            0
        };
        let Some(name) = super::wine::message_string(memory, ptr, true)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase())
        else {
            return 0;
        };
        if let Some(&atom) = self.class_names.get(&format!("msg:{name}")) {
            return u64::from(atom);
        }
        let atom = self.next_class_atom;
        self.next_class_atom = self.next_class_atom.wrapping_add(1).max(0xc000);
        self.class_names.insert(format!("msg:{name}"), atom);
        u64::from(atom)
    }

    pub fn client_to_screen(
        &self,
        memory: &mut GuestAddressSpace,
        hwnd: u64,
        pt_ptr: u64,
        to_screen: bool,
    ) -> Result<u64, String> {
        if !self.windows.contains_key(&hwnd) {
            return Ok(0);
        }
        if pt_ptr == 0 {
            return Ok(0);
        }
        let (cx, cy, _, _) = self.window_client_screen_rect(hwnd);
        let mut buf = [0u8; 8];
        memory
            .read(pt_ptr, &mut buf)
            .map_err(|e| format!("{e:?}"))?;
        let x = i32::from_le_bytes(buf[0..4].try_into().unwrap());
        let y = i32::from_le_bytes(buf[4..8].try_into().unwrap());
        let (nx, ny) = if to_screen {
            (x.saturating_add(cx), y.saturating_add(cy))
        } else {
            (x.saturating_sub(cx), y.saturating_sub(cy))
        };
        if input_trace_enabled() {
            use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
            static CALLS: AtomicU64 = AtomicU64::new(0);
            static LAST_XY: AtomicI64 = AtomicI64::new(i64::MIN);
            let n = CALLS.fetch_add(1, Ordering::Relaxed);
            let packed = (i64::from(nx) << 32) | (ny as u32 as i64);
            let prev = LAST_XY.load(Ordering::Relaxed);
            let dx = nx.saturating_sub((prev >> 32) as i32).saturating_abs();
            let dy = ny.saturating_sub(prev as i32).saturating_abs();
            if n < 5 || prev == i64::MIN || dx > 24 || dy > 24 {
                LAST_XY.store(packed, Ordering::Relaxed);
                eprintln!(
                    "[win64-input] {} #{n} hwnd={hwnd:#x} ({x},{y}) -> ({nx},{ny}) origin=({cx},{cy})",
                    if to_screen {
                        "client_to_screen"
                    } else {
                        "screen_to_client"
                    }
                );
            }
        }
        buf[0..4].copy_from_slice(&nx.to_le_bytes());
        buf[4..8].copy_from_slice(&ny.to_le_bytes());
        memory.write(pt_ptr, &buf).map_err(|e| format!("{e:?}"))?;
        Ok(1)
    }

    pub fn post_quit_message(&mut self, exit_code: u64) {
        self.user.post_quit_message(exit_code);
    }

    pub fn post_quit_message_for_tid(&mut self, tid: u32, exit_code: u64) {
        self.user.post_quit_message_for_tid(tid, exit_code);
    }

    pub fn get_window_rect(
        &self,
        memory: &mut GuestAddressSpace,
        hwnd: u64,
        rect_ptr: u64,
    ) -> Result<u64, String> {
        let Some(w) = self.windows.get(&hwnd) else {
            return Ok(0);
        };
        if rect_ptr == 0 {
            return Ok(0);
        }
        let (sx, sy) = self.window_screen_origin(hwnd);
        let mut rect = [0u8; 16];
        rect[0..4].copy_from_slice(&sx.to_le_bytes());
        rect[4..8].copy_from_slice(&sy.to_le_bytes());
        rect[8..12].copy_from_slice(&(sx.saturating_add(w.width as i32)).to_le_bytes());
        rect[12..16].copy_from_slice(&(sy.saturating_add(w.height as i32)).to_le_bytes());
        memory
            .write(rect_ptr, &rect)
            .map_err(|e| format!("{e:?}"))?;
        Ok(1)
    }

    pub fn get_child_rect(
        &self,
        memory: &mut GuestAddressSpace,
        hwnd: u64,
        rect_ptr: u64,
    ) -> Result<u64, String> {
        let Some(w) = self.windows.get(&hwnd) else {
            return Ok(0);
        };
        if rect_ptr == 0 {
            return Ok(0);
        }
        let mut rect = [0u8; 16];
        rect[0..4].copy_from_slice(&w.x.to_le_bytes());
        rect[4..8].copy_from_slice(&w.y.to_le_bytes());
        rect[8..12].copy_from_slice(&(w.x.saturating_add(w.width as i32)).to_le_bytes());
        rect[12..16].copy_from_slice(&(w.y.saturating_add(w.height as i32)).to_le_bytes());
        memory
            .write(rect_ptr, &rect)
            .map_err(|e| format!("{e:?}"))?;
        Ok(1)
    }

    pub fn get_client_rect(
        &self,
        memory: &mut GuestAddressSpace,
        hwnd: u64,
        rect_ptr: u64,
    ) -> Result<u64, String> {
        let Some(w) = self.windows.get(&hwnd) else {
            return Ok(0);
        };
        if rect_ptr == 0 {
            return Ok(0);
        }
        let (_, _, cw, ch) = w.client_rect_screen();
        let mut rect = [0u8; 16];
        rect[8..12].copy_from_slice(&(cw as i32).to_le_bytes());
        rect[12..16].copy_from_slice(&(ch as i32).to_le_bytes());
        memory
            .write(rect_ptr, &rect)
            .map_err(|e| format!("{e:?}"))?;
        Ok(1)
    }

    pub fn window_from_point(&self, x: i32, y: i32) -> u64 {
        let contains = |w: &Window| {
            x >= w.x
                && y >= w.y
                && x < w.x.saturating_add(w.width as i32)
                && y < w.y.saturating_add(w.height as i32)
        };
        if self.presented_window != 0
            && let Some(w) = self.windows.get(&self.presented_window)
            && w.visible
            && contains(w)
        {
            return self.presented_window;
        }
        if let Some((&hwnd, _)) = self
            .windows
            .iter()
            .filter(|(h, w)| **h != self.desktop && w.visible && contains(w))
            .max_by_key(|(h, w)| (w.wndproc != 0, **h))
        {
            return hwnd;
        }
        self.desktop
    }

    pub fn child_window_from_point(&self, parent: u64, x: i32, y: i32) -> u64 {
        if !self.has_window(parent) {
            return 0;
        }
        if parent == self.desktop {
            return self.window_from_point(x, y);
        }
        let Some(w) = self.windows.get(&parent) else {
            return 0;
        };
        let (_, _, cw, ch) = w.client_rect_screen();
        if x >= 0 && y >= 0 && x < cw as i32 && y < ch as i32 {
            parent
        } else {
            0
        }
    }

    pub fn map_window_points(
        &self,
        memory: &mut GuestAddressSpace,
        hwnd_from: u64,
        hwnd_to: u64,
        points_ptr: u64,
        count: u32,
    ) -> Result<u64, String> {
        let origin = |hwnd: u64| {
            if hwnd == 0 || hwnd == self.desktop {
                (0i32, 0i32)
            } else {
                let (cx, cy, _, _) = self.window_client_screen_rect(hwnd);
                (cx, cy)
            }
        };
        let (fx, fy) = origin(hwnd_from);
        let (tx, ty) = origin(hwnd_to);
        let dx = fx.saturating_sub(tx);
        let dy = fy.saturating_sub(ty);
        if points_ptr != 0 {
            for i in 0..count {
                let addr = points_ptr.saturating_add(u64::from(i) * 8);
                let mut buf = [0u8; 8];
                memory.read(addr, &mut buf).map_err(|e| format!("{e:?}"))?;
                let px = i32::from_le_bytes(buf[0..4].try_into().unwrap()).saturating_add(dx);
                let py = i32::from_le_bytes(buf[4..8].try_into().unwrap()).saturating_add(dy);
                buf[0..4].copy_from_slice(&px.to_le_bytes());
                buf[4..8].copy_from_slice(&py.to_le_bytes());
                memory.write(addr, &buf).map_err(|e| format!("{e:?}"))?;
            }
        }
        let lo = u64::from((dx as i16) as u16);
        let hi = u64::from((dy as i16) as u16);
        Ok((hi << 16) | lo)
    }

    pub fn get_window_info(
        &self,
        memory: &mut GuestAddressSpace,
        hwnd: u64,
        info_ptr: u64,
    ) -> Result<u64, String> {
        let Some(w) = self.windows.get(&hwnd) else {
            return Ok(0);
        };
        if info_ptr == 0 {
            return Ok(0);
        }
        let mut buf = [0u8; 60];
        let (sx, sy) = self.window_screen_origin(hwnd);
        let right = sx.saturating_add(w.width as i32);
        let bottom = sy.saturating_add(w.height as i32);
        let (cx, cy, cw, ch) = self.window_client_screen_rect(hwnd);
        let cright = cx.saturating_add(cw as i32);
        let cbottom = cy.saturating_add(ch as i32);
        let style = w.style();
        let ex_style = w.ex_style();
        let (fl, _, _, fb) = window_frame_insets(style, ex_style, false);
        let status = u32::from(hwnd == self.active_window());
        buf[0..4].copy_from_slice(&60u32.to_le_bytes());
        buf[4..8].copy_from_slice(&sx.to_le_bytes());
        buf[8..12].copy_from_slice(&sy.to_le_bytes());
        buf[12..16].copy_from_slice(&right.to_le_bytes());
        buf[16..20].copy_from_slice(&bottom.to_le_bytes());
        buf[20..24].copy_from_slice(&cx.to_le_bytes());
        buf[24..28].copy_from_slice(&cy.to_le_bytes());
        buf[28..32].copy_from_slice(&cright.to_le_bytes());
        buf[32..36].copy_from_slice(&cbottom.to_le_bytes());
        buf[36..40].copy_from_slice(&style.to_le_bytes());
        buf[40..44].copy_from_slice(&ex_style.to_le_bytes());
        buf[44..48].copy_from_slice(&status.to_le_bytes());
        buf[48..52].copy_from_slice(&(fl.max(0) as u32).to_le_bytes());
        buf[52..56].copy_from_slice(&(fb.max(0) as u32).to_le_bytes());
        buf[58..60].copy_from_slice(&0x0500u16.to_le_bytes());
        memory.write(info_ptr, &buf).map_err(|e| format!("{e:?}"))?;
        Ok(1)
    }

    pub fn get_window_placement(
        &self,
        memory: &mut GuestAddressSpace,
        hwnd: u64,
        pl_ptr: u64,
    ) -> Result<u64, String> {
        let Some(w) = self.windows.get(&hwnd) else {
            return Ok(0);
        };
        if pl_ptr == 0 {
            return Ok(0);
        }
        let mut buf = [0u8; 44];
        let show_cmd: u32 = if w.visible { 1 } else { 0 };
        let neg1 = (-1i32).to_le_bytes();
        let right = w.x.saturating_add(w.width as i32);
        let bottom = w.y.saturating_add(w.height as i32);
        buf[0..4].copy_from_slice(&44u32.to_le_bytes());
        buf[8..12].copy_from_slice(&show_cmd.to_le_bytes());
        buf[12..16].copy_from_slice(&neg1);
        buf[16..20].copy_from_slice(&neg1);
        buf[20..24].copy_from_slice(&neg1);
        buf[24..28].copy_from_slice(&neg1);
        buf[28..32].copy_from_slice(&w.x.to_le_bytes());
        buf[32..36].copy_from_slice(&w.y.to_le_bytes());
        buf[36..40].copy_from_slice(&right.to_le_bytes());
        buf[40..44].copy_from_slice(&bottom.to_le_bytes());
        memory.write(pl_ptr, &buf).map_err(|e| format!("{e:?}"))?;
        Ok(1)
    }

    pub fn get_gui_thread_info(
        &self,
        memory: &mut GuestAddressSpace,
        _tid: u32,
        info_ptr: u64,
    ) -> Result<u64, String> {
        if info_ptr == 0 {
            return Ok(0);
        }
        let mut buf = [0u8; 72];
        buf[0..4].copy_from_slice(&72u32.to_le_bytes());
        buf[8..16].copy_from_slice(&self.active_window().to_le_bytes());
        buf[16..24].copy_from_slice(&self.focus_window().to_le_bytes());
        buf[24..32].copy_from_slice(&self.capture_window().to_le_bytes());
        memory.write(info_ptr, &buf).map_err(|e| format!("{e:?}"))?;
        Ok(1)
    }

    fn create_window(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u64, String> {
        self.create_window_encoded(memory, args, true)
    }

    fn create_window_encoded(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
        wide: bool,
    ) -> Result<u64, String> {
        let dimension = |raw: u64, default: u32| match raw as i32 {
            i32::MIN => default, // CW_USEDEFAULT
            n => n.max(1) as u32,
        };
        let coord = |raw: u64| match raw as i32 {
            i32::MIN => 0,
            n => n,
        };
        let ex_style = args[0];
        let style = args[3];
        let x = coord(args[4]);
        let y = coord(args[5]);
        let width = dimension(args[6], self.store.width);
        let height = dimension(args[7], self.store.height);
        let (wndproc, class_name) = if args[1] != 0 && args[1] < 0x10000 {
            let atom = args[1] as u16;
            let proc = self.classes.get(&atom).copied().unwrap_or(0);
            let name = self
                .class_display
                .get(&atom)
                .cloned()
                .unwrap_or_else(|| format!("#{atom}"));
            (proc, name)
        } else if args[1] >= 0x10000 {
            let raw = super::wine::message_string_cp(memory, args[1], wide, self.codepage)
                .filter(|s| !s.is_empty())
                .unwrap_or_default();
            let lower = raw.to_lowercase();
            let atom = self.class_names.get(&lower).copied();
            let proc = atom
                .and_then(|a| self.classes.get(&a).copied())
                .unwrap_or(0);
            let display = atom
                .and_then(|a| self.class_display.get(&a).cloned())
                .unwrap_or(raw);
            (proc, display)
        } else {
            (0, String::new())
        };
        let text = if args[2] >= 0x10000 {
            super::wine::message_string_cp(memory, args[2], wide, self.codepage).unwrap_or_default()
        } else {
            String::new()
        };
        let (fl, ft, fr, fb) = window_frame_insets(style as u32, ex_style as u32, false);
        let h_frame = (fl + fr).max(0) as u32;
        let v_frame = (ft + fb).max(0) as u32;
        let client_w = if width > h_frame {
            width - h_frame
        } else {
            width.max(1)
        };
        let client_h = if height > v_frame {
            height - v_frame
        } else {
            height.max(1)
        };
        let surface = self.store.create(
            client_w,
            client_h,
            false,
            PixelFormat::Bgra32,
            &mut guest_memory(memory),
        )?;
        let handle = self.handle();
        let mut longs = HashMap::new();
        longs.insert(-16, style);
        longs.insert(-20, ex_style);
        let visible = (style & 0x1000_0000) != 0;
        self.window_seq = self.window_seq.saturating_add(1);
        let created_us = self.window_seq;
        if input_trace_enabled() {
            eprintln!(
                "[win64-input] create_window hwnd={handle:#x} tid={} class={class_name:?} style={style:#x} ex={ex_style:#x} outer=({x},{y},{width}x{height}) client=({client_w}x{client_h}) visible={visible} has_proc={}",
                self.user.current_tid(),
                wndproc != 0
            );
        }
        self.windows.insert(
            handle,
            Window {
                last_size: None,
                owner_tid: self.user.current_tid(),
                surface,
                visible,
                paint_pending: true,
                paint_dc: None,
                x,
                y,
                width,
                height,
                wndproc,
                longs,
                props: HashMap::new(),
                parent: 0,
                owner: 0,
                class_name,
                text,
                font: 0,
                dialog_info: 0,
                children: Vec::new(),
                created_us,
                is_unicode: wide,
                check: 0,
                items: Vec::new(),
                selection: -1,
                range: None,
                value: 0,
            },
        );
        if visible && handle != self.desktop {
            self.user.set_focus_if_unset(handle);
            if (style & 0x4000_0000) == 0 && wndproc != 0 {
                self.post_activation_messages(handle);
            }
        }
        self.post_window_size(handle);
        Ok(handle)
    }

    fn factory(
        &mut self,
        memory: &mut GuestAddressSpace,
        out: u64,
        slots: &[FrontCall],
    ) -> Result<u64, String> {
        let object = self.create_object(memory, 0, slots)?;
        if out != 0 {
            write_u64(memory, out, object)?;
        }
        Ok(0)
    }

    pub(super) fn create_vtbl(
        &mut self,
        memory: &mut GuestAddressSpace,
        slots: &[FrontCall],
    ) -> Result<u64, String> {
        let vtbl = self.alloc_front_page(memory)?;
        for (index, call) in slots.iter().enumerate() {
            write_u64(memory, vtbl + index as u64 * 8, self.thunk(*call))?;
        }
        Ok(vtbl)
    }

    pub(super) fn create_object(
        &mut self,
        memory: &mut GuestAddressSpace,
        tag: u64,
        slots: &[FrontCall],
    ) -> Result<u64, String> {
        let vtbl = self.create_vtbl(memory, slots)?;
        let object = self.alloc_front_page(memory)?;
        write_u64(memory, object, vtbl)?;
        write_u64(memory, object + 8, tag)?;
        Ok(object)
    }

    // Keep front COM objects and vtables in their own 0x7d00_0000_0000 region,
    // separate from Wine's Unix ELF mappings at 0x7f00_0000_0000.
    fn alloc_front_page(&mut self, memory: &mut GuestAddressSpace) -> Result<u64, String> {
        loop {
            let page = self.page_handle() | 0x7d00_0000_0000;
            if memory.page_permissions(page).is_none() {
                map_write(memory, page, PAGE)?;
                return Ok(page);
            }
        }
    }

    fn query(&mut self, memory: &mut GuestAddressSpace, args: &[u64; 8]) -> Result<u64, String> {
        if args[2] != 0 {
            write_u64(memory, args[2], args[0])?;
        }
        Ok(0)
    }

    fn dd_create_surface(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u64, String> {
        let (width, height) = if args[1] != 0 {
            let width = read_i32(memory, args[1] + 12)?.unsigned_abs().max(1);
            let height = read_i32(memory, args[1] + 8)?.unsigned_abs().max(1);
            (width, height)
        } else {
            (64, 64)
        };
        let surface = self.store.create(
            width,
            height,
            false,
            PixelFormat::Bgra32,
            &mut guest_memory(memory),
        )?;
        let object = self.create_object(memory, u64::from(surface), DDS_VTBL)?;
        if args[2] != 0 {
            write_u64(memory, args[2], object)?;
        }
        Ok(0)
    }

    fn dd_surface_id(&self, memory: &GuestAddressSpace, object: u64) -> Option<u32> {
        if object == 0 {
            return None;
        }
        let id = u32::try_from(read_u64(memory, object.checked_add(8)?).ok()?).ok()?;
        self.store.get(id).map(|_| id)
    }

    fn surface_region(&self, memory: &GuestAddressSpace, id: u32, at: u64) -> Option<Rect> {
        let bounds = self.store.get(id)?.rect();
        if at == 0 {
            return Some(bounds);
        }
        let [l, t, r, b] = rect_words(memory, at).ok()?;
        if l < 0 || t < 0 || r <= l || b <= t || r as u32 > bounds.w || b as u32 > bounds.h {
            return None;
        }
        Some(Rect {
            x: l as u32,
            y: t as u32,
            w: (r - l) as u32,
            h: (b - t) as u32,
        })
    }

    fn dd_write_desc(
        &self,
        memory: &mut GuestAddressSpace,
        id: u32,
        out: u64,
        pixels: u64,
    ) -> Result<u64, String> {
        let Ok(len @ (120 | 136)) = read_i32(memory, out) else {
            return Ok(0x8007_0057);
        };
        let view = &self.store[id];
        // Existing software surfaces are system-memory RGB offscreen targets.
        // Both x64 SDK structures share these offsets; the v2 suffix is zero.
        let (r, g, b) = view.format.masks();
        let fields = [
            (0, len as u32),
            (4, 0x100f),
            (8, view.height),
            (12, view.width),
            (16, view.pitch),
            (80, 32),
            (84, 0x40),
            (92, view.format.bytes() * 8),
            (96, r),
            (100, g),
            (104, b),
            (112, 0x840),
        ];
        let mut desc = [0u8; 136];
        for (off, val) in fields {
            desc[off..off + 4].copy_from_slice(&val.to_le_bytes());
        }
        desc[40..48].copy_from_slice(&pixels.to_le_bytes());
        if memory.write(out, &desc[..len as usize]).is_err() {
            return Ok(0x8007_0057);
        }
        Ok(0)
    }

    fn dd_get_desc(&self, memory: &mut GuestAddressSpace, args: &[u64; 8]) -> Result<u64, String> {
        let Some(id) = self.dd_surface_id(memory, args[0]) else {
            return Ok(0x8007_0057);
        };
        if args[1] == 0 {
            return Ok(0x8007_0057);
        }
        self.dd_write_desc(memory, id, args[1], 0)
    }

    fn dd_lock(&mut self, memory: &mut GuestAddressSpace, args: &[u64; 8]) -> Result<u64, String> {
        let Some(id) = self.dd_surface_id(memory, args[0]) else {
            return Ok(0x8007_0057);
        };
        let flags = args[3] as u32;
        if args[2] == 0 || !matches!(read_i32(memory, args[2]), Ok(120 | 136)) || args[4] != 0 {
            return Ok(0x8007_0057);
        }
        if flags & !(0x31 | 0x800 | 0x2000 | 0x4000) != 0 {
            return Ok(0x8000_4001);
        }
        if self.store[id].locked.is_some() {
            return Ok(0x8876_01ae);
        }
        let Some(rect) = self.surface_region(memory, id, args[1]) else {
            return Ok(0x8007_0057);
        };
        let readonly = flags & 0x10 != 0;
        let access = if readonly {
            Access::Read
        } else {
            Access::Write
        };
        let pixels = self
            .store
            .cpu_access(id, rect, access, &mut guest_memory(memory))?
            .row(rect.x, rect.y);
        let hr = self.dd_write_desc(memory, id, args[2], pixels)?;
        if hr == 0 {
            self.store.get_mut(id).unwrap().locked = Some((rect, readonly));
            self.store.stats.locks += 1;
        }
        Ok(hr)
    }

    fn dd_unlock(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u64, String> {
        let Some(id) = self.dd_surface_id(memory, args[0]) else {
            return Ok(0x8007_0057);
        };
        let Some((rect, readonly)) = self.store[id].locked else {
            return Ok(0x8876_0248);
        };
        if args[1] != 0
            && args[1] != self.store[id].row(rect.x, rect.y)
            && self.surface_region(memory, id, args[1]) != Some(rect)
        {
            return Ok(0x8007_0057);
        }
        let s = self.store.get_mut(id).unwrap();
        s.locked = None;
        if !readonly {
            s.version += 1;
        }
        self.store.stats.unlocks += 1;
        Ok(0)
    }

    fn dd_blt(&mut self, memory: &mut GuestAddressSpace, args: &[u64; 8]) -> Result<u64, String> {
        const INVALID: u64 = 0x8007_0057;
        const INVALID_RECT: u64 = 0x8876_0096;
        const UNSUPPORTED: u64 = 0x8000_4001;
        const COLOR_FILL: u32 = 0x400;
        let flags = args[4] as u32;
        // The software command completes synchronously. Other effects are not implemented.
        if flags & !(COLOR_FILL | 0x200 | 0x0100_0000 | 0x0800_0000) != 0 {
            return Ok(UNSUPPORTED);
        }
        let mut fx = [0u8; 128]; // Win64 DDBLTFX
        if args[5] != 0 {
            if memory.read(args[5], &mut fx).is_err() || fx[0..4] != 128u32.to_le_bytes() {
                return Ok(INVALID);
            }
        } else if flags & COLOR_FILL != 0 {
            return Ok(INVALID);
        }
        let mut targets = [BltSurface {
            id: 0,
            rect: Rect::default(),
            memory: MemoryClass::System,
        }; 2];
        let n = if flags & COLOR_FILL != 0 { 1 } else { 2 };
        for (i, t) in targets.iter_mut().enumerate().take(n) {
            let obj = args[2 * i];
            let rect = args[2 * i + 1];
            let Some(id) = self.dd_surface_id(memory, obj) else {
                return Ok(INVALID);
            };
            let Some(r) = self.surface_region(memory, id, rect) else {
                return Ok(INVALID_RECT);
            };
            *t = BltSurface {
                id,
                rect: r,
                memory: MemoryClass::System,
            };
        }
        if targets[..n]
            .iter()
            .any(|t| self.store[t.id].locked.is_some())
        {
            return Ok(0x8876_01ae); // DDERR_SURFACEBUSY
        }
        let op = if flags & COLOR_FILL != 0 {
            Blt::Fill(u32::from_le_bytes(fx[104..108].try_into().unwrap()))
        } else {
            Blt::Copy {
                source: targets[1],
                mirror: [false; 2],
                key: None,
            }
        };
        match self.store.blt(targets[0], op, &mut guest_memory(memory)) {
            Ok(_) => Ok(0),
            Err(BltFailure::Storage(e)) => Err(e),
            Err(BltFailure::Rule(BltError::InvalidRect)) => Ok(INVALID_RECT),
            Err(BltFailure::Rule(BltError::InvalidArgument)) => Ok(INVALID),
            Err(BltFailure::Rule(_)) => Ok(UNSUPPORTED),
        }
    }

    fn release_d3d_factory(&mut self, factory: u64) -> u64 {
        let Some(refs) = self.d3d_factories.get_mut(&factory) else {
            return 0;
        };
        *refs -= 1;
        let refs = *refs;
        if refs == 0 {
            self.d3d_factories.remove(&factory);
        }
        u64::from(refs)
    }

    fn d3d_factory_call(
        &mut self,
        call: FrontCall,
        memory: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        use FrontCall::*;
        let live = self.d3d_factories.contains_key(&a[0]);
        match call {
            D3dAdapterCount => Ok(u64::from(live)),
            D3dAdapterMonitor => Ok(if live && a[1] as u32 == 0 { 0x10001 } else { 0 }),
            // The software frontend exposes only its existing virtual desktop mode;
            // do not advertise fullscreen display modes or unavailable formats.
            D3dAdapterModeCount => Ok(u64::from(live && a[1] == 0 && a[2] == 22)),
            D3dAdapterDisplayMode | D3dEnumAdapterModes => {
                let enumerate = call == D3dEnumAdapterModes;
                let out = if enumerate { a[4] } else { a[2] };
                if !live || a[1] != 0 || out == 0 || (enumerate && (a[2] != 22 || a[3] != 0)) {
                    return Ok(D3DERR_INVALIDCALL);
                }
                self.write_virtual_display_mode(memory, out)
            }
            D3dGetDeviceCaps => {
                if !live || a[1] as u32 != 0 || a[2] as u32 != 1 {
                    return Ok(D3DERR_INVALIDCALL);
                }
                Ok(Self::write_d3d_device_caps(memory, a[3]))
            }
            D3dQuery => {
                if !live || a[1] == 0 || a[2] == 0 {
                    return Ok(0x8000_4003);
                }
                let mut iid = [0; 16];
                memory.read(a[1], &mut iid).map_err(|e| format!("{e:?}"))?;
                let known = matches!(
                    iid,
                    [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46]
                        | [
                            0xca, 0xcb, 0xbd, 0x81, 0xd4, 0x64, 0x6d, 0x42, 0xae, 0x8d, 0xad, 1,
                            0x47, 0xf4, 0x27, 0x5c
                        ]
                );
                write_u64(memory, a[2], if known { a[0] } else { 0 })?;
                if !known {
                    return Ok(0x8000_4002);
                }
                let refs = self.d3d_factories.get_mut(&a[0]).unwrap();
                *refs = refs.saturating_add(1);
                Ok(0)
            }
            D3dAddRef => Ok(self.d3d_factories.get_mut(&a[0]).map_or(0, |r| {
                *r = r.saturating_add(1);
                u64::from(*r)
            })),
            D3dRelease => Ok(self.release_d3d_factory(a[0])),
            _ => unreachable!(),
        }
    }

    // Keep these probes strictly within the operations the Win64 fronts
    // implement; the richer Win32 D3D9 resource/usage matrix is not applicable.
    fn d3d_check_capability(
        &self,
        call: FrontCall,
        memory: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> u64 {
        use FrontCall::*;
        let word = |i: usize| a[i] as u32;
        if !self.d3d_factories.contains_key(&a[0]) || word(1) != 0 {
            return D3DERR_INVALIDCALL;
        }
        if word(2) != 1 {
            return if call == D3dCheckDeviceMultiSampleType {
                D3DERR_INVALIDDEVICE
            } else {
                D3DERR_INVALIDCALL
            };
        }
        let supported = match call {
            D3dCheckDeviceType => {
                word(3) == D3DFMT_X8R8G8B8
                    && ((word(5) != 0 && (word(4) == D3DFMT_UNKNOWN || d3d_color_format(word(4))))
                        || (word(5) == 0 && word(4) == D3DFMT_X8R8G8B8))
            }
            D3dCheckDeviceFormat => {
                if word(6) == D3DFMT_UNKNOWN {
                    return D3DERR_INVALIDCALL;
                }
                let usage = word(4);
                let rtype = word(5);
                let fmt = word(6);
                let usage_ok = usage & !(1 | 0x200) == 0; // plain, RENDERTARGET, DYNAMIC
                word(3) == D3DFMT_X8R8G8B8
                    && ((usage == 2 && rtype == 1 && fmt == d3d9_swapchain::D3DFMT_D16)
                        || (usage_ok
                            && matches!(rtype, 1 | 3)
                            && (d3d_offscreen_format(fmt).is_some()
                                || matches!(fmt, 21 | 22 | 23 | 25 | 28))))
            }
            D3dCheckDeviceMultiSampleType => {
                if word(5) > 16 {
                    return D3DERR_INVALIDCALL;
                }
                let supported = word(4) != 0 && word(5) == 0 && d3d_color_format(word(3));
                if supported && a[6] != 0 && memory.write(a[6], &1u32.to_le_bytes()).is_err() {
                    return D3DERR_INVALIDCALL;
                }
                supported
            }
            D3dCheckDepthStencilMatch => {
                word(3) == D3DFMT_X8R8G8B8
                    && d3d_color_format(word(4))
                    && word(5) == d3d9_swapchain::D3DFMT_D16
            }
            D3dCheckDeviceFormatConversion => d3d_stretch_formats(word(3), word(4)),
            _ => unreachable!(),
        };
        if supported { 0 } else { D3DERR_NOTAVAILABLE }
    }

    // Both interfaces report the same single adapter. Reuse the shared ABI
    // layout, but do not copy the Win32 renderer's texture/draw/shader caps.
    fn write_d3d_device_caps(memory: &mut GuestAddressSpace, out: u64) -> u64 {
        use std::mem::{offset_of, size_of};
        let mut caps = [0u8; size_of::<D3DCAPS9>()];
        let fields = [
            (offset_of!(D3DCAPS9, DeviceType), 1u32),   // D3DDEVTYPE_HAL
            (offset_of!(D3DCAPS9, Caps2), 0x2000_0000), // D3DCAPS2_DYNAMICTEXTURES
            (offset_of!(D3DCAPS9, PresentationIntervals), 0x8000_0001),
            (
                offset_of!(D3DCAPS9, DevCaps),
                0x0001_0000 | 0x0000_0040 | 0x0000_0800,
            ), // HWTRANSFORMANDLIGHT | DRAWPRIMTLVERTEX | TEXTURENONLOCALVIDMEM
            (
                offset_of!(D3DCAPS9, PrimitiveMiscCaps),
                0x0000_0010 | 0x0000_0020 | 0x0000_0040,
            ),
            (offset_of!(D3DCAPS9, RasterCaps), 0x0100_0000), // SCISSORTEST
            (offset_of!(D3DCAPS9, SrcBlendCaps), 0x0000_1fff),
            (offset_of!(D3DCAPS9, DestBlendCaps), 0x0000_1fff),
            (offset_of!(D3DCAPS9, AlphaCmpCaps), 0x0000_00ff),
            (
                offset_of!(D3DCAPS9, TextureCaps),
                0x0000_0001 | 0x0000_0002 | 0x0000_0004 | 0x0000_0040,
            ), // PERSPECTIVE | POW2 | ALPHA | NONPOW2CONDITIONAL
            (offset_of!(D3DCAPS9, TextureFilterCaps), 0x0303_0300),
            (offset_of!(D3DCAPS9, TextureAddressCaps), 0x0000_003f),
            (offset_of!(D3DCAPS9, MaxTextureWidth), 4096),
            (offset_of!(D3DCAPS9, MaxTextureHeight), 4096),
            (offset_of!(D3DCAPS9, MaxTextureRepeat), 4096),
            (offset_of!(D3DCAPS9, MaxTextureAspectRatio), 4096),
            (offset_of!(D3DCAPS9, MaxAnisotropy), 1),
            (offset_of!(D3DCAPS9, MaxTextureBlendStages), 8),
            (offset_of!(D3DCAPS9, MaxSimultaneousTextures), 8),
            (offset_of!(D3DCAPS9, MaxActiveLights), 8),
            (offset_of!(D3DCAPS9, MaxVertexBlendMatrices), 4),
            (offset_of!(D3DCAPS9, MaxPrimitiveCount), 65535),
            (offset_of!(D3DCAPS9, MaxVertexIndex), 65535),
            (offset_of!(D3DCAPS9, MaxStreams), 4),
            (offset_of!(D3DCAPS9, MaxStreamStride), 256),
            // Fixed-function FVF draws only: do not advertise Shader Model 2.0
            // while Create*Shader still rejects programmable bytecode.
            (offset_of!(D3DCAPS9, VertexShaderVersion), 0u32),
            (offset_of!(D3DCAPS9, MaxVertexShaderConst), 0),
            (offset_of!(D3DCAPS9, PixelShaderVersion), 0),
            (offset_of!(D3DCAPS9, NumberOfAdaptersInGroup), 1),
            (offset_of!(D3DCAPS9, NumSimultaneousRTs), 1),
            (offset_of!(D3DCAPS9, StretchRectFilterCaps), 0x0100_0100),
        ];
        for (offset, value) in fields {
            caps[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        if out == 0 || memory.write(out, &caps).is_err() {
            D3DERR_INVALIDCALL
        } else {
            0
        }
    }

    fn write_virtual_display_mode(
        &self,
        memory: &mut GuestAddressSpace,
        out: u64,
    ) -> Result<u64, String> {
        let fields = [self.store.width, self.store.height, 60, D3DFMT_X8R8G8B8];
        let mut mode = [0; 16];
        for (field, value) in mode.as_chunks_mut::<4>().0.iter_mut().zip(fields) {
            field.copy_from_slice(&value.to_le_bytes());
        }
        if out == 0 || memory.write(out, &mode).is_err() {
            return Ok(D3DERR_INVALIDCALL);
        }
        Ok(0)
    }

    fn dev_metadata(
        &mut self,
        call: FrontCall,
        memory: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        let Some(device) = self.d3d_devices.get(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        match call {
            FrontCall::DevGetDirect3D => {
                if a[1] == 0 || memory.write(a[1], &device.factory.to_le_bytes()).is_err() {
                    return Ok(D3DERR_INVALIDCALL);
                }
                // The device already owns one reference. Each returned interface
                // owns an additional caller reference, as on the Win32 front.
                let refs = self.d3d_factories.get_mut(&device.factory).unwrap();
                *refs = refs.saturating_add(1);
                Ok(0)
            }
            FrontCall::DevGetDeviceCaps => Ok(Self::write_d3d_device_caps(memory, a[1])),
            FrontCall::DevGetDisplayMode => {
                if a[1] as u32 != 0 || a[2] == 0 {
                    return Ok(D3DERR_INVALIDCALL);
                }
                if !device.windowed {
                    return Ok(0x8000_4001); // no exclusive display-mode switching
                }
                self.write_virtual_display_mode(memory, a[2])
            }
            FrontCall::DevGetCreationParameters => {
                // Win64 D3DDEVICE_CREATION_PARAMETERS: adapter and type,
                // 64-bit focus HWND, behavior flags, and trailing alignment.
                let mut raw = [0u8; 24];
                raw[4..8].copy_from_slice(&1u32.to_le_bytes()); // HAL
                raw[8..16].copy_from_slice(&device.focus.to_le_bytes());
                raw[16..20].copy_from_slice(&device.behavior_flags.to_le_bytes());
                if a[1] == 0 || memory.write(a[1], &raw).is_err() {
                    return Ok(D3DERR_INVALIDCALL);
                }
                Ok(0)
            }
            _ => unreachable!(),
        }
    }

    fn release_device(&mut self, object: u64) -> u64 {
        let Some(d) = self.d3d_devices.get_mut(&object) else {
            return 0;
        };
        d.refs -= 1;
        let refs = d.refs;
        if refs == 0 {
            let surface = d.backbuffer;
            let factory = d.factory;
            if let Some(chain) = d.swap_chain {
                self.d3d_chains.remove(&chain);
            }
            self.d3d_devices.remove(&object);
            self.release_d3d_factory(factory);
            if let Some(id) = surface {
                self.store.delete(id);
            }
        }
        u64::from(refs)
    }

    fn create_d3d9_device_object(&mut self, memory: &mut GuestAddressSpace) -> Result<u64, String> {
        let object = self.create_object(memory, 0xd3de, DEV_VTBL)?;
        let vtbl = read_u64(memory, object)?;
        // The dense prefix ends at GetViewport. Populate only known sparse
        // state and draw slots; other signatures remain untouched.
        for (slot, call) in [
            (57, FrontCall::DevSetRenderState),
            (58, FrontCall::DevGetRenderState),
            (64, FrontCall::DevGetTexture),
            (65, FrontCall::DevSetTexture),
            (66, FrontCall::DevGetTextureStageState),
            (67, FrontCall::DevSetTextureStageState),
            (68, FrontCall::DevGetSamplerState),
            (69, FrontCall::DevSetSamplerState),
            (75, FrontCall::DevSetScissor),
            (76, FrontCall::DevGetScissor),
            (81, FrontCall::DevDrawPrimitive),
            (82, FrontCall::DevDrawIndexedPrimitive),
            (83, FrontCall::DevDrawPrimitiveUp),
            (84, FrontCall::DevDrawIndexedPrimitiveUp),
            (86, FrontCall::DevCreateVertexDeclaration),
            (87, FrontCall::DevSetVertexDeclaration),
            (88, FrontCall::DevGetVertexDeclaration),
            (89, FrontCall::DevSetFvf),
            (90, FrontCall::DevGetFvf),
            (91, FrontCall::DevCreateVertexShader),
            (92, FrontCall::DevSetVertexShader),
            (93, FrontCall::DevGetVertexShader),
            (94, FrontCall::ReturnZero),
            (100, FrontCall::DevSetStreamSource),
            (101, FrontCall::DevGetStreamSource),
            (104, FrontCall::DevSetIndices),
            (105, FrontCall::DevGetIndices),
            (106, FrontCall::DevCreatePixelShader),
            (107, FrontCall::DevSetPixelShader),
            (108, FrontCall::DevGetPixelShader),
            (109, FrontCall::ReturnZero),
            (121, FrontCall::DevPresent),
            (125, FrontCall::ReturnZero),
            (126, FrontCall::ReturnZero),
            (127, FrontCall::ReturnZero),
            (132, FrontCall::DevReset),
        ] {
            write_u64(memory, vtbl + 8 * slot, self.thunk(call))?;
        }
        let unsupported = self.thunk(FrontCall::NotImplemented);
        for &slot in DEV_UNSUPPORTED_DRAW_SLOTS {
            write_u64(memory, vtbl + 8 * slot, unsupported)?;
        }
        Ok(object)
    }

    fn create_d3d_device(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u64, String> {
        if args[6] == 0 {
            return Ok(D3DERR_INVALIDCALL);
        }
        write_u64(memory, args[6], 0)?;
        if !self.d3d_factories.contains_key(&args[0]) || args[1] != 0 || args[2] != 1 {
            return Ok(D3DERR_INVALIDCALL);
        }
        if args[5] == 0 {
            return Ok(D3DERR_INVALIDCALL);
        }
        // D3DPRESENT_PARAMETERS (Win64): width, height, later the HWND and Windowed.
        let mut pp = [0u8; 44];
        memory
            .read(args[5], &mut pp)
            .map_err(|e| format!("{e:?}"))?;
        let color_format = match u32::from_le_bytes(pp[8..12].try_into().unwrap()) {
            D3DFMT_UNKNOWN => D3DFMT_X8R8G8B8,
            format if d3d_color_format(format) => format,
            _ => return Ok(D3DERR_INVALIDCALL),
        };
        let Some((hwnd, width, height)) = self.presentation_extent(&pp, args[3]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let word = |i: usize| u32::from_le_bytes(pp[i..i + 4].try_into().unwrap());
        let copy_swap = word(24) == 3;
        if copy_swap
            && (word(40) == 0
                || word(12) > 1
                || word(16) != 0
                || word(20) != 0
                || !self.windows.contains_key(&hwnd))
        {
            return Ok(D3DERR_INVALIDCALL);
        }
        // Older creation paths accept more than Reset supports. Never invent
        // presentation parameters for an unsupported or incomplete configuration.
        let mut entire = [0; 64];
        entire[..44].copy_from_slice(&pp);
        let present_parameters = args[5]
            .checked_add(44)
            .and_then(|tail| memory.read(tail, &mut entire[44..]).ok())
            .and_then(|()| {
                d3d9_swapchain::effective_parameters(&entire, width, height, color_format, hwnd)
            });
        // Never silently downgrade an explicit lockable request to an
        // ordinary backbuffer when its configuration is outside our subset.
        if d3d9_swapchain::lockable(&entire) && present_parameters.is_none() {
            return Ok(D3DERR_INVALIDCALL);
        }
        let depth = match d3d9_swapchain::Depth16::allocate(&entire, width, height) {
            Ok(depth) => depth,
            Err(hr) => return Ok(hr),
        };
        let backbuffer = self.alloc_d3d9_backbuffer(
            memory,
            width,
            height,
            depth.is_some(),
            d3d9_swapchain::lockable(&entire),
            copy_swap,
        )?;
        let object = match self.create_d3d9_device_object(memory) {
            Ok(obj) => obj,
            Err(error) => {
                self.store.delete(backbuffer);
                return Err(error);
            }
        };
        if let Err(error) = write_u64(memory, args[6], object) {
            self.store.delete(backbuffer);
            return Err(error);
        }
        self.d3d_devices.insert(
            object,
            D3dDevice {
                in_scene: false,
                factory: args[0],
                copy_swap,
                focus: args[3],
                behavior_flags: args[4] as u32,
                windowed: word(40) != 0,
                color_format,
                backbuffer_object: None,
                swap_chain: None,
                present_parameters,
                backbuffer: Some(backbuffer),
                current_rt: None,
                viewport: self.store[backbuffer].rect(),
                scissor: self.store[backbuffer].rect(),
                scissor_enabled: false,
                depth_range: [0.0f32.to_bits(), 1.0f32.to_bits()],
                depth,
                hwnd,
                refs: 1,
                render_states: HashMap::new(),
                textures: [None; 8],
                stage_states: HashMap::new(),
                sampler_states: HashMap::new(),
                transforms: HashMap::new(),
                fvf: 0,
                vertex_decl: 0,
                streams: [(0, 0, 0); 4],
                indices: 0,
                vertex_shader: 0,
                pixel_shader: 0,
            },
        );
        let refs = self.d3d_factories.get_mut(&args[0]).unwrap();
        *refs = refs.saturating_add(1);
        Ok(0)
    }

    fn presentation_extent(&self, pp: &[u8], focus: u64) -> Option<(u64, u32, u32)> {
        let mut width = u32::from_le_bytes(pp[0..4].try_into().unwrap());
        let mut height = u32::from_le_bytes(pp[4..8].try_into().unwrap());
        let device_hwnd = u64::from_le_bytes(pp[32..40].try_into().unwrap());
        let hwnd = if device_hwnd == 0 { focus } else { device_hwnd };
        if width == 0 || height == 0 {
            let window = self.windows.get(&hwnd)?;
            if pp[40..44] == [0; 4] {
                return None;
            }
            let client = &self.store[window.surface];
            if width == 0 {
                width = client.width;
            }
            if height == 0 {
                height = client.height;
            }
        }
        if adv_device::surface::size(width, height).is_err() {
            return None;
        }
        Some((hwnd, width, height))
    }

    fn dev_reset(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u64, String> {
        // A referenced default-pool surface must be released before Reset.
        if self.has_default_surface(args[0]) {
            return Ok(D3DERR_INVALIDCALL);
        }
        let Some(d) = self.d3d_devices.get_mut(&args[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let focus = d.focus;
        // Drop the previous implicit chain first: resizing may need the same surface arena.
        d.depth = None;
        if let Some(old) = d.backbuffer.take() {
            self.store.delete(old);
        }
        if args[1] == 0 {
            return Ok(D3DERR_INVALIDCALL);
        }
        let mut pp = [0u8; 64];
        memory
            .read(args[1], &mut pp)
            .map_err(|e| format!("{e:?}"))?;
        let word = |i: usize| u32::from_le_bytes(pp[i..i + 4].try_into().unwrap());
        let Some((hwnd, w, h)) = self.presentation_extent(&pp, focus) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let color_format = match word(8) {
            D3DFMT_UNKNOWN => D3DFMT_X8R8G8B8,
            format if d3d_color_format(format) => format,
            _ => return Ok(D3DERR_INVALIDCALL),
        };
        let Some(present_parameters) =
            d3d9_swapchain::effective_parameters(&pp, w, h, color_format, hwnd)
        else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let copy_swap = word(24) == 3;
        if copy_swap && !self.windows.contains_key(&hwnd) {
            return Ok(D3DERR_INVALIDCALL);
        }
        let depth = match d3d9_swapchain::Depth16::allocate(&pp, w, h) {
            Ok(depth) => depth,
            Err(hr) => return Ok(hr),
        };
        let buffer = match self.alloc_d3d9_backbuffer(
            memory,
            w,
            h,
            depth.is_some(),
            d3d9_swapchain::lockable(&pp),
            copy_swap,
        ) {
            Ok(id) => id,
            Err(e) if e == "surface arena exhausted" => return Ok(0x8876_017c),
            Err(e) => return Err(e),
        };
        // Reset clears width, height, format (in windowed mode) and count on return.
        if let Err(error) = memory.write(args[1], &[0; 16]) {
            self.store.delete(buffer);
            return Err(format!("{error:?}"));
        }
        let d = self.d3d_devices.get_mut(&args[0]).unwrap();
        d.color_format = color_format;
        d.backbuffer = Some(buffer);
        d.depth = depth;
        d.in_scene = false; // a successful Reset discards scene state
        d.viewport = self.store[buffer].rect();
        d.scissor = self.store[buffer].rect();
        d.scissor_enabled = false;
        d.depth_range = [0f32.to_bits(), 1f32.to_bits()];
        d.hwnd = hwnd;
        d.present_parameters = Some(present_parameters);
        d.windowed = true;
        d.copy_swap = copy_swap;
        Ok(0)
    }

    fn dev_viewport(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
        call: FrontCall,
    ) -> Result<u64, String> {
        let Some(device) = self.d3d_devices.get_mut(&args[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let Some(target) = device.backbuffer else {
            return Ok(D3DERR_DEVICELOST);
        };
        if args[1] == 0 {
            return Ok(D3DERR_INVALIDCALL);
        }
        if call == FrontCall::DevGetViewport {
            let r = device.viewport;
            let words = [
                r.x,
                r.y,
                r.w,
                r.h,
                device.depth_range[0],
                device.depth_range[1],
            ];
            let mut raw = [0; 24];
            for (bytes, word) in raw.as_chunks_mut::<4>().0.iter_mut().zip(words) {
                bytes.copy_from_slice(&word.to_le_bytes());
            }
            memory.write(args[1], &raw).map_err(|e| format!("{e:?}"))?;
        } else {
            let mut raw = [0; 24];
            memory
                .read(args[1], &mut raw)
                .map_err(|e| format!("{e:?}"))?;
            let word = |i: usize| u32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap());
            let r = Rect {
                x: word(0),
                y: word(1),
                w: word(2),
                h: word(3),
            };
            let min = f32::from_bits(word(4));
            let max = f32::from_bits(word(5));
            if r.empty()
                || r.clipped(self.store[target].rect()) != r
                || !(0.0..=1.0).contains(&min)
                || !(min..=1.0).contains(&max)
            {
                return Ok(D3DERR_INVALIDCALL);
            }
            device.viewport = r;
            device.depth_range = [word(4), word(5)];
        }
        Ok(0)
    }

    // Subset of the Win32 fixed state contract: no other render states are
    // modeled. This mask affects color clears, not Present or surface copies.
    fn dev_scissor(
        &mut self,
        call: FrontCall,
        memory: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        let Some(d) = self.d3d_devices.get_mut(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let Some(target) = d.backbuffer else {
            return Ok(D3DERR_DEVICELOST);
        };
        match call {
            FrontCall::DevSetRenderState | FrontCall::DevGetRenderState => {
                let state = a[1] as u32;
                if state == 174 {
                    // D3DRS_SCISSORTESTENABLE
                    if call == FrontCall::DevSetRenderState {
                        d.scissor_enabled = match a[2] as u32 {
                            0 => false,
                            1 => true,
                            _ => return Ok(D3DERR_INVALIDCALL),
                        };
                        d.render_states.insert(state, a[2] as u32);
                    } else if a[2] == 0
                        || memory
                            .write(a[2], &u32::from(d.scissor_enabled).to_le_bytes())
                            .is_err()
                    {
                        return Ok(D3DERR_INVALIDCALL);
                    }
                } else if call == FrontCall::DevSetRenderState {
                    d.render_states.insert(state, a[2] as u32);
                } else {
                    let val = d.render_states.get(&state).copied().unwrap_or(0);
                    if a[2] == 0 || memory.write(a[2], &val.to_le_bytes()).is_err() {
                        return Ok(D3DERR_INVALIDCALL);
                    }
                }
            }
            FrontCall::DevSetScissor => {
                let Ok([l, t, r, b]) = rect_words(memory, a[1]) else {
                    return Ok(D3DERR_INVALIDCALL);
                };
                // D3D9 bounds the scissor by the target, not by the viewport.
                // The legacy Win32 front also accepts larger rectangles; this
                // Win64 subset only stores rectangles valid for this target.
                let surface = &self.store[target];
                if a[1] == 0
                    || l < 0
                    || t < 0
                    || r <= l
                    || b <= t
                    || r as u32 > surface.width
                    || b as u32 > surface.height
                {
                    return Ok(D3DERR_INVALIDCALL);
                }
                d.scissor = Rect {
                    x: l as u32,
                    y: t as u32,
                    w: (r - l) as u32,
                    h: (b - t) as u32,
                };
            }
            FrontCall::DevGetScissor => {
                let r = d.scissor;
                let mut data = [0; 16];
                for (dst, value) in
                    data.as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip([r.x, r.y, r.x + r.w, r.y + r.h])
                {
                    dst.copy_from_slice(&value.to_le_bytes());
                }
                if a[1] == 0 || memory.write(a[1], &data).is_err() {
                    return Ok(D3DERR_INVALIDCALL);
                }
            }
            _ => unreachable!(),
        }
        Ok(0)
    }

    fn dev_clear(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u64, String> {
        let Some(device) = self.d3d_devices.get_mut(&args[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let Some(surface) = device.current_rt.or(device.backbuffer) else {
            return Ok(D3DERR_DEVICELOST);
        };
        if self.store[surface].locked.is_some() {
            return Ok(D3DERR_INVALIDCALL);
        }
        let viewport = if device.scissor_enabled {
            device.viewport.clipped(device.scissor)
        } else {
            device.viewport
        };
        let count = args[1] as u32;
        let color = args[4] as u32;
        let flags = args[3] as u32;
        let z = f32::from_bits(args[5] as u32);
        if (count == 0) != (args[2] == 0)
            || flags == 0
            || flags & !3 != 0
            || (flags & 2 != 0 && (device.depth.is_none() || !(0.0..=1.0).contains(&z)))
        {
            return Ok(D3DERR_INVALIDCALL);
        }
        let rects = if count == 0 {
            vec![viewport]
        } else {
            let mut rects = Vec::new();
            for i in 0..count {
                let address = args[2]
                    .checked_add(u64::from(i) * 16)
                    .ok_or("D3DRECT array overflow")?;
                let [left, top, right, bottom] = rect_words(memory, address)?;
                let (x, y) = (left.max(0) as u32, top.max(0) as u32);
                rects.push(
                    Rect {
                        x,
                        y,
                        w: (right.max(0) as u32).saturating_sub(x),
                        h: (bottom.max(0) as u32).saturating_sub(y),
                    }
                    .clipped(viewport),
                );
            }
            rects
        };
        #[cfg(feature = "gpu")]
        if let Some(target) = self.store.native_target(surface) {
            if !self.init_d3d9_gpu() {
                return Err("D3D9 GPU unavailable".into());
            }
            let mut gpu = self.d3d9_gpu.as_ref().unwrap().borrow_mut();
            let clear_color = (flags & 1 != 0).then(|| Self::argb_to_f64_rgba(color));
            let clear_depth = (flags & 2 != 0 && target.depth().is_some()).then_some(z);
            for rect in rects.into_iter().filter(|rect| !rect.empty()) {
                if clear_color.is_some() || clear_depth.is_some() {
                    gpu.clear_region(&target, rect, clear_color, clear_depth, None)
                        .map_err(|e| e.to_string())?;
                }
            }
            return Ok(0);
        }
        for rect in rects.into_iter().filter(|rect| !rect.empty()) {
            if flags & 1 != 0 {
                self.store
                    .fill_raw(surface, rect, color, &mut guest_memory(memory))?;
            }
            if flags & 2 != 0 {
                device.depth.as_mut().unwrap().clear(rect, z);
            }
        }
        Ok(0)
    }

    fn dev_present(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u64, String> {
        let Some(device) = self.d3d_devices.get(&args[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        // Device and implicit-chain Present both arrive here. Its single
        // backbuffer is always the current render target, so the additional-
        // chain exception to the D3D9 in-scene Present rule cannot apply.
        if device.in_scene && device.backbuffer.is_some() {
            return Ok(D3DERR_INVALIDCALL);
        }
        let device_hwnd = device.hwnd;
        let copy_swap = device.copy_swap;
        if (args[3] != 0 && args[3] != device_hwnd) || args[4] != 0 {
            return Ok(D3DERR_INVALIDCALL);
        }
        let Some(surface) = device.backbuffer else {
            return Ok(D3DERR_DEVICELOST);
        };
        if self.store[surface].locked.is_some() {
            return Ok(D3DERR_INVALIDCALL);
        }
        let present = if copy_swap {
            let Some(window) = self.windows.get(&device_hwnd) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            let target = window.surface;
            let src = self.store[surface].rect();
            let dst = self.store[target].rect();
            let edges = |at, bounds: Rect| -> Result<[i32; 4], String> {
                if at == 0 {
                    Ok([0, 0, bounds.w as i32, bounds.h as i32])
                } else {
                    rect_words(memory, at)
                }
            };
            let source = edges(args[1], src)?;
            let destination = edges(args[2], dst)?;
            let extent = |r: [i32; 4]| {
                (
                    i64::from(r[2]) - i64::from(r[0]),
                    i64::from(r[3]) - i64::from(r[1]),
                )
            };
            let (sw, sh) = extent(source);
            let (dw, dh) = extent(destination);
            if sw <= 0 || sh <= 0 || dw <= 0 || dh <= 0 {
                return Ok(D3DERR_INVALIDCALL);
            }
            #[cfg(feature = "gpu")]
            if self.is_native_surface(surface) {
                if args[1] == 0
                    && args[2] == 0
                    && (self.native_present || (src.w, src.h) == (dst.w, dst.h))
                {
                    surface
                } else {
                    if !self.init_d3d9_gpu() {
                        return Err("D3D9 GPU unavailable".into());
                    }
                    if (sw, sh) == (dw, dh) {
                        if let Some((sr, dr)) = adv_device::surface::translated_rects(
                            source,
                            destination,
                            (src.w, src.h),
                            (dst.w, dst.h),
                        ) {
                            let bytes = {
                                let mut gpu = self.d3d9_gpu.as_ref().unwrap().borrow_mut();
                                Self::readback_native_surface(&self.store, surface, &mut gpu)?
                            };
                            let dst_s = self.store[target].clone();
                            let src_stride = (src.w as usize) * 4;
                            let row_bytes = (dr.w as usize) * 4;
                            for y in 0..dr.h {
                                let src_off =
                                    ((sr.y + y) as usize) * src_stride + (sr.x as usize) * 4;
                                memory
                                    .write(
                                        dst_s.row(dr.x, dr.y + y),
                                        &bytes[src_off..src_off + row_bytes],
                                    )
                                    .map_err(|e| format!("{e:?}"))?;
                            }
                            self.store.get_mut(target).unwrap().version += 1;
                        }
                    } else {
                        let Some(sr) = self.surface_region(memory, surface, args[1]) else {
                            return Ok(D3DERR_INVALIDCALL);
                        };
                        let Some(dr) = self.surface_region(memory, target, args[2]) else {
                            return Ok(D3DERR_INVALIDCALL);
                        };
                        let src_t = self.store.native_target(surface).unwrap();
                        let bytes = {
                            let mut gpu = self.d3d9_gpu.as_ref().unwrap().borrow_mut();
                            let temp = gpu.target(dr.w, dr.h, false).map_err(|e| e.to_string())?;
                            let full = Rect {
                                x: 0,
                                y: 0,
                                w: dr.w,
                                h: dr.h,
                            };
                            gpu.blit(
                                &src_t.image,
                                sr,
                                &temp.image,
                                full,
                                adv_device::gpu::Filter::Linear,
                            )
                            .map_err(|e| e.to_string())?;
                            let mut rb =
                                gpu.readback(&temp.image, None).map_err(|e| e.to_string())?;
                            if let Some(job) = rb.take_completion_job() {
                                job();
                            }
                            rb.poll()
                                .ok_or_else(|| "D3D9 copy present readback incomplete".to_string())?
                                .map_err(|e| e.to_string())?
                        };
                        let dst_s = self.store[target].clone();
                        let row_bytes = (dr.w as usize) * 4;
                        for y in 0..dr.h {
                            let src_off = (y as usize) * row_bytes;
                            memory
                                .write(
                                    dst_s.row(dr.x, dr.y + y),
                                    &bytes[src_off..src_off + row_bytes],
                                )
                                .map_err(|e| format!("{e:?}"))?;
                        }
                        self.store.get_mut(target).unwrap().version += 1;
                    }
                    target
                }
            } else {
                if (sw, sh) == (dw, dh) {
                    if let Some((sr, dr)) = adv_device::surface::translated_rects(
                        source,
                        destination,
                        (src.w, src.h),
                        (dst.w, dst.h),
                    ) {
                        self.store
                            .copy(surface, sr, target, dr, &mut guest_memory(memory))?;
                    }
                } else {
                    let Some(sr) = self.surface_region(memory, surface, args[1]) else {
                        return Ok(D3DERR_INVALIDCALL);
                    };
                    let Some(dr) = self.surface_region(memory, target, args[2]) else {
                        return Ok(D3DERR_INVALIDCALL);
                    };
                    self.store.linear_blit_to_cpu(
                        surface,
                        sr,
                        target,
                        dr,
                        &mut guest_memory(memory),
                    )?;
                }
                target
            }
            #[cfg(not(feature = "gpu"))]
            {
                if (sw, sh) == (dw, dh) {
                    if let Some((sr, dr)) = adv_device::surface::translated_rects(
                        source,
                        destination,
                        (src.w, src.h),
                        (dst.w, dst.h),
                    ) {
                        self.store
                            .copy(surface, sr, target, dr, &mut guest_memory(memory))?;
                    }
                } else {
                    return Ok(D3DERR_INVALIDCALL);
                }
                target
            }
        } else {
            if args[1] != 0 || args[2] != 0 {
                return Ok(D3DERR_INVALIDCALL);
            }
            surface
        };
        let rect = self.store[present].rect();
        #[cfg(feature = "gpu")]
        if self.is_native_surface(present) {
            let gpu_cell = self.d3d9_gpu.as_ref().ok_or("D3D9 GPU unavailable")?;
            let mut gpu = gpu_cell.borrow_mut();
            self.store.present_native(present, None, &mut gpu)?;
        } else {
            self.store.present(present, &guest_memory(memory), rect)?;
        }
        #[cfg(not(feature = "gpu"))]
        self.store.present(present, &guest_memory(memory), rect)?;
        self.presented_window = device_hwnd;
        self.presented = self.store.stats.presentations;
        if input_trace_enabled() {
            use std::sync::atomic::{AtomicU64, Ordering};
            static LAST_KEY: AtomicU64 = AtomicU64::new(u64::MAX);
            let pf = self.presented_frame_size().unwrap_or([0, 0]);
            let key = (u64::from(rect.w) << 48)
                | (u64::from(rect.h) << 32)
                | (u64::from(pf[0]) << 16)
                | u64::from(pf[1]);
            if LAST_KEY.swap(key, Ordering::Relaxed) != key {
                eprintln!(
                    "[win64-input] dev_present hwnd={:#x} rect={}x{} presented_frame={}x{} presenter={}x{} (frames={}, presented={}) base_source={:?} primary={:?}",
                    device_hwnd,
                    rect.w,
                    rect.h,
                    pf[0],
                    pf[1],
                    self.store.presenter.width,
                    self.store.presenter.height,
                    self.store.presenter.frames,
                    self.presented,
                    self.store.base_source(),
                    self.store.primary_id(),
                );
            }
        }
        Ok(0)
    }
}

const DD_VTBL: &[FrontCall] = &[
    FrontCall::DdQuery,
    FrontCall::DdAddRef,
    FrontCall::DdRelease,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::DdCreateSurface,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::DdSetCooperative,
];
const DDS_VTBL: &[FrontCall] = &[
    FrontCall::DdSurfaceQuery,
    FrontCall::DdSurfaceAddRef,
    FrontCall::DdSurfaceRelease,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::DdBlt,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::DdGetSurfaceDesc,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::DdLock,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::DdUnlock,
];
const D3D_VTBL: &[FrontCall] = &[
    FrontCall::D3dQuery,
    FrontCall::D3dAddRef,
    FrontCall::D3dRelease,
    FrontCall::ReturnZero,
    FrontCall::D3dAdapterCount,
    FrontCall::ReturnZero,
    FrontCall::D3dAdapterModeCount,
    FrontCall::D3dEnumAdapterModes,
    FrontCall::D3dAdapterDisplayMode,
    FrontCall::D3dCheckDeviceType,
    FrontCall::D3dCheckDeviceFormat,
    FrontCall::D3dCheckDeviceMultiSampleType,
    FrontCall::D3dCheckDepthStencilMatch,
    FrontCall::D3dCheckDeviceFormatConversion,
    FrontCall::D3dGetDeviceCaps,
    FrontCall::D3dAdapterMonitor,
    FrontCall::D3dCreateDevice,
];
const D3D9EX_VTBL: &[FrontCall] = &[
    FrontCall::D3dQuery,
    FrontCall::D3dAddRef,
    FrontCall::D3dRelease,
    FrontCall::ReturnZero,
    FrontCall::D3dAdapterCount,
    FrontCall::ReturnZero,
    FrontCall::D3dAdapterModeCount,
    FrontCall::D3dEnumAdapterModes,
    FrontCall::D3dAdapterDisplayMode,
    FrontCall::D3dCheckDeviceType,
    FrontCall::D3dCheckDeviceFormat,
    FrontCall::D3dCheckDeviceMultiSampleType,
    FrontCall::D3dCheckDepthStencilMatch,
    FrontCall::D3dCheckDeviceFormatConversion,
    FrontCall::D3dGetDeviceCaps,
    FrontCall::D3dAdapterMonitor,
    FrontCall::D3dCreateDevice,
    FrontCall::D3dAdapterModeCount,
    FrontCall::D3dEnumAdapterModes,
    FrontCall::D3dAdapterDisplayModeEx,
    FrontCall::D3dCreateDeviceEx,
    FrontCall::D3dGetAdapterLuid,
];
// IDirect3DDevice9 patch draw slots remain unsupported.
const DEV_UNSUPPORTED_DRAW_SLOTS: &[u64] = &[115, 116];
const DEV_VTBL: &[FrontCall] = &[
    FrontCall::DevQuery,
    FrontCall::DevAddRef,
    FrontCall::DevRelease,
    FrontCall::DevTestCooperativeLevel,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::DevGetDirect3D,
    FrontCall::DevGetDeviceCaps,
    FrontCall::DevGetDisplayMode,
    FrontCall::DevGetCreationParameters,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::DevCreateAdditionalChain,
    FrontCall::DevGetSwapChain,
    FrontCall::DevCountSwapChains,
    FrontCall::DevReset,
    FrontCall::DevPresent,
    FrontCall::DevGetBackBuffer,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::DevCreateTexture,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::DevCreateVertexBuffer,
    FrontCall::DevCreateIndexBuffer,
    FrontCall::DevCreateRenderTarget,
    FrontCall::DevCreateUnsupportedTarget,
    FrontCall::DevUpdateSurface,
    FrontCall::DevUpdateTexture,
    FrontCall::DevReadback,
    FrontCall::ReturnZero,
    FrontCall::DevStretchRect,
    FrontCall::DevColorFill,
    FrontCall::DevCreateOffscreen,
    FrontCall::DevSetRenderTarget,
    FrontCall::DevGetRenderTarget,
    FrontCall::DevSetDepthStencil,
    FrontCall::DevGetDepthStencil,
    FrontCall::DevBeginScene,
    FrontCall::DevEndScene,
    FrontCall::DevClear, // 43
    FrontCall::DevSetTransform,
    FrontCall::DevGetTransform,
    FrontCall::NotImplemented, // MultiplyTransform
    FrontCall::DevSetViewport,
    FrontCall::DevGetViewport,
];
const DS_VTBL: &[FrontCall] = &[
    FrontCall::DsQuery,
    FrontCall::DsAddRef,
    FrontCall::DsRelease,
    FrontCall::DsCreateBuffer,
    FrontCall::DsGetCaps,
    FrontCall::DsDuplicateBuffer,
    FrontCall::DsSetCooperativeLevel,
    FrontCall::DsCompact,
    FrontCall::DsGetSpeakerConfig,
    FrontCall::DsSetSpeakerConfig,
    FrontCall::NotImplemented, // Initialize
    FrontCall::NotImplemented, // VerifyCertification (8)
];
const DSBUF_VTBL: &[FrontCall] = &[
    FrontCall::DsBufQuery,
    FrontCall::DsBufAddRef,
    FrontCall::DsBufRelease,
    FrontCall::DsBufCaps,
    FrontCall::DsBufPosition,
    FrontCall::DsBufFormat,
    FrontCall::DsBufGetVolume,
    FrontCall::DsBufGetPan,
    FrontCall::DsBufGetFrequency,
    FrontCall::DsBufStatus,
    FrontCall::NotImplemented,
    FrontCall::DsBufLock,
    FrontCall::DsBufPlay,
    FrontCall::DsBufSeek,
    FrontCall::DsBufSetFormat,
    FrontCall::DsBufVolume,
    FrontCall::DsBufPan,
    FrontCall::DsBufFrequency,
    FrontCall::DsBufStop,
    FrontCall::DsBufUnlock,
    FrontCall::ReturnZero,     // Restore
    FrontCall::NotImplemented, // SetFX
    FrontCall::NotImplemented, // AcquireResources
    FrontCall::NotImplemented, // GetObjectInPath
];
const NOTIFY_VTBL: &[FrontCall] = &[
    FrontCall::DsNotifyQuery,
    FrontCall::DsNotifyAddRef,
    FrontCall::DsNotifyRelease,
    FrontCall::DsNotifySetPositions,
];
/// Clip signed GDI rectangle edges before converting to a surface region.
fn clip_gdi_rect(bounds: Rect, edges: [i64; 4]) -> Option<Rect> {
    let [l, t, r, b] = edges;
    if r < l || b < t {
        return None;
    }
    let x = l.clamp(0, i64::from(bounds.w)) as u32;
    let y = t.clamp(0, i64::from(bounds.h)) as u32;
    let right = r.clamp(0, i64::from(bounds.w)) as u32;
    let bottom = b.clamp(0, i64::from(bounds.h)) as u32;
    Some(Rect {
        x,
        y,
        w: right.saturating_sub(x),
        h: bottom.saturating_sub(y),
    })
}

fn map_write(memory: &mut GuestAddressSpace, address: u64, len: u64) -> Result<(), String> {
    if memory.page_permissions(address).is_none() {
        memory
            .map_zeroed(
                address & !0xfff,
                len,
                adv_cpu::amd64::Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .map_err(|error| format!("{error:?}"))?;
    }
    Ok(())
}

fn read_class_name(memory: &GuestAddressSpace, address: u64, wide: bool) -> Option<String> {
    super::wine::message_string(memory, address, wide)
        .filter(|name| !name.is_empty())
        .map(|name| name.to_lowercase())
}

fn read_u64(memory: &GuestAddressSpace, address: u64) -> Result<u64, String> {
    let mut bytes = [0; 8];
    memory
        .read(address, &mut bytes)
        .map_err(|error| format!("{error:?}"))?;
    Ok(u64::from_le_bytes(bytes))
}

fn bitmap_info(memory: &GuestAddressSpace, address: u64) -> bool {
    if address == 0 {
        return false;
    }
    matches!(read_i32(memory, address), Ok(12 | 40 | 52 | 56 | 108 | 124))
}

fn rect_words(memory: &GuestAddressSpace, address: u64) -> Result<[i32; 4], String> {
    let mut raw = [0; 16];
    memory
        .read(address, &mut raw)
        .map_err(|e| format!("{e:?}"))?;
    Ok(std::array::from_fn(|i| {
        i32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap())
    }))
}

fn read_i32(memory: &GuestAddressSpace, address: u64) -> Result<i32, String> {
    let mut bytes = [0; 4];
    memory
        .read(address, &mut bytes)
        .map_err(|error| format!("{error:?}"))?;
    Ok(i32::from_le_bytes(bytes))
}

fn write_u64(memory: &mut GuestAddressSpace, address: u64, value: u64) -> Result<(), String> {
    memory
        .write(address, &value.to_le_bytes())
        .map_err(|error| format!("{error:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::user_core::*;
    use adv_cpu::amd64::{GuestAddressSpace, Permissions};
    use adv_device::surface::SurfaceMemory;

    pub(super) fn fronts() -> (GuestAddressSpace, Fronts) {
        fronts_with_memory(GuestAddressSpace::new(8192))
    }

    pub(super) fn fronts_with_memory(mut memory: GuestAddressSpace) -> (GuestAddressSpace, Fronts) {
        let mut thunks = HashMap::new();
        let calls = FRONT_CALLS
            .iter()
            .copied()
            .chain(graph_calls())
            .chain(dxgi_calls());
        #[cfg(feature = "gpu")]
        let calls = calls.chain(modern_calls());
        for (index, call) in calls.enumerate() {
            thunks.insert(call, 0x1000 + index as u64 * 8);
        }
        let fronts = Fronts::new(&mut memory, 0x1_0000_0000, 1 << 20, thunks).unwrap();
        (memory, fronts)
    }

    pub(super) fn args(values: &[u64]) -> [u64; 8] {
        let mut args = [0u64; 8];
        args[..values.len()].copy_from_slice(values);
        args
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn scene_lifecycle_is_per_device_and_presentation_cannot_finish_it() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let (pp, out) = (0x2100, 0x2200);
        let factory = f
            .dispatch(FrontCall::D3dCreate9, &mut m, &args(&[32]))
            .unwrap();
        for (off, word) in [(0, 4u32), (4, 3), (24, 1), (40, 1)] {
            m.write(pp + off, &word.to_le_bytes()).unwrap();
        }
        let call = |f: &mut Fronts, m: &mut GuestAddressSpace, c, a: &[u64]| {
            f.dispatch(c, m, &args(a)).unwrap()
        };
        let create = |f: &mut Fronts, m: &mut GuestAddressSpace| {
            assert_eq!(call(f, m, D3D_VTBL[16], &[factory, 0, 1, 0, 0, pp, out]), 0);
            read_u64(m, out).unwrap()
        };
        let dev = create(&mut f, &mut m);
        let other = create(&mut f, &mut m);
        let table = read_u64(&m, dev).unwrap();
        for (slot, entry) in [(41, FrontCall::DevBeginScene), (42, FrontCall::DevEndScene)] {
            assert_eq!(read_u64(&m, table + 8 * slot).unwrap(), f.thunks[&entry]);
            assert_eq!(call(&mut f, &mut m, entry, &[0]), D3DERR_INVALIDCALL);
        }
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[14], &[dev, 0, out]), 0);
        let chain = read_u64(&m, out).unwrap();
        assert_eq!(
            call(&mut f, &mut m, DEV_VTBL[42], &[dev]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[41], &[dev]), 0);
        assert_eq!(
            call(&mut f, &mut m, DEV_VTBL[41], &[dev]),
            D3DERR_INVALIDCALL
        );
        for slot in [115, 116] {
            let address = read_u64(&m, table + 8 * slot).unwrap();
            let actual = f
                .thunks
                .iter()
                .find_map(|(c, a)| (*a == address).then_some(*c))
                .unwrap();
            assert_eq!(call(&mut f, &mut m, actual, &[dev]), 0x8000_4001);
        }
        assert_eq!(
            call(&mut f, &mut m, DEV_VTBL[43], &[dev, 0, 0, 1, 0xff123456]),
            0
        );
        let id = f.d3d_devices[&dev].backbuffer.unwrap();
        assert_eq!(f.surface_pixel(&m, id, 3, 2), 0xff123456);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[17], &[other]), 0);
        let frames = f.presented();
        assert_eq!(
            call(&mut f, &mut m, DEV_VTBL[17], &[dev]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            call(&mut f, &mut m, FrontCall::ChainPresent, &[chain]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(f.presented(), frames);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[42], &[dev]), 0);
        assert_eq!(
            call(&mut f, &mut m, DEV_VTBL[42], &[dev]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[41], &[dev]), 0);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[42], &[dev]), 0);
        assert_eq!(call(&mut f, &mut m, FrontCall::ChainPresent, &[chain]), 0);
        assert_eq!(f.presented(), frames + 1);

        assert_eq!(call(&mut f, &mut m, DEV_VTBL[41], &[dev]), 0);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[16], &[dev, pp]), 0);
        assert_eq!(
            call(&mut f, &mut m, DEV_VTBL[42], &[dev]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[41], &[dev]), 0);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[42], &[dev]), 0);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[17], &[dev]), 0);
        assert_eq!(call(&mut f, &mut m, FrontCall::ChainRelease, &[chain]), 0);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[2], &[dev]), 0);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[2], &[other]), 0);
        assert_eq!(call(&mut f, &mut m, D3D_VTBL[2], &[factory]), 0);
    }

    // spec: GFX-REC-2 EXEC-AMD64-61
    #[test]
    fn scissor_passes_only_the_intersection_to_each_color_clear() {
        let (mut m, mut f) = fronts();
        let (pp, out, sr, areas, vp) = (0x2100, 0x2180, 0x2200, 0x2240, 0x2300);
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let put = |m: &mut GuestAddressSpace, at: u64, words: &[u32]| {
            for (i, word) in words.iter().enumerate() {
                m.write(at + 4 * i as u64, &word.to_le_bytes()).unwrap();
            }
        };
        let factory = f
            .dispatch(FrontCall::D3dCreate9, &mut m, &args(&[32]))
            .unwrap();
        for (i, v) in [(0, 6), (4, 4), (24, 1), (40, 1)] {
            put(&mut m, pp + i, &[v]);
        }
        assert_eq!(
            f.dispatch(D3D_VTBL[16], &mut m, &args(&[factory, 0, 1, 0, 0, pp, out]))
                .unwrap(),
            0
        );
        let dev = read_u64(&m, out).unwrap();
        let vtable = read_u64(&m, dev).unwrap();
        let slot = |f: &mut Fronts, m: &mut GuestAddressSpace, index: u64, rest: &[u64]| {
            let address = read_u64(m, vtable + 8 * index).unwrap();
            let call = f
                .thunks
                .iter()
                .find_map(|(c, a)| (*a == address).then_some(*c))
                .unwrap();
            let mut a = [0; 8];
            a[0] = dev;
            a[1..1 + rest.len()].copy_from_slice(rest);
            f.dispatch(call, m, &a).unwrap()
        };
        let full = [0, 0, 6, 4];
        let clip = [1, 1, 5, 4];
        assert_eq!(slot(&mut f, &mut m, 76, &[sr]), 0);
        assert_eq!(rect_words(&m, sr).unwrap(), full);
        put(&mut m, sr, &clip);
        assert_eq!(slot(&mut f, &mut m, 75, &[sr]), 0);
        assert_eq!(slot(&mut f, &mut m, 58, &[174, out]), 0);
        assert_eq!(read_i32(&m, out).unwrap(), 0);
        let a = 0xff11_2233u32;
        let b = 0xff55_6677u32;
        assert_eq!(slot(&mut f, &mut m, 43, &[0, 0, 1, u64::from(a)]), 0);
        assert_eq!(slot(&mut f, &mut m, 57, &[174, 1]), 0);
        assert_eq!(slot(&mut f, &mut m, 57, &[174, 2]), D3DERR_INVALIDCALL);
        assert_eq!(slot(&mut f, &mut m, 57, &[99, 1]), 0);
        assert_eq!(slot(&mut f, &mut m, 58, &[99, out]), 0);
        assert_eq!(read_i32(&m, out).unwrap(), 1);
        assert_eq!(slot(&mut f, &mut m, 58, &[174, out]), 0);
        assert_eq!(read_i32(&m, out).unwrap(), 1);
        put(&mut m, vp, &[2, 0, 4, 3, 0, 1f32.to_bits()]);
        assert_eq!(slot(&mut f, &mut m, 47, &[vp]), 0);
        // This rectangle extends beyond the reduced viewport in two directions,
        // but it remains entirely within the 6x4 target.
        put(&mut m, sr, &clip);
        assert_eq!(slot(&mut f, &mut m, 75, &[sr]), 0);
        for bad in [
            [u32::MAX, 0, 2, 2],
            [1, 2, 1, 3],
            [2, 3, 4, 1],
            [0, 0, 7, 2],
            [0, 0, 2, 5],
        ] {
            put(&mut m, sr, &bad);
            assert_eq!(slot(&mut f, &mut m, 75, &[sr]), D3DERR_INVALIDCALL);
        }
        assert_eq!(slot(&mut f, &mut m, 76, &[sr]), 0);
        assert_eq!(rect_words(&m, sr).unwrap(), [1, 1, 5, 4]);
        let target = f.d3d_devices[&dev].backbuffer.unwrap();
        for y in 0..4 {
            for x in 0..6 {
                assert_eq!(f.surface_pixel(&m, target, x, y), a);
            }
        }
        put(&mut m, areas, &[0, 0, 3, 3, 4, 2, 6, 4]);
        assert_eq!(slot(&mut f, &mut m, 43, &[2, areas, 1, u64::from(b)]), 0);
        for y in 0..4 {
            for x in 0..6 {
                let expected = if (x == 2 && (1..=2).contains(&y)) || (x == 4 && y == 2) {
                    b
                } else {
                    a
                };
                assert_eq!(f.surface_pixel(&m, target, x, y), expected);
            }
        }
        put(&mut m, sr, &[0, 3, 1, 4]);
        assert_eq!(slot(&mut f, &mut m, 75, &[sr]), 0);
        assert_eq!(slot(&mut f, &mut m, 43, &[0, 0, 1, 0]), 0);
        assert_eq!(f.surface_pixel(&m, target, 2, 1), b);
        assert_eq!(slot(&mut f, &mut m, 38, &[0, out]), 0);
        let back = read_u64(&m, out).unwrap();
        assert_eq!(slot(&mut f, &mut m, 37, &[0, back]), 0);
        assert_eq!(slot(&mut f, &mut m, 76, &[sr]), 0);
        assert_eq!(rect_words(&m, sr).unwrap(), full);
        assert_eq!(slot(&mut f, &mut m, 58, &[174, out]), 0);
        assert_eq!(read_i32(&m, out).unwrap(), 1);
        assert_eq!(
            f.dispatch(FrontCall::SurfRelease, &mut m, &args(&[back]))
                .unwrap(),
            0
        );
        put(&mut m, pp, &[4, 2]);
        assert_eq!(slot(&mut f, &mut m, 16, &[pp]), 0);
        assert_eq!(slot(&mut f, &mut m, 76, &[sr]), 0);
        assert_eq!(rect_words(&m, sr).unwrap(), [0, 0, 4, 2]);
        assert_eq!(slot(&mut f, &mut m, 58, &[174, out]), 0);
        assert_eq!(read_i32(&m, out).unwrap(), 0);
        put(&mut m, 0x2ffc, &[0x1234_5678]);
        assert_eq!(slot(&mut f, &mut m, 76, &[0x2ffc]), D3DERR_INVALIDCALL);
        assert_eq!(read_i32(&m, 0x2ffc).unwrap() as u32, 0x1234_5678);
    }

    // spec: EXEC-AMD64-61 DEV-FRAME-20
    #[test]
    fn style_changes_resize_from_the_existing_window_surface() {
        let (mut m, mut f) = fronts();
        let framed = 0x10cf_0000;
        let popup = 0x9000_0000;
        let hwnd = f
            .create_window(&mut m, &args(&[0, 0, 0, framed, 0, 0, 80, 60]))
            .unwrap();
        let dc = f.get_window_dc(&mut m, hwnd).unwrap();
        let initial = f.store[f.windows[&hwnd].surface].rect();
        assert!(initial.w < 80 && initial.h < 60);
        for (style, w, h, flags) in [
            (popup, 120, 90, 0),
            (framed, 80, 60, 0),
            (popup, 0, 0, 0x21),
        ] {
            f.set_window_long_ptr(hwnd, -16, style);
            assert_eq!(
                f.set_window_pos(&mut m, hwnd, 0, 0, w, h, flags).unwrap(),
                1
            );
            let window = &f.windows[&hwnd];
            let (_, _, cw, ch) = window.client_rect_screen();
            let actual = f.store[window.surface].rect();
            assert_eq!((actual.w, actual.h), (cw, ch));
            assert_eq!(f.dcs[&dc].surface, window.surface);
        }
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn window_size_reports_client_dimensions_once_per_change_to_its_owner() {
        let (mut m, mut f) = fronts();
        f.user.set_current_tid(7);
        let hwnd = f
            .create_window(&mut m, &args(&[0, 0, 0, 0x00cf_0000, 0, 0, 320, 240]))
            .unwrap();
        f.set_window_long_ptr(hwnd, -4, 1234);
        f.user.set_current_tid(8);
        // A nonactivating show still establishes the initial size.
        f.set_window_pos(&mut m, hwnd, 0, 0, 0, 0, 0x53).unwrap();
        let (_, _, w, h) = f.windows[&hwnd].client_rect_screen();
        assert!(w < 320 && h < 240);
        f.dispatch(FrontCall::UserShowWindow, &mut m, &args(&[hwnd, 1]))
            .unwrap();
        f.set_window_pos(&mut m, hwnd, 40, 50, 0, 0, 1).unwrap();
        f.set_window_pos(&mut m, hwnd, 40, 50, 400, 300, 0).unwrap();
        f.set_window_pos(&mut m, hwnd, 40, 50, 400, 300, 0).unwrap();
        let sizes: Vec<_> = f
            .user
            .posted()
            .iter()
            .filter(|msg| msg.id == 5)
            .map(|msg| (msg.tid, msg.hwnd, msg.wparam, msg.lparam))
            .collect();
        let initial = u64::from(w | (h << 16));
        assert_eq!(
            sizes,
            [
                (7, hwnd, 0, initial),
                (7, hwnd, 0, initial + 80 + (60 << 16))
            ]
        );
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn a_visible_window_can_still_need_its_first_activation() {
        let (mut m, mut f) = fronts();
        f.user.set_current_tid(1);
        let hwnd = f
            .create_window(&mut m, &args(&[0, 0, 0, 0, 0, 0, 80, 60]))
            .unwrap();
        f.set_window_pos(&mut m, hwnd, 0, 0, 0, 0, 0x53).unwrap();
        assert_eq!(f.user.focus_window(), 0);
        f.set_window_pos(&mut m, hwnd, 0, 0, 0, 0, 0x93).unwrap();
        f.set_window_long_ptr(hwnd, -16, 0x1000_0000);
        assert_eq!(f.activated, 0);
        for _ in 0..2 {
            f.dispatch(FrontCall::UserShowWindow, &mut m, &args(&[hwnd, 1]))
                .unwrap();
        }
        assert_eq!(f.user.focus_window(), hwnd);
        for expected in [Some(28), Some(6), Some(7), None] {
            let msg = f
                .user
                .dequeue_message_with(1, hwnd, 0, 0, true, |_| Ok::<_, ()>(()))
                .unwrap();
            assert_eq!(msg.map(|m| m.id), expected);
        }
    }

    // spec: DEV-FRAME-20
    #[test]
    fn window_dc_and_paint_lifetimes_release_surfaces_and_messages() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let hwnd = f
            .create_window(&mut m, &args(&[0, 0, 0, 0, 0, 0, 17, 13]))
            .unwrap();
        let other = f
            .create_window(&mut m, &args(&[0, 0, 0, 0, 0, 0, 9, 9]))
            .unwrap();
        let surface = f.windows[&hwnd].surface;
        let other_surface = f.windows[&other].surface;
        assert_eq!(
            f.dispatch(FrontCall::UserShowWindow, &mut m, &args(&[hwnd, 1]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(FrontCall::UserShowWindow, &mut m, &args(&[hwnd, 1]))
                .unwrap(),
            1
        );
        let dc = f
            .dispatch(FrontCall::UserGetDc, &mut m, &args(&[hwnd]))
            .unwrap();
        assert_eq!(f.dcs[&dc].surface, surface);
        assert_eq!(
            f.dispatch(FrontCall::UserReleaseDc, &mut m, &args(&[other, dc]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(FrontCall::GdiDeleteObject, &mut m, &args(&[dc]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(FrontCall::UserReleaseDc, &mut m, &args(&[hwnd, dc]))
                .unwrap(),
            1
        );
        assert!(!f.dcs.contains_key(&dc));
        assert!(f.store.get(surface).is_some());
        assert_eq!(
            f.dispatch(FrontCall::UserReleaseDc, &mut m, &args(&[hwnd, dc]))
                .unwrap(),
            0
        );
        let paint = 0x2100;
        let p = f
            .dispatch(FrontCall::UserBeginPaint, &mut m, &args(&[hwnd, paint]))
            .unwrap();
        assert_ne!(p, 0);
        assert_eq!(read_u64(&m, paint).unwrap(), p);
        assert_eq!(rect_words(&m, paint + 12).unwrap(), [0, 0, 17, 13]);
        assert_eq!(
            f.dispatch(FrontCall::UserBeginPaint, &mut m, &args(&[hwnd, paint]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(FrontCall::UserReleaseDc, &mut m, &args(&[hwnd, p]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(FrontCall::UserEndPaint, &mut m, &args(&[hwnd, paint + 80]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(FrontCall::UserEndPaint, &mut m, &args(&[hwnd, paint]))
                .unwrap(),
            1
        );
        assert!(!f.dcs.contains_key(&p));
        let p = f
            .dispatch(FrontCall::UserBeginPaint, &mut m, &args(&[hwnd, paint]))
            .unwrap();
        assert_eq!(rect_words(&m, paint + 12).unwrap(), [0, 0, 0, 0]);
        let ordinary = f
            .dispatch(FrontCall::UserGetDc, &mut m, &args(&[hwnd]))
            .unwrap();
        assert_eq!(
            f.dispatch(
                FrontCall::UserPostMessage,
                &mut m,
                &args(&[hwnd, 0x401, 1, 2])
            )
            .unwrap(),
            1
        );
        assert_eq!(
            f.dispatch(FrontCall::UserDestroyWindow, &mut m, &args(&[hwnd]))
                .unwrap(),
            1
        );
        assert!(!f.dcs.contains_key(&p));
        assert!(!f.dcs.contains_key(&ordinary));
        assert!(f.store.get(surface).is_none());
        assert!(f.store.get(other_surface).is_some());
        assert!(!f.user.posted().iter().any(|message| message.hwnd == hwnd));
        assert_eq!(
            f.dispatch(FrontCall::UserDestroyWindow, &mut m, &args(&[hwnd]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(FrontCall::UserGetDc, &mut m, &args(&[hwnd]))
                .unwrap(),
            0
        );
    }

    // spec: DEV-FRAME-19
    #[test]
    fn gdi_stock_brushes_select_real_colors_and_clip_signed_rectangles() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let dc = f.create_dc(&mut m, 0).unwrap();
        let surface = f.dcs[&dc].surface;
        let white = f
            .dispatch(FrontCall::GdiGetStockObject, &mut m, &args(&[0]))
            .unwrap();
        let gray = f
            .dispatch(FrontCall::GdiGetStockObject, &mut m, &args(&[2]))
            .unwrap();
        let black = f
            .dispatch(FrontCall::GdiGetStockObject, &mut m, &args(&[4]))
            .unwrap();
        let null = f
            .dispatch(FrontCall::GdiGetStockObject, &mut m, &args(&[5]))
            .unwrap();
        assert_ne!(white, black);
        assert_ne!(white, null);
        assert_eq!(
            f.dispatch(FrontCall::GdiSelectObject, &mut m, &args(&[dc, black]))
                .unwrap(),
            white
        );
        let pixels = |m: &GuestAddressSpace, f: &Fronts, x, y| {
            let mut bytes = [0; 4];
            m.read(f.store[surface].row(x, y), &mut bytes).unwrap();
            u32::from_le_bytes(bytes)
        };
        assert_eq!(
            f.dispatch(
                FrontCall::GdiPatBlt,
                &mut m,
                &args(&[dc, (-2i32) as u64, (-1i32) as u64, 4, 3, PATCOPY as u64])
            )
            .unwrap(),
            1
        );
        assert_eq!(pixels(&m, &f, 0, 0), 0xff00_0000);
        assert_eq!(pixels(&m, &f, 1, 1), 0xff00_0000);
        assert_eq!(pixels(&m, &f, 2, 1), 0);
        let rect = 0x2100;
        for (i, value) in [-1i32, 1, 3, 3].into_iter().enumerate() {
            m.write(rect + i as u64 * 4, &value.to_le_bytes()).unwrap();
        }
        assert_eq!(
            f.dispatch(FrontCall::GdiFillRect, &mut m, &args(&[dc, rect, gray]))
                .unwrap(),
            1
        );
        assert_eq!(pixels(&m, &f, 0, 1), 0xff80_8080);
        assert_eq!(pixels(&m, &f, 2, 2), 0xff80_8080);
        assert_eq!(pixels(&m, &f, 3, 2), 0);
        assert_eq!(f.dcs[&dc].selected_brush, black);
        assert_eq!(
            f.dispatch(FrontCall::GdiSelectObject, &mut m, &args(&[dc, null]))
                .unwrap(),
            black
        );
        assert_eq!(
            f.dispatch(
                FrontCall::GdiPatBlt,
                &mut m,
                &args(&[dc, 0, 1, 3, 2, PATCOPY as u64])
            )
            .unwrap(),
            1
        );
        assert_eq!(pixels(&m, &f, 0, 1), 0xff80_8080);
        assert_eq!(
            f.dispatch(
                FrontCall::GdiPatBlt,
                &mut m,
                &args(&[dc, 0, 1, 1, 1, WHITENESS as u64])
            )
            .unwrap(),
            1
        );
        assert_eq!(pixels(&m, &f, 0, 1), 0xffff_ffff);
        assert_eq!(
            f.dispatch(FrontCall::GdiPatBlt, &mut m, &args(&[dc, 0, 1, 1, 1, 0]))
                .unwrap(),
            0
        );
        assert_eq!(pixels(&m, &f, 0, 1), 0xffff_ffff);
        assert_eq!(
            f.dispatch(FrontCall::GdiDeleteObject, &mut m, &args(&[gray]))
                .unwrap(),
            1
        );
        assert_eq!(
            f.dispatch(FrontCall::GdiGetStockObject, &mut m, &args(&[2]))
                .unwrap(),
            gray
        );
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn gdi_memory_dc_selects_and_restores_actual_bitmap_pixels() {
        let (mut m, mut f) = fronts();
        let bitmap = f.create_bitmap(&mut m, 700, 20).unwrap();
        let id = f.dibs[&bitmap];
        assert_eq!((f.store[id].width, f.store[id].height), (700, 20));
        let a = f.create_dc(&mut m, 0).unwrap();
        let b = f.create_dc(&mut m, 0).unwrap();
        let initial = f.dcs[&a].surface;
        let old = f
            .dispatch(FrontCall::GdiSelectObject, &mut m, &args(&[a, bitmap]))
            .unwrap();
        assert_ne!(old, 0);
        assert_eq!(f.dcs[&a].surface, id);
        assert_eq!(
            f.dispatch(FrontCall::GdiSelectObject, &mut m, &args(&[b, bitmap]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(FrontCall::GdiDeleteObject, &mut m, &args(&[bitmap]))
                .unwrap(),
            0
        );
        f.dispatch(
            FrontCall::GdiPatBlt,
            &mut m,
            &args(&[a, 699, 19, 1, 1, PATCOPY as u64]),
        )
        .unwrap();
        let mut pixel = [0; 4];
        m.read(f.store[id].row(699, 19), &mut pixel).unwrap();
        assert_eq!(pixel, 0xffff_ffffu32.to_le_bytes());
        assert_eq!(
            f.dispatch(FrontCall::GdiSelectObject, &mut m, &args(&[a, old]))
                .unwrap(),
            bitmap
        );
        assert_eq!(f.dcs[&a].surface, initial);
        let b_old = f
            .dispatch(FrontCall::GdiSelectObject, &mut m, &args(&[b, bitmap]))
            .unwrap();
        assert_ne!(b_old, 0);
        assert_eq!(
            f.dispatch(FrontCall::GdiDeleteObject, &mut m, &args(&[b]))
                .unwrap(),
            1
        );
        assert!(!f.dibs.contains_key(&b_old));
        assert!(f.store.get(id).is_some());
        assert_eq!(
            f.dispatch(FrontCall::GdiDeleteObject, &mut m, &args(&[bitmap]))
                .unwrap(),
            1
        );
        assert!(f.store.get(id).is_none());
        assert_eq!(
            f.dispatch(FrontCall::GdiSelectObject, &mut m, &args(&[a, bitmap]))
                .unwrap(),
            0
        );
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn gdi_copy_keeps_source_and_destination_offsets_when_clipped() {
        let (mut m, mut f) = fronts();
        let src = f.create_dc(&mut m, 0).unwrap();
        let dst = f.create_dc(&mut m, 0).unwrap();
        let (s, d) = (f.dcs[&src].surface, f.dcs[&dst].surface);
        for x in 0..6 {
            f.store
                .fill_raw(
                    s,
                    Rect {
                        x,
                        y: 2,
                        w: 1,
                        h: 1,
                    },
                    0xff000010 + x,
                    &mut guest_memory(&mut m),
                )
                .unwrap();
        }
        // Source (1,2) translated to destination (-1,4); the first column is clipped.
        assert_eq!(
            f.dispatch(
                FrontCall::GdiBitBlt,
                &mut m,
                &args(&[dst, (-1i32) as u64, 4, 4, 1, src, 1, 2])
            )
            .unwrap(),
            1
        );
        for (x, expected) in [0xff000012u32, 0xff000013, 0xff000014, 0]
            .into_iter()
            .enumerate()
        {
            let mut pixel = [0; 4];
            m.read(f.store[d].row(x as u32, 4), &mut pixel).unwrap();
            assert_eq!(u32::from_le_bytes(pixel), expected);
        }
        let mut pixel = [0; 4];
        m.read(f.store[d].row(0, 0), &mut pixel).unwrap();
        assert_eq!(pixel, [0; 4]);
        assert_eq!(
            f.dispatch(
                FrontCall::GdiBitBlt,
                &mut m,
                &args(&[dst, 0, 0, 1, 1, 12345])
            )
            .unwrap(),
            0
        );
    }

    // spec: EXEC-AMD64-65
    #[test]
    fn process_dpi_uses_the_wine_context_encoding_and_is_set_once() {
        let (_, mut a) = fronts();
        let (_, mut b) = fronts();
        assert_eq!(a.process_dpi(0), 0x6010);
        // User32's public -2 is not the encoding accepted by NtUser.
        assert!(!a.set_process_dpi((-2i32) as u32));
        assert!(!a.set_process_dpi(0x7211));
        assert_eq!(a.process_dpi(u64::MAX), 0x6010);
        assert!(a.set_process_dpi(0x6011));
        assert!(!a.set_process_dpi(0x6011));
        assert!(!a.set_process_dpi(0x22));
        assert_eq!(a.process_dpi(u64::MAX), 0x6011);
        assert_eq!(a.process_dpi(123), 0x6010);
        assert_eq!(b.process_dpi(0), 0x6010);
        assert!(b.set_process_dpi(0x22));
        assert_eq!(b.process_dpi(0), 0x22);
    }

    // spec: EXEC-AMD64-65
    // spec: EXEC-AMD64-61
    #[test]
    fn plain_window_class_uses_class_field_and_matches_ansi_to_unicode() {
        let (mut mem, mut f) = fronts();
        let wc = 0x2_0000;
        mem.map_zeroed(
            wc,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        write_u64(&mut mem, wc + 8, 1234).unwrap();
        write_u64(&mut mem, wc + 56, wc + 128).unwrap();
        write_u64(&mut mem, wc + 64, wc + 160).unwrap();
        mem.write(wc + 128, b"Menu\0").unwrap();
        mem.write(wc + 160, b"Panel\0").unwrap();
        mem.write(wc + 192, b"p\0a\0n\0e\0l\0\0\0").unwrap();
        let atom = f
            .dispatch(FrontCall::UserRegisterClassA, &mut mem, &args(&[wc]))
            .unwrap();
        for (call, class) in [
            (FrontCall::UserCreateWindow, wc + 192),
            (FrontCall::UserCreateWindowA, wc + 160),
            (FrontCall::UserCreateWindow, atom),
        ] {
            let hwnd = f
                .dispatch(call, &mut mem, &args(&[0, class, 0, 0, 0, 0, 20, 10]))
                .unwrap();
            assert_eq!(f.window_proc(hwnd), Some(1234));
        }
        let menu = f
            .dispatch(
                FrontCall::UserCreateWindowA,
                &mut mem,
                &args(&[0, wc + 128, 0, 0, 0, 0, 20, 10]),
            )
            .unwrap();
        assert_eq!(f.window_proc(menu), None);
    }

    #[test]
    fn host_mouse_targets_presented_window_and_preserves_click_coordinates() {
        let (mut mem, mut f) = fronts();
        mem.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let hwnd = f
            .create_window(&mut mem, &args(&[0, 0, 0, 0, 30, 40, 320, 240]))
            .unwrap();
        let other = f
            .create_window(&mut mem, &args(&[0, 0, 0, 0, 0, 0, 10, 10]))
            .unwrap();
        f.windows.get_mut(&other).unwrap().visible = true;
        f.presented_window = hwnd;
        f.store.presenter.width = 640;
        f.store.presenter.height = 480;
        f.inject_host_input(0x200, 0, pack_point([20, 40]));
        f.inject_host_input(0x200, 0, pack_point([40, 60]));
        f.inject_host_input(0x201, 1, pack_point([50, 80]));
        assert_eq!(
            f.dispatch(FrontCall::UserGetKeyState, &mut mem, &args(&[1]))
                .unwrap(),
            0x8000
        );
        f.inject_host_input(0x202, 0, pack_point([60, 100]));
        assert_eq!(f.user.posted().len(), 3);
        assert_eq!(
            f.dispatch(FrontCall::UserGetAsyncKeyState, &mut mem, &args(&[1]))
                .unwrap(),
            1
        );
        assert_eq!(
            f.dispatch(FrontCall::UserGetAsyncKeyState, &mut mem, &args(&[1]))
                .unwrap(),
            0
        );
        let out = 0x2020;
        assert_eq!(
            f.try_get_message(&mut mem, out, hwnd, 0x201, 0x201)
                .unwrap(),
            Some(1)
        );
        assert_eq!(
            read_u64(&mem, out + 24).unwrap(),
            u64::from(pack_point([25, 40]))
        );
        assert_eq!(read_i32(&mem, out + 36).unwrap(), 55);
        assert_eq!(read_i32(&mem, out + 40).unwrap(), 80);
        assert_eq!(
            f.dispatch(FrontCall::UserGetMessagePos, &mut mem, &args(&[]))
                .unwrap(),
            u64::from(pack_point([55, 80]))
        );
        assert_eq!(
            f.dispatch(FrontCall::UserGetCursorPos, &mut mem, &args(&[out]))
                .unwrap(),
            1
        );
        assert_eq!(read_i32(&mem, out).unwrap(), 60);
        assert_eq!(read_i32(&mem, out + 4).unwrap(), 90);
        f.dispatch(FrontCall::UserScreenToClient, &mut mem, &args(&[hwnd, out]))
            .unwrap();
        assert_eq!(read_i32(&mem, out).unwrap(), 30);
        assert_eq!(read_i32(&mem, out + 4).unwrap(), 50);
        f.inject_host_input(0x20a, 120 << 16, pack_point([-4, 6]));
        assert_eq!(
            f.user.posted().back().unwrap().lparam,
            u64::from(pack_point([28, 43]))
        );
        f.inject_host_input(0x204, 2, 0);
        f.release_host_input();
        assert_eq!(
            f.dispatch(FrontCall::UserGetAsyncKeyState, &mut mem, &args(&[2]))
                .unwrap(),
            0
        );
    }

    // spec: EXEC-AMD64-78
    #[test]
    fn raw_input_devices_receive_host_transitions_and_answer_queries() {
        let (mut mem, mut f) = fronts();
        mem.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let hwnd = f
            .create_window(&mut mem, &args(&[0, 0, 0, 0, 30, 40, 320, 240]))
            .unwrap();
        let mut devices = Vec::new();
        for (usage, flags) in [
            (HID_USAGE_GENERIC_MOUSE, RIDEV_INPUTSINK),
            (HID_USAGE_GENERIC_KEYBOARD, 0),
        ] {
            devices.extend_from_slice(&HID_USAGE_PAGE_GENERIC.to_le_bytes());
            devices.extend_from_slice(&usage.to_le_bytes());
            devices.extend_from_slice(&flags.to_le_bytes());
            devices.extend_from_slice(&hwnd.to_le_bytes());
        }
        mem.write(0x2100, &devices).unwrap();
        assert_eq!(
            f.dispatch(
                FrontCall::UserRegisterRawInputDevices,
                &mut mem,
                &args(&[0x2100, 2, 16])
            )
            .unwrap(),
            1
        );
        let out = 0x2020;
        let buf = 0x2200;
        let size_ptr = 0x2300;
        let take_raw = |f: &mut Fronts, mem: &mut GuestAddressSpace| {
            assert_eq!(
                f.try_get_message(mem, out, hwnd, WM_INPUT, WM_INPUT)
                    .unwrap(),
                Some(1)
            );
            assert_eq!(read_u64(mem, out + 8).unwrap() as u32, WM_INPUT);
            read_u64(mem, out + 24).unwrap()
        };
        let read_u16 = |mem: &GuestAddressSpace, at: u64| {
            let mut b = [0u8; 2];
            mem.read(at, &mut b).unwrap();
            u16::from_le_bytes(b)
        };
        let read_u32 = |mem: &GuestAddressSpace, at: u64| read_i32(mem, at).unwrap() as u32;
        let get_data = |f: &mut Fronts, mem: &mut GuestAddressSpace, handle: u64, size: u32| {
            mem.write(size_ptr, &size.to_le_bytes()).unwrap();
            f.dispatch(
                FrontCall::UserGetRawInputData,
                mem,
                &args(&[
                    handle,
                    0x1000_0003,
                    buf,
                    size_ptr,
                    RAWINPUT_HEADER_SIZE as u64,
                ]),
            )
            .unwrap()
        };

        f.inject_host_input(0x200, 0, pack_point([20, 40]));
        let handle = take_raw(&mut f, &mut mem);
        assert_eq!(get_data(&mut f, &mut mem, handle, 48), 48);
        assert_eq!(read_u32(&mem, buf), RIM_TYPEMOUSE);
        assert_eq!(read_u32(&mem, buf + 4), 48);
        assert_eq!(read_u64(&mem, buf + 8).unwrap(), RAW_MOUSE_HANDLE);
        assert_eq!(read_u16(&mem, buf + 24), 0); // MOUSE_MOVE_RELATIVE
        assert_eq!(read_u16(&mem, buf + 28), 0);
        assert_eq!(read_i32(&mem, buf + 36).unwrap(), 0);
        assert_eq!(read_i32(&mem, buf + 40).unwrap(), 0);

        f.inject_host_input(0x201, 1, pack_point([50, 80]));
        let handle = take_raw(&mut f, &mut mem);
        assert_eq!(get_data(&mut f, &mut mem, handle, 48), 48);
        assert_eq!(read_u16(&mem, buf + 24), 0); // MOUSE_MOVE_RELATIVE
        assert_eq!(read_u16(&mem, buf + 28), 0x0001); // RI_MOUSE_BUTTON_1_DOWN
        assert_eq!(read_i32(&mem, buf + 36).unwrap(), 30);
        assert_eq!(read_i32(&mem, buf + 40).unwrap(), 40);

        f.inject_host_input(0x100, 0x41, 0x001e_0001);
        let handle = take_raw(&mut f, &mut mem);
        assert_eq!(get_data(&mut f, &mut mem, handle, 40), 40);
        assert_eq!(read_u32(&mem, buf), RIM_TYPEKEYBOARD);
        assert_eq!(read_u32(&mem, buf + 4), 40);
        assert_eq!(read_u16(&mem, buf + 24), 0x1e);
        assert_eq!(read_u16(&mem, buf + 30), 0x41);
        assert_eq!(read_u32(&mem, buf + 32), 0x100);

        // Device list, info and registered-device queries report the
        // same virtual mouse and keyboard.
        mem.write(size_ptr, &2u32.to_le_bytes()).unwrap();
        assert_eq!(
            f.dispatch(
                FrontCall::UserGetRawInputDeviceList,
                &mut mem,
                &args(&[0x2400, size_ptr, 16])
            )
            .unwrap(),
            2
        );
        assert_eq!(read_u64(&mem, 0x2400).unwrap(), RAW_MOUSE_HANDLE);
        assert_eq!(read_u32(&mem, 0x2408), RIM_TYPEMOUSE);
        assert_eq!(read_u64(&mem, 0x2410).unwrap(), RAW_KEYBOARD_HANDLE);
        assert_eq!(read_u32(&mem, 0x2418), RIM_TYPEKEYBOARD);

        mem.write(size_ptr, &32u32.to_le_bytes()).unwrap();
        assert_eq!(
            f.dispatch(
                FrontCall::UserGetRawInputDeviceInfo,
                &mut mem,
                &args(&[RAW_MOUSE_HANDLE, 0x2000_000b, 0x2500, size_ptr])
            )
            .unwrap(),
            32
        );
        assert_eq!(read_u32(&mem, 0x2500), 32);
        assert_eq!(read_u32(&mem, 0x2504), RIM_TYPEMOUSE);
        assert_eq!(read_u32(&mem, 0x250c), 5);

        mem.write(size_ptr, &2u32.to_le_bytes()).unwrap();
        assert_eq!(
            f.dispatch(
                FrontCall::UserGetRegisteredRawInputDevices,
                &mut mem,
                &args(&[0x2600, size_ptr, 16])
            )
            .unwrap(),
            2
        );
        assert_eq!(read_u16(&mem, 0x2602), HID_USAGE_GENERIC_MOUSE);
        assert_eq!(read_u32(&mem, 0x2604), RIDEV_INPUTSINK);
        assert_eq!(read_u64(&mem, 0x2608).unwrap(), hwnd);

        assert_eq!(
            f.dispatch(
                FrontCall::UserGetRawInputData,
                &mut mem,
                &args(&[0xdead, 0x1000_0003, buf, size_ptr, 24])
            )
            .unwrap(),
            u64::from(u32::MAX)
        );

        // Buffered reads consume still-queued records and their messages.
        f.inject_host_input(0x100, 0x42, 0x0030_0001);
        mem.write(size_ptr, &128u32.to_le_bytes()).unwrap();
        assert_eq!(
            f.dispatch(
                FrontCall::UserGetRawInputBuffer,
                &mut mem,
                &args(&[0x2700, size_ptr, 24])
            )
            .unwrap(),
            1
        );
        assert_eq!(read_u32(&mem, size_ptr), 40);
        assert_eq!(read_u32(&mem, 0x2700), RIM_TYPEKEYBOARD);
        assert_eq!(read_u16(&mem, 0x2700 + 30), 0x42);
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn posted_window_messages_are_filtered_and_only_removed_on_request() {
        let (mut memory, mut f) = fronts();
        memory
            .map_zeroed(
                0x2000,
                PAGE,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        let h = f
            .create_window(&mut memory, &args(&[0, 0, 0, 0, 0, 0, 3, 2]))
            .unwrap();
        let out = 0x2020;
        for (hwnd, msg) in [(h, 0x401), (0, 0x402), (h, 0x403), (0, WM_QUIT)] {
            assert_eq!(
                f.dispatch(
                    FrontCall::UserPostMessage,
                    &mut memory,
                    &args(&[hwnd, msg.into(), 0x1234_5678_9abc, 0xfedc_ba98_7654])
                )
                .unwrap(),
                1
            );
        }
        assert_eq!(
            f.dispatch(
                FrontCall::UserPeekMessage,
                &mut memory,
                &args(&[out, h, 0x403, 0x403, 0])
            )
            .unwrap(),
            1
        );
        assert_eq!(read_i32(&memory, out + 8).unwrap(), 0x403);
        assert_eq!(f.user.posted().len(), 4);
        assert_eq!(
            f.dispatch(
                FrontCall::UserGetMessage,
                &mut memory,
                &args(&[out, h, 0, 0])
            )
            .unwrap(),
            1
        );
        assert_eq!(read_i32(&memory, out + 8).unwrap(), 0x401);
        assert_eq!(read_u64(&memory, out).unwrap(), h);
        assert_eq!(read_u64(&memory, out + 16).unwrap(), 0x1234_5678_9abc);
        assert_eq!(read_u64(&memory, out + 24).unwrap(), 0xfedc_ba98_7654);
        assert_eq!(
            f.dispatch(
                FrontCall::UserPeekMessage,
                &mut memory,
                &args(&[out, u64::MAX, 0, 0, 1])
            )
            .unwrap(),
            1
        );
        assert_eq!(read_i32(&memory, out + 8).unwrap(), 0x402);
        assert_eq!(
            f.dispatch(
                FrontCall::UserGetMessage,
                &mut memory,
                &args(&[out, u64::MAX, 0x800, 0x800])
            )
            .unwrap(),
            0
        );
        assert_eq!(read_i32(&memory, out + 8).unwrap(), WM_QUIT as i32);
        // The unrelated window message is retained; an empty peek does not write MSG.
        assert_eq!(
            f.dispatch(
                FrontCall::UserPeekMessage,
                &mut memory,
                &args(&[out, u64::MAX, 0, 0, 1])
            )
            .unwrap(),
            0
        );
        assert_eq!(read_i32(&memory, out + 8).unwrap(), WM_QUIT as i32);
        assert_eq!(f.user.posted().len(), 1);
        assert!(
            f.dispatch(
                FrontCall::UserGetMessage,
                &mut memory,
                &args(&[out, u64::MAX, 0, 0])
            )
            .is_err()
        );
        assert_eq!(f.user.posted().len(), 1);
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn d3d9_factory_reports_existing_virtual_mode_and_owns_references() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let factory = f
            .dispatch(FrontCall::D3dCreate9, &mut m, &args(&[32]))
            .unwrap();
        assert_ne!(factory, 0);
        assert_eq!(
            f.dispatch(FrontCall::D3dCreate9, &mut m, &args(&[0]))
                .unwrap(),
            0
        );
        for slots in [D3D_VTBL, D3D9EX_VTBL] {
            assert_eq!(
                f.dispatch(slots[15], &mut m, &args(&[factory, 0])).unwrap(),
                0x10001
            );
            assert_eq!(
                f.dispatch(slots[15], &mut m, &args(&[factory, 1])).unwrap(),
                0
            );
        }
        let mode = 0x2100;
        assert_eq!(
            f.dispatch(D3D_VTBL[4], &mut m, &args(&[factory])).unwrap(),
            1
        );
        assert_eq!(
            f.dispatch(D3D_VTBL[6], &mut m, &args(&[factory, 0, 22]))
                .unwrap(),
            1
        );
        assert_eq!(
            f.dispatch(D3D_VTBL[6], &mut m, &args(&[factory, 1, 22]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(D3D_VTBL[6], &mut m, &args(&[factory, 0, 21]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(D3D_VTBL[8], &mut m, &args(&[factory, 0, mode]))
                .unwrap(),
            0
        );
        let mut got = [0; 16];
        m.read(mode, &mut got).unwrap();
        let expected: Vec<_> = [640u32, 480, 60, 22]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        assert_eq!(&got, expected.as_slice());
        m.write(mode, &[0; 16]).unwrap();
        assert_eq!(
            f.dispatch(D3D_VTBL[7], &mut m, &args(&[factory, 0, 22, 0, mode]))
                .unwrap(),
            0
        );
        m.read(mode, &mut got).unwrap();
        assert_eq!(&got, expected.as_slice());
        assert_eq!(
            f.dispatch(D3D_VTBL[7], &mut m, &args(&[factory, 0, 22, 1, mode]))
                .unwrap(),
            D3DERR_INVALIDCALL
        );
        m.read(mode, &mut got).unwrap();
        assert_eq!(&got, expected.as_slice());
        let iid = 0x2140;
        let out = 0x2180;
        let pp = 0x2200;
        m.write(
            iid,
            &[
                0xca, 0xcb, 0xbd, 0x81, 0xd4, 0x64, 0x6d, 0x42, 0xae, 0x8d, 0xad, 1, 0x47, 0xf4,
                0x27, 0x5c,
            ],
        )
        .unwrap();
        assert_eq!(
            f.dispatch(D3D_VTBL[0], &mut m, &args(&[factory, iid, out]))
                .unwrap(),
            0
        );
        assert_eq!(read_u64(&m, out).unwrap(), factory);
        assert_eq!(
            f.dispatch(D3D_VTBL[2], &mut m, &args(&[factory])).unwrap(),
            1
        );
        m.write(iid, &[0xff; 16]).unwrap();
        assert_eq!(
            f.dispatch(D3D_VTBL[0], &mut m, &args(&[factory, iid, out]))
                .unwrap(),
            0x8000_4002
        );
        assert_eq!(read_u64(&m, out).unwrap(), 0);
        m.write(pp, &20u32.to_le_bytes()).unwrap();
        m.write(pp + 4, &20u32.to_le_bytes()).unwrap();
        m.write(pp + 40, &1u32.to_le_bytes()).unwrap();
        assert_eq!(
            f.dispatch(D3D_VTBL[16], &mut m, &args(&[factory, 0, 1, 0, 0, pp, out]))
                .unwrap(),
            0
        );
        let device = read_u64(&m, out).unwrap();
        assert_eq!(
            f.dispatch(D3D_VTBL[2], &mut m, &args(&[factory])).unwrap(),
            1
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[2], &mut m, &args(&[device])).unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(D3D_VTBL[4], &mut m, &args(&[factory])).unwrap(),
            0
        );
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn d3d9_factory_checks_match_the_implemented_graphics_operations() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let factory = f
            .dispatch(FrontCall::D3dCreate9, &mut m, &args(&[32]))
            .unwrap();
        let vtable = read_u64(&m, factory).unwrap();
        for (index, call) in [
            FrontCall::D3dCheckDeviceType,
            FrontCall::D3dCheckDeviceFormat,
            FrontCall::D3dCheckDeviceMultiSampleType,
            FrontCall::D3dCheckDepthStencilMatch,
            FrontCall::D3dCheckDeviceFormatConversion,
        ]
        .into_iter()
        .enumerate()
        {
            let slot = index + 9;
            assert_eq!(D3D_VTBL[slot], call);
            assert_eq!(
                read_u64(&m, vtable + slot as u64 * 8).unwrap(),
                f.thunks[&call]
            );
        }

        let quality = 0x2100;
        m.write(quality, &77u32.to_le_bytes()).unwrap();
        for (slot, extra, expected) in [
            (11, &[22, 1, 4, quality][..], D3DERR_NOTAVAILABLE),
            (11, &[22, 1, 17, quality], D3DERR_INVALIDCALL),
            (11, &[22, 0, 0, quality], D3DERR_NOTAVAILABLE),
        ] {
            let mut arguments = args(&[factory, 0, 1]);
            arguments[3..3 + extra.len()].copy_from_slice(extra);
            assert_eq!(
                f.dispatch(D3D_VTBL[slot], &mut m, &arguments).unwrap(),
                expected
            );
            assert_eq!(read_i32(&m, quality).unwrap(), 77);
        }
        for (slot, extra, expected) in [
            (9, &[22, 0, 1][..], 0),
            (9, &[22, 21, 1], 0),
            (9, &[22, 21, 0], D3DERR_NOTAVAILABLE),
            (9, &[22, 23, 1], D3DERR_NOTAVAILABLE),
            (9, &[21, 22, 1], D3DERR_NOTAVAILABLE),
            (10, &[22, 0, 1, 21], 0),
            (10, &[22, 0, 1, 22], 0),
            (10, &[22, 0, 1, 23], 0),
            (10, &[22, 0, 1, 24], D3DERR_NOTAVAILABLE),
            (10, &[22, 1, 1, 23], 0),
            (10, &[22, 0, 3, 21], 0),
            (10, &[22, 1, 1, 21], 0),
            (10, &[22, 2, 1, 75], D3DERR_NOTAVAILABLE),
            (10, &[22, 0, 1, 0], D3DERR_INVALIDCALL),
            (11, &[22, 1, 0, quality], 0),
            (11, &[21, 1, 0, 0], 0),
            (12, &[22, 22, 75], D3DERR_NOTAVAILABLE),
            (13, &[22, 22], 0),
            (13, &[23, 23], 0),
            (13, &[23, 22], 0),
            (13, &[22, 23], 0),
            (13, &[23, 21], D3DERR_NOTAVAILABLE),
            (13, &[21, 22], D3DERR_NOTAVAILABLE),
        ] {
            let mut arguments = args(&[factory, 0, 1]);
            arguments[3..3 + extra.len()].copy_from_slice(extra);
            assert_eq!(
                f.dispatch(D3D_VTBL[slot], &mut m, &arguments).unwrap(),
                expected,
                "slot {slot}, args {extra:?}",
            );
        }
        assert_eq!(read_i32(&m, quality).unwrap(), 1);
        assert_eq!(
            f.dispatch(D3D_VTBL[9], &mut m, &args(&[factory, 1, 1, 22, 22, 1]))
                .unwrap(),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            f.dispatch(
                D3D_VTBL[11],
                &mut m,
                &args(&[factory, 0, 2, 22, 1, 0, quality])
            )
            .unwrap(),
            D3DERR_INVALIDDEVICE
        );

        // Exercise the advertised windowed backbuffer and plain surface paths.
        let pp = 0x2200;
        let out = 0x2280;
        for (offset, value) in [(0, 20u32), (4, 20), (8, D3DFMT_A8R8G8B8), (40, 1)] {
            m.write(pp + offset, &value.to_le_bytes()).unwrap();
        }
        assert_eq!(
            f.dispatch(D3D_VTBL[16], &mut m, &args(&[factory, 0, 1, 0, 0, pp, out]))
                .unwrap(),
            0
        );
        let device = read_u64(&m, out).unwrap();
        assert!(f.d3d_devices[&device].windowed);
        assert_eq!(f.d3d_devices[&device].color_format, D3DFMT_A8R8G8B8);
        assert_eq!(
            f.dispatch(
                FrontCall::DevCreateOffscreen,
                &mut m,
                &args(&[device, 20, 20, 22, 2, out, 0])
            )
            .unwrap(),
            0
        );
        assert!(f.d3d_surfaces.contains_key(&read_u64(&m, out).unwrap()));
        assert_eq!(
            f.dispatch(
                FrontCall::DevCreateOffscreen,
                &mut m,
                &args(&[device, 20, 20, 24, 2, out, 0])
            )
            .unwrap(),
            D3DERR_INVALIDCALL
        );
        assert_eq!(read_u64(&m, out).unwrap(), 0);
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn d3d9_rgb565_plain_surfaces_upload_fill_and_copy_real_packed_pixels() {
        use d3d9_surface::VTABLE as SURF_VTBL;

        let (mut m, mut f) = fronts();
        let page = 0x2000;
        m.map_zeroed(
            page,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let factory = f
            .dispatch(FrontCall::D3dCreate9, &mut m, &args(&[32]))
            .unwrap();
        let pp = page;
        let out = page + 0x80;
        for (offset, value) in [(0, 6u32), (4, 3), (40, 1)] {
            m.write(pp + offset, &value.to_le_bytes()).unwrap();
        }
        assert_eq!(
            f.dispatch(D3D_VTBL[16], &mut m, &args(&[factory, 0, 1, 0, 0, pp, out]))
                .unwrap(),
            0
        );
        let dev = read_u64(&m, out).unwrap();

        let fmt = u64::from(D3DFMT_R5G6B5);
        let [upload, stage, final_surface] = [2u64, 0, 0].map(|pool| {
            assert_eq!(
                f.dispatch(DEV_VTBL[36], &mut m, &args(&[dev, 3, 2, fmt, pool, out, 0]))
                    .unwrap(),
                0
            );
            read_u64(&m, out).unwrap()
        });
        assert_eq!(
            f.dispatch(SURF_VTBL[12], &mut m, &args(&[final_surface, out]))
                .unwrap(),
            0
        );
        for (i, field) in [D3DFMT_R5G6B5, 1, 0, 0, 0, 0, 3, 2].into_iter().enumerate() {
            assert_eq!(read_i32(&m, out + i as u64 * 4).unwrap() as u32, field);
        }

        assert_eq!(
            f.dispatch(SURF_VTBL[13], &mut m, &args(&[upload, out, 0, 0]))
                .unwrap(),
            0
        );
        assert_eq!(read_i32(&m, out).unwrap(), 8); // Three 16-bit pixels + DWORD alignment.
        let pixels = read_u64(&m, out + 8).unwrap();
        let input = [
            0x0123u16, 0x7bef, 0xbeef, 0xcafe, 0xf800, 0x07e0, 0x001f, 0xfeed,
        ];
        let raw: Vec<_> = input.iter().flat_map(|n| n.to_le_bytes()).collect();
        m.write(pixels, &raw).unwrap();
        assert_eq!(
            f.dispatch(SURF_VTBL[14], &mut m, &args(&[upload])).unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[30], &mut m, &args(&[dev, upload, 0, stage, 0]))
                .unwrap(),
            0
        );

        // ARGB green becomes 0x07e0 in the middle column, not its low 16 bits.
        let rect = page + 0xc0;
        for (i, coordinate) in [1u32, 0, 2, 2].into_iter().enumerate() {
            m.write(rect + i as u64 * 4, &coordinate.to_le_bytes())
                .unwrap();
        }
        assert_eq!(
            f.dispatch(
                DEV_VTBL[35],
                &mut m,
                &args(&[dev, stage, rect, 0xff00_ff00])
            )
            .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(
                DEV_VTBL[34],
                &mut m,
                &args(&[dev, stage, 0, final_surface, 0, 1]),
            )
            .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(SURF_VTBL[13], &mut m, &args(&[final_surface, out, 0, 0x10]))
                .unwrap(),
            0
        );
        assert_eq!(read_i32(&m, out).unwrap(), 8);
        let mut bytes = [0; 16];
        m.read(read_u64(&m, out + 8).unwrap(), &mut bytes).unwrap();
        let actual: Vec<_> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        assert_eq!(
            actual,
            [0x0123, 0x07e0, 0xbeef, 0, 0xf800, 0x07e0, 0x001f, 0]
        );
        assert_eq!(
            f.dispatch(SURF_VTBL[14], &mut m, &args(&[final_surface]))
                .unwrap(),
            0
        );

        assert_eq!(
            f.dispatch(DEV_VTBL[18], &mut m, &args(&[dev, 0, 0, 0, out]))
                .unwrap(),
            0
        );
        let backbuffer = read_u64(&m, out).unwrap();
        let fill = 0xff12_3455u32;
        assert_eq!(
            f.dispatch(
                DEV_VTBL[43],
                &mut m,
                &args(&[dev, 0, 0, 1, u64::from(fill)])
            )
            .unwrap(),
            0
        );
        let dest_rect = rect + 16;
        for (i, v) in [0u32, 0, 2, 2, 1, 0, 5, 2].into_iter().enumerate() {
            m.write(rect + i as u64 * 4, &v.to_le_bytes()).unwrap();
        }
        let stretch =
            |f: &mut Fronts, m: &mut GuestAddressSpace, src: u64, dst: u64, filter: u64| {
                f.dispatch(
                    DEV_VTBL[34],
                    m,
                    &args(&[dev, src, rect, dst, dest_rect, filter]),
                )
                .unwrap()
            };
        // Wrong pool and unsupported cross-format linear must not touch the target.
        assert_eq!(
            stretch(&mut f, &mut m, upload, backbuffer, 1),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            stretch(&mut f, &mut m, stage, backbuffer, 2),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            f.dispatch(SURF_VTBL[13], &mut m, &args(&[stage, out, 0, 0x10]))
                .unwrap(),
            0
        );
        assert_eq!(
            stretch(&mut f, &mut m, stage, backbuffer, 1),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            f.dispatch(SURF_VTBL[14], &mut m, &args(&[stage])).unwrap(),
            0
        );
        let back_id = f.d3d_devices[&dev].backbuffer.unwrap();
        assert_eq!(f.surface_pixel(&m, back_id, 1, 0), fill);
        // Source rectangle 2x2 maps to destination 4x2; 0x0123 has G=9/63 and B=3/31.
        assert_eq!(stretch(&mut f, &mut m, stage, backbuffer, 1), 0);
        let create = |f: &mut Fronts, m: &mut GuestAddressSpace, format, pool| {
            assert_eq!(
                f.dispatch(DEV_VTBL[36], m, &args(&[dev, 6, 3, format, pool, out, 0]))
                    .unwrap(),
                0
            );
            read_u64(m, out).unwrap()
        };
        let sys32 = create(&mut f, &mut m, 22, 2);
        let alpha = create(&mut f, &mut m, 21, 0);
        assert_eq!(stretch(&mut f, &mut m, stage, alpha, 1), D3DERR_INVALIDCALL);
        assert_eq!(
            f.dispatch(
                DEV_VTBL[30],
                &mut m,
                &args(&[dev, upload, rect, backbuffer, 0])
            )
            .unwrap(),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[32], &mut m, &args(&[dev, backbuffer, sys32]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(SURF_VTBL[13], &mut m, &args(&[sys32, out, 0, 0x10]))
                .unwrap(),
            0
        );
        let pitch = read_i32(&m, out).unwrap() as u64;
        let bits = read_u64(&m, out + 8).unwrap();
        let rgb565_0123 = {
            #[cfg(feature = "gpu")]
            if f.is_native_surface(back_id) {
                0x002419 // exact Metal unorm: round(3/31 * 255) = 25
            } else {
                0x002418
            }
            #[cfg(not(feature = "gpu"))]
            {
                0x002418
            }
        };
        for y in 0..3 {
            for x in 0..6 {
                let got = read_i32(&m, bits + x * 4 + y * pitch).unwrap() as u32;
                let expected = match (x, y) {
                    (1 | 2, 0) => rgb565_0123,
                    (1 | 2, 1) => 0xff0000,
                    (3 | 4, 0 | 1) => 0x00ff00,
                    _ => {
                        assert_eq!(got, fill);
                        continue;
                    }
                };
                assert_eq!(got & 0x00ff_ffff, expected);
            }
        }
        assert_eq!(
            f.dispatch(SURF_VTBL[14], &mut m, &args(&[sys32])).unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[32], &mut m, &args(&[dev, stage, upload]))
                .unwrap(),
            D3DERR_INVALIDCALL
        );
        for surface in [sys32, alpha, backbuffer, final_surface, stage, upload] {
            assert_eq!(
                f.dispatch(SURF_VTBL[2], &mut m, &args(&[surface])).unwrap(),
                0
            );
        }
        assert_eq!(f.dispatch(DEV_VTBL[2], &mut m, &args(&[dev])).unwrap(), 0);
        assert!(f.d3d_surfaces.is_empty() && f.d3d_devices.is_empty());
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn stretch_packs_high_rgb_bits_into_plain_565_without_touching_padding() {
        use d3d9_surface::VTABLE as SURF;
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let (pp, out, from, to) = (0x2100, 0x2180, 0x2200, 0x2210);
        let call = |f: &mut Fronts, m: &mut GuestAddressSpace, c, a: &[u64]| {
            f.dispatch(c, m, &args(a)).unwrap()
        };
        let put = |m: &mut GuestAddressSpace, at: u64, words: &[u32]| {
            for (i, v) in words.iter().enumerate() {
                m.write(at + 4 * i as u64, &v.to_le_bytes()).unwrap();
            }
        };
        let factory = call(&mut f, &mut m, FrontCall::D3dCreate9, &[32]);
        put(&mut m, pp, &[5, 2, 22, 1, 0, 0, 1]);
        put(&mut m, pp + 40, &[1]);
        assert_eq!(
            call(
                &mut f,
                &mut m,
                D3D_VTBL[16],
                &[factory, 0, 1, 0, 0, pp, out]
            ),
            0
        );
        let dev = read_u64(&m, out).unwrap();
        let create = |f: &mut Fronts, m: &mut GuestAddressSpace, fmt, pool| {
            assert_eq!(call(f, m, DEV_VTBL[36], &[dev, 5, 2, fmt, pool, out, 0]), 0);
            read_u64(m, out).unwrap()
        };
        let src = create(&mut f, &mut m, 22, 0);
        let dst = create(&mut f, &mut m, 23, 0);
        let alpha = create(&mut f, &mut m, 21, 0);
        let sysx = create(&mut f, &mut m, 22, 2);
        assert_eq!(call(&mut f, &mut m, SURF[13], &[src, out, 0, 0]), 0);
        let p = read_u64(&m, out + 8).unwrap();
        let stride = read_i32(&m, out).unwrap() as u64;
        put(&mut m, p + 4, &[0x7f808080, 0x00070307, 0x00808080]);
        put(
            &mut m,
            p + stride + 4,
            &[0x12e1aa33, 0x56ffffff, 0x0000ffff],
        );
        assert_eq!(call(&mut f, &mut m, SURF[14], &[src]), 0);
        assert_eq!(
            call(&mut f, &mut m, DEV_VTBL[35], &[dev, dst, 0, 0xff808080]),
            0
        );
        assert_eq!(call(&mut f, &mut m, SURF[13], &[dst, out, 0, 0]), 0);
        let dest = read_u64(&m, out + 8).unwrap();
        let pitch = read_i32(&m, out).unwrap() as u64;
        assert_eq!(pitch, 12);
        m.write(dest + 10, &[0xab, 0xcd]).unwrap();
        m.write(dest + pitch + 10, &[0xde, 0x12]).unwrap();
        put(&mut m, from, &[1, 0, 4, 2]);
        put(&mut m, to, &[2, 0, 5, 2]);
        let copy = |f: &mut Fronts, m: &mut GuestAddressSpace, s, filter| {
            call(f, m, DEV_VTBL[34], &[dev, s, from, dst, to, filter])
        };
        assert_eq!(copy(&mut f, &mut m, src, 1), D3DERR_INVALIDCALL);
        assert_eq!(call(&mut f, &mut m, SURF[14], &[dst]), 0);
        for (s, filter) in [(src, 2), (alpha, 0), (sysx, 0)] {
            assert_eq!(copy(&mut f, &mut m, s, filter), D3DERR_INVALIDCALL);
        }
        assert_eq!(
            call(&mut f, &mut m, DEV_VTBL[30], &[dev, sysx, 0, dst, 0]),
            D3DERR_INVALIDCALL
        );
        put(&mut m, to, &[2, 0, 4, 2]); // scaled plain destination is not supported
        assert_eq!(copy(&mut f, &mut m, src, 1), D3DERR_INVALIDCALL);
        put(&mut m, to, &[2, 0, 5, 2]);
        for filter in [0, 1] {
            assert_eq!(copy(&mut f, &mut m, src, filter), 0);
            assert_eq!(call(&mut f, &mut m, SURF[13], &[dst, out, 0, 0x10]), 0);
            let mut bytes = [0; 24];
            m.read(read_u64(&m, out + 8).unwrap(), &mut bytes).unwrap();
            let words: Vec<_> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            // X is ignored. 0x808080 is 16/32/16, not the 15/31/15 of a normalized GDI encoder.
            assert_eq!(
                words,
                [
                    0x8410, 0x8410, 0x8410, 0, 0x8410, 0xcdab, 0x8410, 0x8410, 0xe546, 0xffff,
                    0x07ff, 0x12de
                ]
            );
            assert_eq!(call(&mut f, &mut m, SURF[14], &[dst]), 0);
        }
        for s in [src, dst, alpha, sysx] {
            assert_eq!(call(&mut f, &mut m, SURF[2], &[s]), 0);
        }
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[2], &[dev]), 0);
        assert_eq!(call(&mut f, &mut m, D3D_VTBL[2], &[factory]), 0);
    }

    // spec: EXEC-AMD64-61 EXEC-AMD64-81
    #[test]
    fn d3d9_caps_write_the_shared_abi_layout_without_unimplemented_features() {
        let (mut m, mut f) = fronts();
        let page = 0x1_0020_0000;
        m.map_zeroed(
            page,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        m.map_zeroed(
            page + PAGE,
            PAGE,
            Permissions {
                read: true,
                write: false,
                execute: false,
            },
        )
        .unwrap();

        let factory = f
            .dispatch(FrontCall::D3dCreate9, &mut m, &args(&[32]))
            .unwrap();
        let pp = page;
        let device_out = page + 0x48;
        for (offset, value) in [(0, 20u32), (4, 20), (40, 1)] {
            m.write(pp + offset, &value.to_le_bytes()).unwrap();
        }
        assert_eq!(
            f.dispatch(
                D3D_VTBL[16],
                &mut m,
                &args(&[factory, 0, 1, 0, 0, pp, device_out])
            )
            .unwrap(),
            0
        );
        let device = read_u64(&m, device_out).unwrap();
        for (object, slot, call) in [
            (factory, 14, FrontCall::D3dGetDeviceCaps),
            (device, 7, FrontCall::DevGetDeviceCaps),
        ] {
            let vtbl = read_u64(&m, object).unwrap();
            assert_eq!(read_u64(&m, vtbl + slot * 8).unwrap(), f.thunks[&call]);
        }

        let caps0 = page + 0x100;
        let caps1 = page + 0x300;
        let mut expected = [0u8; 304];
        {
            use std::mem::offset_of;
            for (offset, value) in [
                (offset_of!(D3DCAPS9, DeviceType), 1u32),
                (offset_of!(D3DCAPS9, Caps2), 0x2000_0000),
                (offset_of!(D3DCAPS9, PresentationIntervals), 0x8000_0001),
                (
                    offset_of!(D3DCAPS9, DevCaps),
                    0x0001_0000 | 0x0000_0040 | 0x0000_0800,
                ),
                (
                    offset_of!(D3DCAPS9, PrimitiveMiscCaps),
                    0x0000_0010 | 0x0000_0020 | 0x0000_0040,
                ),
                (offset_of!(D3DCAPS9, RasterCaps), 0x0100_0000),
                (offset_of!(D3DCAPS9, SrcBlendCaps), 0x0000_1fff),
                (offset_of!(D3DCAPS9, DestBlendCaps), 0x0000_1fff),
                (offset_of!(D3DCAPS9, AlphaCmpCaps), 0x0000_00ff),
                (
                    offset_of!(D3DCAPS9, TextureCaps),
                    0x0000_0001 | 0x0000_0002 | 0x0000_0004 | 0x0000_0040,
                ),
                (offset_of!(D3DCAPS9, TextureFilterCaps), 0x0303_0300),
                (offset_of!(D3DCAPS9, TextureAddressCaps), 0x0000_003f),
                (offset_of!(D3DCAPS9, MaxTextureWidth), 4096),
                (offset_of!(D3DCAPS9, MaxTextureHeight), 4096),
                (offset_of!(D3DCAPS9, MaxTextureRepeat), 4096),
                (offset_of!(D3DCAPS9, MaxTextureAspectRatio), 4096),
                (offset_of!(D3DCAPS9, MaxAnisotropy), 1),
                (offset_of!(D3DCAPS9, MaxTextureBlendStages), 8),
                (offset_of!(D3DCAPS9, MaxSimultaneousTextures), 8),
                (offset_of!(D3DCAPS9, MaxActiveLights), 8),
                (offset_of!(D3DCAPS9, MaxVertexBlendMatrices), 4),
                (offset_of!(D3DCAPS9, MaxPrimitiveCount), 65535),
                (offset_of!(D3DCAPS9, MaxVertexIndex), 65535),
                (offset_of!(D3DCAPS9, MaxStreams), 4),
                (offset_of!(D3DCAPS9, MaxStreamStride), 256),
                (offset_of!(D3DCAPS9, VertexShaderVersion), 0u32),
                (offset_of!(D3DCAPS9, MaxVertexShaderConst), 0),
                (offset_of!(D3DCAPS9, PixelShaderVersion), 0),
                (offset_of!(D3DCAPS9, NumberOfAdaptersInGroup), 1),
                (offset_of!(D3DCAPS9, NumSimultaneousRTs), 1),
                (offset_of!(D3DCAPS9, StretchRectFilterCaps), 0x0100_0100),
            ] {
                expected[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
        }
        for (slot, arguments, out) in [
            (D3D_VTBL[14], args(&[factory, 0, 1, caps0]), caps0),
            (DEV_VTBL[7], args(&[device, caps1]), caps1),
        ] {
            m.write(out - 1, &[0xa5; 306]).unwrap();
            assert_eq!(f.dispatch(slot, &mut m, &arguments).unwrap(), 0);
            let mut actual = [0; 306];
            m.read(out - 1, &mut actual).unwrap();
            assert_eq!(actual[0], 0xa5);
            assert_eq!(actual[1..305], expected);
            assert_eq!(actual[305], 0xa5);
        }

        let short = page + PAGE - 12;
        m.write(short, &[0x5a; 12]).unwrap();
        for (slot, arguments) in [
            (D3D_VTBL[14], args(&[factory, 0, 1, 0])),
            (D3D_VTBL[14], args(&[factory, 1, 1, caps0])),
            (D3D_VTBL[14], args(&[factory, 0, 2, caps0])),
            (D3D_VTBL[14], args(&[0, 0, 1, caps0])),
            (D3D_VTBL[14], args(&[factory, 0, 1, short])),
            (DEV_VTBL[7], args(&[device, short])),
            (DEV_VTBL[7], args(&[device, page + PAGE])),
            (DEV_VTBL[7], args(&[device, u64::MAX - 15])),
            (DEV_VTBL[7], args(&[0, caps1])),
        ] {
            assert_eq!(
                f.dispatch(slot, &mut m, &arguments).unwrap(),
                D3DERR_INVALIDCALL
            );
        }
        let mut actual = [0; 12];
        m.read(short, &mut actual).unwrap();
        assert_eq!(actual, [0x5a; 12]);
        for out in [caps0, caps1] {
            let mut actual = [0; 304];
            m.read(out, &mut actual).unwrap();
            assert_eq!(actual, expected);
        }

        // Programmable shaders are unsupported: Create*Shader fails and leaves
        // the out pointer cleared instead of minting a dummy COM object.
        let shader_fn = page + 0x500;
        let shader_out = page + 0x520;
        m.write(shader_fn, &0xfffeu32.to_le_bytes()).unwrap();
        write_u64(&mut m, shader_out, 0xdead_beef).unwrap();
        assert_eq!(
            f.dispatch(
                FrontCall::DevCreateVertexShader,
                &mut m,
                &args(&[device, shader_fn, shader_out])
            )
            .unwrap(),
            D3DERR_INVALIDCALL
        );
        assert_eq!(read_u64(&m, shader_out).unwrap(), 0);
        write_u64(&mut m, shader_out, 0xdead_beef).unwrap();
        assert_eq!(
            f.dispatch(
                FrontCall::DevCreatePixelShader,
                &mut m,
                &args(&[device, shader_fn, shader_out])
            )
            .unwrap(),
            D3DERR_INVALIDCALL
        );
        assert_eq!(read_u64(&m, shader_out).unwrap(), 0);
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn d3d9_device_metadata_matches_creation_and_virtual_adapter() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let (pp, out, mode, params) = (0x2100, 0x2180, 0x2200, 0x2300);
        let factory = f
            .dispatch(FrontCall::D3dCreate9, &mut m, &args(&[32]))
            .unwrap();
        let focus = 0x1234_5678_9abc_u64;
        for (off, word) in [(0, 31u32), (4, 19), (24, 1), (40, 1)] {
            m.write(pp + off, &word.to_le_bytes()).unwrap();
        }
        assert_eq!(
            f.dispatch(
                FrontCall::D3dCreateDevice,
                &mut m,
                &args(&[factory, 0, 1, focus, 0x20, pp, out])
            )
            .unwrap(),
            0
        );
        let device = read_u64(&m, out).unwrap();
        assert_eq!(f.d3d_factories[&factory], 2);
        assert_eq!(
            f.dispatch(DEV_VTBL[6], &mut m, &args(&[device, 0]))
                .unwrap(),
            D3DERR_INVALIDCALL
        );
        assert_eq!(f.d3d_factories[&factory], 2);
        assert_eq!(
            f.dispatch(DEV_VTBL[6], &mut m, &args(&[device, out]))
                .unwrap(),
            0
        );
        assert_eq!(read_u64(&m, out).unwrap(), factory);
        assert_eq!(f.d3d_factories[&factory], 3);
        assert_eq!(
            f.dispatch(DEV_VTBL[9], &mut m, &args(&[device, params]))
                .unwrap(),
            0
        );
        assert_eq!(read_i32(&m, params).unwrap(), 0);
        assert_eq!(read_i32(&m, params + 4).unwrap(), 1);
        assert_eq!(read_u64(&m, params + 8).unwrap(), focus);
        assert_eq!(read_i32(&m, params + 16).unwrap(), 0x20);
        m.write(params + 24, &[0xa5; 4]).unwrap();
        assert_eq!(
            f.dispatch(DEV_VTBL[9], &mut m, &args(&[device, params]))
                .unwrap(),
            0
        );
        assert_eq!(read_i32(&m, params + 24).unwrap() as u32, 0xa5a5a5a5);
        assert_eq!(
            f.dispatch(
                DEV_VTBL[8],
                &mut m,
                &args(&[device, 0xdead_beef_0000_0000, mode])
            )
            .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(D3D_VTBL[8], &mut m, &args(&[factory, 0, mode + 16]))
                .unwrap(),
            0
        );
        let mut both = [0; 32];
        m.read(mode, &mut both).unwrap();
        assert_eq!(both[..16], both[16..]);
        assert_eq!(read_i32(&m, mode).unwrap(), 640);
        assert_eq!(read_i32(&m, mode + 4).unwrap(), 480);
        assert_eq!(
            f.dispatch(DEV_VTBL[8], &mut m, &args(&[device, 1, mode]))
                .unwrap(),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[2], &mut m, &args(&[device])).unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[6], &mut m, &args(&[device, out]))
                .unwrap(),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            f.dispatch(D3D_VTBL[2], &mut m, &args(&[factory])).unwrap(),
            1
        );
        assert_eq!(
            f.dispatch(D3D_VTBL[2], &mut m, &args(&[factory])).unwrap(),
            0
        );
    }

    // spec: EXEC-AMD64-61 DEV-FRAME-18
    #[test]
    fn d3d9_copy_present_composes_translated_regions_in_the_window_extent() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let hwnd = f
            .create_window(&mut m, &args(&[0, 0, 0, 0, 0, 0, 9, 7]))
            .unwrap();
        let window = f.windows[&hwnd].surface;
        let factory = f
            .dispatch(FrontCall::D3dCreate9, &mut m, &args(&[32]))
            .unwrap();
        let pp = 0x2100;
        let out = 0x2180;
        let sr = 0x2200;
        let dr = 0x2240;
        for (off, value) in [(0, 5u32), (4, 4), (8, 22), (12, 1), (24, 3), (40, 1)] {
            m.write(pp + off, &value.to_le_bytes()).unwrap();
        }
        assert_eq!(
            f.dispatch(
                FrontCall::D3dCreateDevice,
                &mut m,
                &args(&[factory, 0, 1, hwnd, 0, pp, out])
            )
            .unwrap(),
            0
        );
        let device = read_u64(&m, out).unwrap();
        let rect = |m: &mut GuestAddressSpace, at: u64, edges: [i32; 4]| {
            for (i, v) in edges.into_iter().enumerate() {
                m.write(at + i as u64 * 4, &v.to_le_bytes()).unwrap();
            }
        };
        let pixel = |m: &GuestAddressSpace, f: &Fronts, x, y| {
            let mut p = [0; 4];
            m.read(f.store[window].row(x, y), &mut p).unwrap();
            u32::from_le_bytes(p)
        };
        f.dispatch(
            FrontCall::DevClear,
            &mut m,
            &args(&[device, 0, 0, 1, 0xff112233]),
        )
        .unwrap();
        rect(&mut m, sr, [0, 0, 3, 2]);
        rect(&mut m, dr, [2, 1, 5, 3]);
        assert_eq!(
            f.dispatch(FrontCall::DevPresent, &mut m, &args(&[device, sr, dr]))
                .unwrap(),
            0
        );
        assert_eq!(f.store.base_source(), Some(window));
        let (width, height, _) = f.read_primary_bgra(&m).unwrap();
        assert_eq!((width, height), (9, 7));
        assert_eq!(pixel(&m, &f, 2, 1), 0xff112233);
        assert_eq!(pixel(&m, &f, 4, 2), 0xff112233);
        assert_eq!(pixel(&m, &f, 5, 2), 0);
        f.dispatch(
            FrontCall::DevClear,
            &mut m,
            &args(&[device, 0, 0, 1, 0xff445566]),
        )
        .unwrap();
        // A negative source origin clips the corresponding destination pixels.
        rect(&mut m, sr, [-1, 0, 2, 2]);
        rect(&mut m, dr, [0, 4, 3, 6]);
        assert_eq!(
            f.dispatch(FrontCall::DevPresent, &mut m, &args(&[device, sr, dr]))
                .unwrap(),
            0
        );
        assert_eq!(pixel(&m, &f, 0, 4), 0);
        assert_eq!(pixel(&m, &f, 1, 4), 0xff445566);
        assert_eq!(pixel(&m, &f, 2, 5), 0xff445566);
        assert_eq!(pixel(&m, &f, 2, 1), 0xff112233);
        rect(&mut m, dr, [1, 1, 1, 2]);
        let before = f.presented();
        assert_eq!(
            f.dispatch(FrontCall::DevPresent, &mut m, &args(&[device, sr, dr]))
                .unwrap(),
            D3DERR_INVALIDCALL
        );
        assert_eq!(f.presented(), before);
        #[cfg(not(feature = "gpu"))]
        assert_eq!(
            f.dispatch(FrontCall::DevPresent, &mut m, &args(&[device]))
                .unwrap(),
            D3DERR_INVALIDCALL
        );
        #[cfg(feature = "gpu")]
        {
            assert_eq!(
                f.dispatch(FrontCall::DevPresent, &mut m, &args(&[device]))
                    .unwrap(),
                0
            );
            assert_eq!(pixel(&m, &f, 8, 6), 0xff445566);
        }
        // A reset may switch back to the copy swap effect with the same window.
        assert_eq!(
            f.dispatch(FrontCall::DevReset, &mut m, &args(&[device, pp]))
                .unwrap(),
            0
        );
        assert!(f.d3d_devices[&device].copy_swap);
    }

    // spec: DEV-FRAME-15 EXEC-AMD64-61
    #[test]
    fn win64_d3d9_clear_and_present_preserve_device_extent_and_pixels() {
        let (mut memory, mut fronts) = fronts();
        memory
            .map_zeroed(
                0x2000,
                PAGE,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        let hwnd = fronts
            .create_window(&mut memory, &args(&[0, 0, 0, 0, 0, 0, 701, 73]))
            .unwrap();
        let pp = 0x2100;
        // Width from the client area, height from the presentation parameters.
        memory.write(pp + 4, &47u32.to_le_bytes()).unwrap();
        write_u64(&mut memory, pp + 32, hwnd).unwrap();
        memory.write(pp + 40, &1u32.to_le_bytes()).unwrap();
        let out = 0x2200;
        let d3d = fronts
            .dispatch(FrontCall::D3dCreate9, &mut memory, &args(&[32]))
            .unwrap();
        let code = fronts
            .dispatch(
                FrontCall::D3dCreateDevice,
                &mut memory,
                &args(&[d3d, 0, 1, hwnd, 0, pp, out]),
            )
            .unwrap();
        assert_eq!(code, 0);
        let device = read_u64(&memory, out).unwrap();
        assert_ne!(device, 0);
        let surface = fronts.d3d_devices[&device].backbuffer.unwrap();
        assert_eq!(
            (fronts.store[surface].width, fronts.store[surface].height),
            (701, 47)
        );
        for color in [0xff123456u32, 0xffabcdef] {
            let old = fronts.presented();
            assert_eq!(
                fronts
                    .dispatch(
                        FrontCall::DevClear,
                        &mut memory,
                        &args(&[device, 0, 0, 1, color.into()])
                    )
                    .unwrap(),
                0
            );
            assert_eq!(fronts.presented(), old);
            assert_eq!(
                fronts
                    .dispatch(FrontCall::DevPresent, &mut memory, &args(&[device]))
                    .unwrap(),
                0
            );
            assert!(fronts.presented() > old);
            assert_eq!(fronts.store.base_source(), Some(surface));
            // The host must receive the presented backbuffer, even when the
            // window's drawing surface has a different height.
            let (width, height, pixels) = fronts.read_primary_bgra(&memory).unwrap();
            assert_eq!((width, height), (701, 47));
            assert_eq!(&pixels[pixels.len() - 4..], &color.to_le_bytes());
            assert_eq!(fronts.surface_pixel(&memory, surface, 700, 46), color);
            #[cfg(not(feature = "gpu"))]
            {
                let snap = &fronts.store.presenter;
                assert_eq!((snap.width, snap.height), (701, 47));
                assert_eq!(&snap.bgra[(701 * 47 - 1) * 4..], &color.to_le_bytes());
            }
        }
        assert_eq!(DEV_VTBL[47], FrontCall::DevSetViewport);
        assert_eq!(DEV_VTBL[48], FrontCall::DevGetViewport);
        let vp = 0x2300;
        let rectangles = 0x2340;
        let write_words = |m: &mut GuestAddressSpace, at: u64, words: &[u32]| {
            for (i, w) in words.iter().enumerate() {
                m.write(at + i as u64 * 4, &w.to_le_bytes()).unwrap();
            }
        };
        let want = [2, 3, 8, 7, 0.25f32.to_bits(), 0.75f32.to_bits()];
        write_words(&mut memory, vp, &want);
        let set = |fronts: &mut Fronts, m: &mut GuestAddressSpace, call, p| {
            fronts.dispatch(call, m, &args(&[device, p])).unwrap()
        };
        assert_eq!(set(&mut fronts, &mut memory, DEV_VTBL[47], vp), 0);
        // Rejected out-of-bounds viewports do not disturb the active viewport.
        write_words(&mut memory, vp, &[700, 40, 8, 8, 0, 1.0f32.to_bits()]);
        assert_eq!(
            set(&mut fronts, &mut memory, DEV_VTBL[47], vp),
            D3DERR_INVALIDCALL
        );
        assert_eq!(set(&mut fronts, &mut memory, DEV_VTBL[48], vp), 0);
        for (i, w) in want.iter().enumerate() {
            assert_eq!(read_i32(&memory, vp + i as u64 * 4).unwrap() as u32, *w);
        }
        let viewport_color = 0xffaabbccu32;
        let patch_color = 0xff112233u32;
        assert_eq!(
            fronts
                .dispatch(
                    FrontCall::DevClear,
                    &mut memory,
                    &args(&[device, 0, 0, 1, viewport_color.into()])
                )
                .unwrap(),
            0
        );
        write_words(
            &mut memory,
            rectangles,
            &[(-3i32) as u32, 0, 5, 6, 7, 8, 100, 100],
        );
        assert_eq!(
            fronts
                .dispatch(
                    FrontCall::DevClear,
                    &mut memory,
                    &args(&[device, 2, rectangles, 1, patch_color.into()])
                )
                .unwrap(),
            0
        );
        assert_eq!(
            fronts
                .dispatch(FrontCall::DevPresent, &mut memory, &args(&[device]))
                .unwrap(),
            0
        );
        for (x, y, color) in [
            (1, 3, 0xffabcdef),
            (2, 3, patch_color),
            (5, 6, viewport_color),
            (9, 9, patch_color),
            (10, 9, 0xffabcdef),
        ] {
            assert_eq!(
                fronts.surface_pixel(&memory, surface, x as u32, y as u32),
                color,
                "at ({x},{y})"
            );
        }
        assert_eq!(
            fronts
                .dispatch(FrontCall::DevRelease, &mut memory, &args(&[device]))
                .unwrap(),
            0
        );
        assert!(fronts.store.get(surface).is_none());
    }

    // spec: DEV-FRAME-15
    #[test]
    fn win64_d3d9_windowed_reset_resizes_and_recovers() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let hwnd = f
            .create_window(&mut m, &args(&[0, 0, 0, 0, 0, 0, 41, 29]))
            .unwrap();
        let pp = 0x2200;
        let out = 0x2300;
        let params = |m: &mut GuestAddressSpace, w: u32, h: u32| {
            m.write(pp, &[0; 64]).unwrap();
            for (off, value) in [(0, w), (4, h), (8, 21), (12, 1), (24, 1), (40, 1)] {
                m.write(pp + off, &value.to_le_bytes()).unwrap();
            }
        };
        params(&mut m, 17, 19);
        let factory = f
            .dispatch(FrontCall::D3dCreate9, &mut m, &args(&[32]))
            .unwrap();
        assert_eq!(
            f.dispatch(
                FrontCall::D3dCreateDevice,
                &mut m,
                &args(&[factory, 0, 1, hwnd, 0, pp, out])
            )
            .unwrap(),
            0
        );
        let device = read_u64(&m, out).unwrap();
        assert_eq!(DEV_VTBL[16], FrontCall::DevReset);
        let old = f.d3d_devices[&device].backbuffer.unwrap();
        params(&mut m, 99_999, 19);
        assert_eq!(
            f.dispatch(DEV_VTBL[16], &mut m, &args(&[device, pp]))
                .unwrap(),
            D3DERR_INVALIDCALL
        );
        assert!(f.store.get(old).is_none());
        assert_eq!(
            f.dispatch(DEV_VTBL[3], &mut m, &args(&[device])).unwrap(),
            D3DERR_DEVICENOTRESET
        );
        assert_eq!(
            f.dispatch(FrontCall::DevPresent, &mut m, &args(&[device]))
                .unwrap(),
            D3DERR_DEVICELOST
        );
        params(&mut m, 0, 33);
        assert_eq!(
            f.dispatch(DEV_VTBL[16], &mut m, &args(&[device, pp]))
                .unwrap(),
            0
        );
        assert_eq!(read_u64(&m, pp).unwrap(), 0);
        assert_eq!(read_u64(&m, pp + 8).unwrap(), 0);
        assert_eq!(
            f.dispatch(DEV_VTBL[3], &mut m, &args(&[device])).unwrap(),
            0
        );
        let d = &f.d3d_devices[&device];
        let id = d.backbuffer.unwrap();
        assert_eq!(
            d.viewport,
            Rect {
                x: 0,
                y: 0,
                w: 41,
                h: 33
            }
        );
        assert_eq!(
            f.dispatch(
                FrontCall::DevClear,
                &mut m,
                &args(&[device, 0, 0, 1, 0xff39a517])
            )
            .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(FrontCall::DevPresent, &mut m, &args(&[device]))
                .unwrap(),
            0
        );
        assert_eq!(f.store.base_source(), Some(id));
        assert_eq!(f.surface_pixel(&m, id, 40, 32), 0xff39a517);
    }

    // spec: DEV-FRAME-16
    #[test]
    fn win64_ddraw_lock_addresses_rect_and_rejects_busy_operations() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let desc = 0x2100;
        let out = 0x2200;
        let rectp = 0x2300;
        let words = |m: &mut GuestAddressSpace, addr: u64, ls: &[u32]| {
            for (i, n) in ls.iter().enumerate() {
                m.write(addr + i as u64 * 4, &n.to_le_bytes()).unwrap();
            }
        };
        words(&mut m, desc, &[120, 0x1007, 4, 7]);
        assert_eq!(
            f.dispatch(FrontCall::DdCreateSurface, &mut m, &args(&[0, desc, out]))
                .unwrap(),
            0
        );
        let object = read_u64(&m, out).unwrap();
        let id = f.dd_surface_id(&m, object).unwrap();
        let surface = f.store[id].pixels;
        let pitch = u64::from(f.store[id].pitch);
        assert_eq!(DDS_VTBL[22], FrontCall::DdGetSurfaceDesc);
        words(&mut m, desc, &[136]);
        m.write(desc + 136, &[0xa5; 4]).unwrap();
        assert_eq!(
            f.dispatch(DDS_VTBL[22], &mut m, &args(&[object, desc]))
                .unwrap(),
            0
        );
        assert_eq!(read_u64(&m, desc + 40).unwrap(), 0);
        for (off, n) in [
            (0, 136),
            (8, 4),
            (12, 7),
            (16, pitch as u32),
            (80, 32),
            (92, 32),
            (136, 0xa5a5a5a5),
        ] {
            assert_eq!(read_i32(&m, desc + off).unwrap() as u32, n);
        }
        words(&mut m, rectp, &[2, 1, 5, 3]);
        assert_eq!(
            f.dispatch(DDS_VTBL[25], &mut m, &args(&[object, rectp, desc, 1, 0]))
                .unwrap(),
            0
        );
        let pixels = read_u64(&m, desc + 40).unwrap();
        assert_eq!(pixels, surface + pitch + 8);
        words(&mut m, pixels, &[0xff123456]);
        words(&mut m, pixels + pitch + 8, &[0xff56789a]);
        assert_eq!(
            f.dispatch(DDS_VTBL[25], &mut m, &args(&[object, 0, desc, 1, 0]))
                .unwrap(),
            0x8876_01ae
        );
        assert_eq!(
            f.dispatch(DDS_VTBL[5], &mut m, &args(&[object, 0, object, 0, 0, 0]))
                .unwrap(),
            0x8876_01ae
        );
        assert_ne!(
            f.dispatch(DDS_VTBL[32], &mut m, &args(&[object, rectp + 12]))
                .unwrap(),
            0
        );
        assert!(f.store[id].locked.is_some());
        let before = f.store[id].version;
        assert_eq!(
            f.dispatch(DDS_VTBL[32], &mut m, &args(&[object, pixels]))
                .unwrap(),
            0
        );
        assert_eq!(f.store[id].version, before + 1);
        assert_eq!(
            f.dispatch(DDS_VTBL[32], &mut m, &args(&[object, 0]))
                .unwrap(),
            0x8876_0248
        );
        assert_eq!(read_i32(&m, surface + pitch + 4).unwrap(), 0);
        assert_eq!(
            read_i32(&m, surface + pitch + 8).unwrap() as u32,
            0xff123456
        );
        assert_eq!(
            read_i32(&m, surface + 2 * pitch + 16).unwrap() as u32,
            0xff56789a
        );
        assert_eq!(
            f.dispatch(DDS_VTBL[25], &mut m, &args(&[object, rectp, desc, 0x10, 0]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(DDS_VTBL[32], &mut m, &args(&[object, rectp]))
                .unwrap(),
            0
        );
        assert_eq!(f.store[id].version, before + 1);
    }

    // spec: DEV-AUDIO-1 DEV-AUDIO-11 DEV-AUDIO-12 DEV-AUDIO-17
    #[test]
    fn win64_directsound_commits_locked_stereo_samples_to_the_shared_mixer() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        // Pull numeric frames from the ordinary device reader, not physical audio.
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(f.attach_audio(&tx));
        let stream = rx.try_recv().unwrap();
        let desc = 0x2100;
        let fmt = 0x2140;
        let out = 0x2180;
        for (i, n) in [40u32, 0xe0, 1024, 0].into_iter().enumerate() {
            m.write(desc + i as u64 * 4, &n.to_le_bytes()).unwrap();
        }
        write_u64(&mut m, desc + 16, fmt).unwrap();
        m.write(
            fmt,
            &[
                1, 0, 2, 0, 0x44, 0xac, 0, 0, 0x10, 0xb1, 2, 0, 4, 0, 16, 0, 0, 0,
            ],
        )
        .unwrap();
        assert_eq!(
            f.dispatch(FrontCall::DsCreate, &mut m, &args(&[0, out, 0]))
                .unwrap(),
            0
        );
        let sound = read_u64(&m, out).unwrap();
        assert_eq!(
            f.dispatch(DS_VTBL[3], &mut m, &args(&[sound, desc, out, 0]))
                .unwrap(),
            0
        );
        let id = read_u64(&m, out).unwrap();
        let (p, n, q, k) = (0x2200, 0x2210, 0x2220, 0x2230);
        assert_eq!(
            f.dispatch(DSBUF_VTBL[11], &mut m, &args(&[id, 0, 0, p, n, q, k, 2]))
                .unwrap(),
            0
        );
        let data = read_u64(&m, p).unwrap();
        let bytes = read_i32(&m, n).unwrap();
        assert!(data > u32::MAX.into());
        assert_eq!(bytes, 1024);
        assert_eq!(read_u64(&m, q).unwrap(), 0);
        let mut pcm = [0u8; 1024];
        for frame in pcm.as_chunks_mut::<4>().0 {
            frame[..2].copy_from_slice(&8192i16.to_le_bytes());
            frame[2..].copy_from_slice(&(-16384i16).to_le_bytes());
        }
        m.write(data, &pcm).unwrap();
        assert_ne!(
            f.dispatch(DSBUF_VTBL[11], &mut m, &args(&[id, 0, 4, p, n, q, k, 0]))
                .unwrap(),
            0
        );
        assert_ne!(
            f.dispatch(DSBUF_VTBL[19], &mut m, &args(&[id, data + 4, 1024, 0, 0]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(DSBUF_VTBL[19], &mut m, &args(&[id, data, 1024, 0, 0]))
                .unwrap(),
            0
        );
        assert_eq!(read_u64(&m, p).unwrap(), 0);
        assert_eq!(read_i32(&m, n).unwrap(), 0);
        // The ring wraps in two correctly sized pieces, never two independent buffers.
        assert_eq!(
            f.dispatch(DSBUF_VTBL[11], &mut m, &args(&[id, 1020, 8, p, n, q, k, 0]))
                .unwrap(),
            0
        );
        assert_eq!(
            (
                read_u64(&m, p).unwrap(),
                read_i32(&m, n).unwrap(),
                read_u64(&m, q).unwrap(),
                read_i32(&m, k).unwrap()
            ),
            (data + 1020, 4, data, 4)
        );
        assert_eq!(
            f.dispatch(
                DSBUF_VTBL[19],
                &mut m,
                &args(&[id, data + 1020, 4, data, 4])
            )
            .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(DSBUF_VTBL[12], &mut m, &args(&[id, 0, 0, 1]))
                .unwrap(),
            0
        );
        let mut reader = stream.device_reader(44100, 2).unwrap();
        let mut samples = vec![0.0; 1024];
        reader.read(&mut samples, 0);
        assert!(
            samples
                .as_chunks::<2>()
                .0
                .iter()
                .any(|frame| frame[0] > 0.05 && frame[1] < -0.1),
            "committed stereo channel values must reach the device reader"
        );
        assert_eq!(
            f.dispatch(DSBUF_VTBL[9], &mut m, &args(&[id, out]))
                .unwrap(),
            0
        );
        assert_eq!(read_i32(&m, out).unwrap() & 5, 5);
        for (set, get, value) in [
            (15, 6, (-300i32) as u32),
            (16, 7, 1250u32),
            (17, 8, 22050u32),
        ] {
            assert_eq!(
                f.dispatch(DSBUF_VTBL[set], &mut m, &args(&[id, u64::from(value)]))
                    .unwrap(),
                0
            );
            assert_eq!(
                f.dispatch(DSBUF_VTBL[get], &mut m, &args(&[id, out]))
                    .unwrap(),
                0
            );
            assert_eq!(read_i32(&m, out).unwrap() as u32, value);
        }
        assert_eq!(f.dispatch(DSBUF_VTBL[18], &mut m, &args(&[id])).unwrap(), 0);
        assert_eq!(
            f.dispatch(DSBUF_VTBL[13], &mut m, &args(&[id, 13]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(DSBUF_VTBL[4], &mut m, &args(&[id, n, k]))
                .unwrap(),
            0
        );
        assert_eq!(
            (read_i32(&m, n).unwrap(), read_i32(&m, k).unwrap()),
            (12, 12)
        );
        assert_eq!(f.dispatch(DSBUF_VTBL[2], &mut m, &args(&[id])).unwrap(), 0);
        assert!(f.sound_buffers.is_empty());
    }

    // spec: DEV-FRAME-17
    #[test]
    fn win64_d3d9_uploads_a_source_region_to_the_presented_frame() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let pp = 0x2100;
        let out = 0x2200;
        let locked = 0x2300;
        let src_rect = 0x2320;
        let dst_pt = 0x2330;
        let words = |m: &mut GuestAddressSpace, at: u64, ns: &[u32]| {
            for (i, n) in ns.iter().enumerate() {
                m.write(at + i as u64 * 4, &n.to_le_bytes()).unwrap();
            }
        };
        words(&mut m, pp, &[8, 5, 22, 1, 0, 0, 1]);
        words(&mut m, pp + 40, &[1]);
        let factory = f
            .dispatch(FrontCall::D3dCreate9, &mut m, &args(&[32]))
            .unwrap();
        assert_eq!(
            f.dispatch(
                FrontCall::D3dCreateDevice,
                &mut m,
                &args(&[factory, 0, 1, 0, 0, pp, out])
            )
            .unwrap(),
            0
        );
        let device = read_u64(&m, out).unwrap();
        assert_eq!(
            f.dispatch(DEV_VTBL[18], &mut m, &args(&[device, 0, 0, 0, out]))
                .unwrap(),
            0
        );
        let back = read_u64(&m, out).unwrap();
        // External backbuffer references are not invalidated out from under their owners.
        assert_eq!(
            f.dispatch(DEV_VTBL[16], &mut m, &args(&[device, pp]))
                .unwrap(),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[18], &mut m, &args(&[device, 0, 0, 0, out]))
                .unwrap(),
            0
        );
        assert_eq!(read_u64(&m, out).unwrap(), back);
        let vt = d3d9_surface::VTABLE;
        assert_eq!(f.dispatch(vt[2], &mut m, &args(&[back])).unwrap(), 1);
        assert_eq!(f.dispatch(vt[12], &mut m, &args(&[back, out])).unwrap(), 0);
        assert_eq!(read_i32(&m, out).unwrap(), 22);
        assert_eq!(read_i32(&m, out + 8).unwrap(), 1);
        assert_eq!(read_i32(&m, out + 24).unwrap(), 8);
        let mut make = |w, h| {
            assert_eq!(
                f.dispatch(DEV_VTBL[36], &mut m, &args(&[device, w, h, 22, 2, out, 0]))
                    .unwrap(),
                0
            );
            read_u64(&m, out).unwrap()
        };
        let src = make(3, 2);
        let readback = make(8, 5);
        assert_eq!(
            f.dispatch(vt[13], &mut m, &args(&[src, locked, 0, 0]))
                .unwrap(),
            0
        );
        let pitch = read_i32(&m, locked).unwrap() as u64;
        let pixels = read_u64(&m, locked + 8).unwrap();
        words(&mut m, pixels, &[0xff001122, 0xff003344, 0xff005566]);
        words(
            &mut m,
            pixels + pitch,
            &[0xff007788, 0xff0099aa, 0xff00bbcc],
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[30], &mut m, &args(&[device, src, 0, back, 0]))
                .unwrap(),
            D3DERR_INVALIDCALL
        );
        assert_eq!(f.dispatch(vt[14], &mut m, &args(&[src])).unwrap(), 0);
        assert_eq!(
            f.dispatch(DEV_VTBL[43], &mut m, &args(&[device, 0, 0, 1, 0xff010203]))
                .unwrap(),
            0
        );
        words(&mut m, src_rect, &[1, 0, 3, 2]);
        words(&mut m, dst_pt, &[4, 2]);
        assert_eq!(
            f.dispatch(
                DEV_VTBL[30],
                &mut m,
                &args(&[device, src, src_rect, back, dst_pt])
            )
            .unwrap(),
            0
        );
        words(&mut m, dst_pt, &[7, 4]);
        assert_eq!(
            f.dispatch(
                DEV_VTBL[30],
                &mut m,
                &args(&[device, src, src_rect, back, dst_pt])
            )
            .unwrap(),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[32], &mut m, &args(&[device, back, readback]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(vt[13], &mut m, &args(&[readback, locked, 0, 0x10]))
                .unwrap(),
            0
        );
        let ptr = read_u64(&m, locked + 8).unwrap();
        let stride = read_i32(&m, locked).unwrap() as u64;
        assert_eq!(
            f.dispatch(DEV_VTBL[17], &mut m, &args(&[device])).unwrap(),
            0
        );
        for y in 0..5 {
            for x in 0..8 {
                let expected = match (x, y) {
                    (4, 2) => 0xff003344,
                    (5, 2) => 0xff005566,
                    (4, 3) => 0xff0099aa,
                    (5, 3) => 0xff00bbcc,
                    _ => 0xff010203u32,
                };
                assert_eq!(
                    read_i32(&m, ptr + y * stride + x * 4).unwrap() as u32,
                    expected
                );
                #[cfg(not(feature = "gpu"))]
                assert_eq!(
                    &f.store.presenter.bgra
                        [((y * 8 + x) * 4) as usize..((y * 8 + x) * 4 + 4) as usize],
                    &expected.to_le_bytes()
                );
            }
        }
        assert_eq!(f.dispatch(vt[14], &mut m, &args(&[readback])).unwrap(), 0);
        assert_eq!(
            f.dispatch(DEV_VTBL[36], &mut m, &args(&[device, 3, 2, 22, 0, out, 0]))
                .unwrap(),
            0
        );
        let scene = read_u64(&m, out).unwrap();
        assert_eq!(
            f.dispatch(DEV_VTBL[30], &mut m, &args(&[device, src, 0, scene, 0]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[35], &mut m, &args(&[device, back, 0, 0xff102030]))
                .unwrap(),
            0
        );
        words(&mut m, dst_pt, &[2, 1, 6, 5]); // reuse as RECT for StretchRect
        assert_eq!(
            f.dispatch(
                DEV_VTBL[34],
                &mut m,
                &args(&[device, scene, src_rect, back, dst_pt, 1])
            )
            .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[34], &mut m, &args(&[device, scene, 0, back, 0, 3]))
                .unwrap(),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[32], &mut m, &args(&[device, back, readback]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(vt[13], &mut m, &args(&[readback, locked, 0, 0x10]))
                .unwrap(),
            0
        );
        let ptr = read_u64(&m, locked + 8).unwrap();
        for y in 0..5 {
            for x in 0..8 {
                let exp = match (x, y) {
                    (2 | 3, 1 | 2) => 0xff003344,
                    (4 | 5, 1 | 2) => 0xff005566,
                    (2 | 3, 3 | 4) => 0xff0099aa,
                    (4 | 5, 3 | 4) => 0xff00bbcc,
                    _ => 0xff102030u32,
                };
                assert_eq!(
                    read_i32(&m, ptr + y * stride + x * 4).unwrap() as u32,
                    exp,
                    "scaled ({x},{y})"
                );
            }
        }
        assert_eq!(f.dispatch(vt[14], &mut m, &args(&[readback])).unwrap(), 0);
        assert_eq!(
            f.dispatch(DEV_VTBL[17], &mut m, &args(&[device])).unwrap(),
            0
        );
        // Exact-size LINEAR copies do not require filtering. A true resize
        // must interpolate both axes or report that the sampler is unavailable.
        words(&mut m, dst_pt, &[0, 0, 3, 2]);
        assert_eq!(
            f.dispatch(
                DEV_VTBL[34],
                &mut m,
                &args(&[device, scene, 0, back, dst_pt, 2])
            )
            .unwrap(),
            0
        );
        for y in 0..2 {
            for x in 0..3 {
                words(&mut m, src_rect, &[x, y, x + 1, y + 1]);
                let color = 0xff00_0011 | ((x * 80) << 16) | ((y * 128) << 8);
                assert_eq!(
                    f.dispatch(
                        DEV_VTBL[35],
                        &mut m,
                        &args(&[device, scene, src_rect, u64::from(color)])
                    )
                    .unwrap(),
                    0
                );
            }
        }
        words(&mut m, dst_pt, &[2, 1, 7, 4]);
        let linear = args(&[device, scene, 0, back, dst_pt, 2]);
        for pass in 0..2 {
            assert_eq!(
                f.dispatch(DEV_VTBL[35], &mut m, &args(&[device, back, 0, 0xffa1_b2c3]))
                    .unwrap(),
                0
            );
            if pass == 1 {
                assert_eq!(
                    f.dispatch(
                        DEV_VTBL[35],
                        &mut m,
                        &args(&[device, scene, 0, 0xff38_6374])
                    )
                    .unwrap(),
                    0
                );
            }
            let status = f.dispatch(DEV_VTBL[34], &mut m, &linear).unwrap();
            assert_eq!(
                status,
                if cfg!(feature = "gpu") {
                    0
                } else {
                    D3DERR_INVALIDCALL
                }
            );
            assert_eq!(
                f.dispatch(DEV_VTBL[32], &mut m, &args(&[device, back, readback]))
                    .unwrap(),
                0
            );
            assert_eq!(
                f.dispatch(vt[13], &mut m, &args(&[readback, locked, 0, 0x10]))
                    .unwrap(),
                0
            );
            let ptr = read_u64(&m, locked + 8).unwrap();
            for y in 0..5 {
                for x in 0..8 {
                    let expected =
                        if !cfg!(feature = "gpu") || !(2..7).contains(&x) || !(1..4).contains(&y) {
                            0xffa1_b2c3
                        } else if pass == 1 {
                            0xff38_6374
                        } else {
                            // Full-axis enlargement uses the Windows HAL phase pinned
                            // in adv-dx/d3d9/stretch/tests.rs: (src-1)/(dst-1)
                            // at pixel centres, then minus half a texel.
                            let red = [0, 20, 60, 100, 140][(x - 2) as usize];
                            let green = [0, 32, 96][(y - 1) as usize];
                            0xff00_0011 | (red << 16) | (green << 8)
                        };
                    assert_eq!(
                        read_i32(&m, ptr + y * stride + x * 4).unwrap() as u32,
                        expected,
                        "linear pass={pass}, ({x},{y})"
                    );
                }
            }
            assert_eq!(f.dispatch(vt[14], &mut m, &args(&[readback])).unwrap(), 0);
        }
        assert_eq!(f.dispatch(vt[2], &mut m, &args(&[scene])).unwrap(), 0);
        assert_eq!(f.dispatch(vt[2], &mut m, &args(&[back])).unwrap(), 0);
        assert_eq!(
            f.dispatch(DEV_VTBL[16], &mut m, &args(&[device, pp]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[2], &mut m, &args(&[device])).unwrap(),
            2
        );
        for obj in [readback, src] {
            assert_eq!(f.dispatch(vt[2], &mut m, &args(&[obj])).unwrap(), 0);
        }
        assert!(f.d3d_surfaces.is_empty() && f.d3d_devices.is_empty());
    }

    // spec: DEV-FRAME-15 DEV-FRAME-16
    #[test]
    fn win64_directdraw_blt_uses_source_region_and_fill_color() {
        let (mut memory, mut f) = fronts();
        memory
            .map_zeroed(
                0x2000,
                PAGE,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        let desc = 0x2100;
        let out = 0x2200;
        let dst_rect = 0x2300;
        let src_rect = 0x2340;
        let fx = 0x2400;
        let words = |m: &mut GuestAddressSpace, ptr: u64, ls: &[u32]| {
            for (i, v) in ls.iter().enumerate() {
                m.write(ptr + i as u64 * 4, &v.to_le_bytes()).unwrap();
            }
        };
        let mut create = |w, h| {
            words(&mut memory, desc + 8, &[h, w]);
            assert_eq!(
                f.dispatch(
                    FrontCall::DdCreateSurface,
                    &mut memory,
                    &args(&[0, desc, out])
                )
                .unwrap(),
                0
            );
            read_u64(&memory, out).unwrap()
        };
        let src = create(3, 2);
        let dst = create(701, 4);
        let src_id = read_u64(&memory, src + 8).unwrap() as u32;
        let dst_id = read_u64(&memory, dst + 8).unwrap() as u32;
        let source = f.store[src_id].pixels;
        words(
            &mut memory,
            source,
            &[
                0xff000011, 0xff000022, 0xff000033, 0xff000044, 0xff000055, 0xff000066,
            ],
        );
        let dest = f.store[dst_id].pixels;
        let pitch = u64::from(f.store[dst_id].pitch);
        words(&mut memory, fx, &[128]);
        words(&mut memory, fx + 104, &[0xffeeddcc]);
        assert_eq!(
            f.dispatch(
                FrontCall::DdBlt,
                &mut memory,
                &args(&[dst, 0, 0, 0, 0x400, fx])
            )
            .unwrap(),
            0
        );
        words(&mut memory, src_rect, &[1, 1, 3, 2]);
        words(&mut memory, dst_rect, &[696, 2, 700, 3]);
        assert_eq!(
            f.dispatch(
                FrontCall::DdBlt,
                &mut memory,
                &args(&[dst, dst_rect, src, src_rect, 0x0100_0000, 0])
            )
            .unwrap(),
            0
        );
        for (x, c) in [
            (695, 0xffeeddccu32),
            (696, 0xff000055),
            (699, 0xff000066),
            (700, 0xffeeddcc),
        ] {
            assert_eq!(
                read_i32(&memory, dest + 2 * pitch + x * 4).unwrap() as u32,
                c
            );
        }
        let rc = f
            .dispatch(
                FrontCall::DdBlt,
                &mut memory,
                &args(&[dst, 0, src, 0, 0x8000, 0]),
            )
            .unwrap();
        assert_ne!(rc, 0);
        words(&mut memory, src_rect, &[1, 1, 4, 2]);
        assert_eq!(
            f.dispatch(
                FrontCall::DdBlt,
                &mut memory,
                &args(&[dst, 0, src, src_rect, 0, 0])
            )
            .unwrap(),
            0x8876_0096
        );
        assert_eq!(
            read_i32(&memory, dest + 2 * pitch + 696 * 4).unwrap() as u32,
            0xff000055
        );
    }

    // spec: DEV-FRAME-15 EXEC-AMD64-61
    #[test]
    fn win64_fronts_draw_mix_and_read_input_through_the_shared_store() {
        let (mut memory, mut fronts) = fronts();
        memory
            .map_zeroed(
                0x2000,
                0x2000,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        let dc = fronts
            .dispatch(FrontCall::GdiCreateCompatibleDc, &mut memory, &args(&[]))
            .unwrap();
        fronts
            .dispatch(
                FrontCall::GdiPatBlt,
                &mut memory,
                &args(&[dc, 0, 0, 8, 8, PATCOPY as u64]),
            )
            .unwrap();
        let surface = fronts.dcs.get(&dc).unwrap().surface;
        let pixels = fronts.store[surface].pixels;
        assert!(pixels >= 0x1_0000_0000);
        let memory_view = guest_memory(&mut memory);
        let sample = memory_view.read(pixels, 4).unwrap();
        assert_eq!(&sample[..3], &[0xff, 0xff, 0xff]);

        let object = fronts
            .dispatch(FrontCall::DdCreate, &mut memory, &args(&[0, 0x2100, 0]))
            .unwrap();
        assert_eq!(object, 0);
        let mut ptr = [0u8; 8];
        memory.read(0x2100, &mut ptr).unwrap();
        let ddraw = u64::from_le_bytes(ptr);
        assert_ne!(ddraw, 0);
        fronts
            .dispatch(
                FrontCall::DdCreateSurface,
                &mut memory,
                &args(&[ddraw, 0, 0x2110]),
            )
            .unwrap();
        memory.read(0x2110, &mut ptr).unwrap();
        let surface_obj = u64::from_le_bytes(ptr);
        memory.write(0x2200, &120u32.to_le_bytes()).unwrap();
        fronts
            .dispatch(
                FrontCall::DdLock,
                &mut memory,
                &args(&[surface_obj, 0, 0x2200]),
            )
            .unwrap();

        let d3d = fronts
            .dispatch(FrontCall::D3dCreate9, &mut memory, &args(&[32]))
            .unwrap();
        assert_ne!(d3d, 0);
        assert_eq!(
            fronts
                .dispatch(FrontCall::DevClear, &mut memory, &args(&[0]))
                .unwrap(),
            D3DERR_INVALIDCALL
        );

        fronts
            .dispatch(FrontCall::DsCreate, &mut memory, &args(&[0, 0x2300, 0]))
            .unwrap();
        assert_ne!(
            fronts
                .dispatch(FrontCall::DsBufPlay, &mut memory, &args(&[0]))
                .unwrap(),
            0
        );

        memory.write(0x2440, &dshow::tests::FILTER_GRAPH).unwrap();
        memory.write(0x2460, &adv_os::com::IUNKNOWN).unwrap();
        fronts
            .dispatch(
                FrontCall::CoCreateInstance,
                &mut memory,
                &args(&[0x2440, 0, 1, 0x2460, 0x2400]),
            )
            .unwrap();
        memory.read(0x2400, &mut ptr).unwrap();
        assert_ne!(u64::from_le_bytes(ptr), 0);

        fronts
            .dispatch(
                FrontCall::UserGetKeyboardState,
                &mut memory,
                &args(&[0x2500]),
            )
            .unwrap();
        let mut keys = [1u8; 4];
        memory.read(0x2500, &mut keys).unwrap();
        assert_eq!(keys, [0, 0, 0, 0]);
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn d3d9ex_factory_and_device_creation_expose_ex_methods() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE,
            adv_cpu::amd64::Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let out_factory = 0x2000;
        let out_mode = 0x2020;
        let out_luid = 0x2060;
        let pp = 0x2100;
        let out_dev = 0x2200;

        assert_eq!(
            f.dispatch(FrontCall::D3dCreate9Ex, &mut m, &args(&[32, out_factory]))
                .unwrap(),
            0
        );
        let factory = read_u64(&m, out_factory).unwrap();
        assert_ne!(factory, 0);

        assert_eq!(
            f.dispatch(
                FrontCall::D3dAdapterDisplayModeEx,
                &mut m,
                &args(&[factory, 0, out_mode, 0])
            )
            .unwrap(),
            0
        );
        let mut mode = [0u8; 24];
        m.read(out_mode, &mut mode).unwrap();
        assert_eq!(u32::from_le_bytes(mode[0..4].try_into().unwrap()), 24);
        assert_eq!(
            u32::from_le_bytes(mode[4..8].try_into().unwrap()),
            f.store.width
        );
        assert_eq!(
            u32::from_le_bytes(mode[8..12].try_into().unwrap()),
            f.store.height
        );

        assert_eq!(
            f.dispatch(
                FrontCall::D3dGetAdapterLuid,
                &mut m,
                &args(&[factory, 0, out_luid])
            )
            .unwrap(),
            0
        );
        assert_eq!(read_u64(&m, out_luid).unwrap(), 1);

        for (off, word) in [(0, 4u32), (4, 3), (24, 1), (40, 1)] {
            m.write(pp + off, &word.to_le_bytes()).unwrap();
        }
        assert_eq!(
            f.dispatch(
                FrontCall::D3dCreateDeviceEx,
                &mut m,
                &args(&[factory, 0, 1, 0, 0, pp, 0, out_dev])
            )
            .unwrap(),
            0
        );
        let dev = read_u64(&m, out_dev).unwrap();
        assert_ne!(dev, 0);
        let vtbl = read_u64(&m, dev).unwrap();
        assert_eq!(
            read_u64(&m, vtbl + 121 * 8).unwrap(),
            f.thunks[&FrontCall::DevPresent]
        );
        assert_eq!(
            read_u64(&m, vtbl + 132 * 8).unwrap(),
            f.thunks[&FrontCall::DevReset]
        );
    }

    #[test]
    fn raw_input_coalescing_per_thread_queues_focus_and_def_wndproc() {
        let (mut m, mut f) = fronts();
        let rw = adv_cpu::amd64::Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let scratch = 0x2000;
        m.map_zeroed(scratch, PAGE, rw).unwrap();

        // Thread 1 creates hwnd1; Thread 2 creates hwnd2.
        f.set_current_tid(11);
        let hwnd1 = f
            .dispatch(
                FrontCall::UserCreateWindow,
                &mut m,
                &args(&[0, 0, 0, 0, 0, 0, 320, 240]),
            )
            .unwrap();
        assert_eq!(f.window_thread(hwnd1), Some(11));
        // Showing non-desktop window assigns focus_window when unset.
        f.dispatch(FrontCall::UserShowWindow, &mut m, &args(&[hwnd1, 5]))
            .unwrap();
        assert_eq!(f.focus_window(), hwnd1);

        f.set_current_tid(22);
        let hwnd2 = f
            .dispatch(
                FrontCall::UserCreateWindow,
                &mut m,
                &args(&[0, 0, 0, 0, 0, 0, 160, 120]),
            )
            .unwrap();
        assert_eq!(f.window_thread(hwnd2), Some(22));

        // DefWindowProc returns 1 for WM_NCCREATE (0x81) and WM_ERASEBKGND (0x14), 0 otherwise.
        assert_eq!(
            f.dispatch(
                FrontCall::UserDefWindowProc,
                &mut m,
                &args(&[hwnd1, 0x0081])
            )
            .unwrap(),
            1
        );
        assert_eq!(
            f.dispatch(
                FrontCall::UserDefWindowProc,
                &mut m,
                &args(&[hwnd1, 0x0014])
            )
            .unwrap(),
            1
        );
        assert_eq!(
            f.dispatch(
                FrontCall::UserDefWindowProc,
                &mut m,
                &args(&[hwnd1, 0x0400])
            )
            .unwrap(),
            0
        );

        // Per-thread queue isolation: posting to hwnd1 only wakes/delivers to tid 11.
        f.dispatch(
            FrontCall::UserPostMessage,
            &mut m,
            &args(&[hwnd1, 0x0401, 7, 8]),
        )
        .unwrap();
        assert!(f.has_pending_message_for_tid(11, 0x0008)); // QS_POSTMESSAGE
        assert!(!f.has_pending_message_for_tid(22, 0x0008));
        assert!(
            f.try_get_message_for_tid(22, &mut m, scratch, 0, 0, 0)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            f.try_get_message_for_tid(11, &mut m, scratch, 0, 0, 0)
                .unwrap(),
            Some(1)
        );

        // Register raw mouse on hwnd1 and test relative coalescing + double-click flags.
        let dev_ptr = scratch + 0x100;
        m.write(dev_ptr, &1u16.to_le_bytes()).unwrap(); // usage page = Generic Desktop
        m.write(dev_ptr + 2, &2u16.to_le_bytes()).unwrap(); // usage = Mouse
        m.write(dev_ptr + 4, &0u32.to_le_bytes()).unwrap();
        m.write(dev_ptr + 8, &hwnd1.to_le_bytes()).unwrap();
        assert_eq!(
            f.dispatch(
                FrontCall::UserRegisterRawInputDevices,
                &mut m,
                &args(&[dev_ptr, 1, 16])
            )
            .unwrap(),
            1
        );

        // First move sets anchor (10, 20) -> dx=0, dy=0; second move (15, 28) -> coalesced dx=+5, dy=+8.
        f.inject_host_input(0x0200, 0, 10 | (20 << 16));
        f.inject_host_input(0x0200, 0, 15 | (28 << 16));
        // Double-click left button (0x203) emits button flag 0x0001 and updates focus.
        f.inject_host_input(0x0203, 1, 15 | (28 << 16));
        let msg_out = scratch + 0x200;
        let raw_out = scratch + 0x300;
        let raw_sz = scratch + 0x280;
        // First WM_INPUT: coalesced relative move (+5, +8) with usFlags == 0 (MOUSE_MOVE_RELATIVE).
        assert_eq!(
            f.try_get_message_for_tid(11, &mut m, msg_out, hwnd1, WM_INPUT, WM_INPUT)
                .unwrap(),
            Some(1)
        );
        let hraw1 = read_u64(&m, msg_out + 24).unwrap();
        m.write(raw_sz, &64u32.to_le_bytes()).unwrap();
        f.dispatch(
            FrontCall::UserGetRawInputData,
            &mut m,
            &args(&[hraw1, 0x1000_0003, raw_out, raw_sz, 24]),
        )
        .unwrap();
        let mut raw_bytes = [0u8; 48];
        m.read(raw_out, &mut raw_bytes).unwrap();
        assert_eq!(u16::from_le_bytes(raw_bytes[24..26].try_into().unwrap()), 0);
        assert_eq!(i32::from_le_bytes(raw_bytes[36..40].try_into().unwrap()), 5);
        assert_eq!(i32::from_le_bytes(raw_bytes[40..44].try_into().unwrap()), 8);

        // Second WM_INPUT: WM_LBUTTONDBLCLK (0x203) has usButtonFlags == 0x0001.
        assert_eq!(
            f.try_get_message_for_tid(11, &mut m, msg_out, hwnd1, WM_INPUT, WM_INPUT)
                .unwrap(),
            Some(1)
        );
        let hraw2 = read_u64(&m, msg_out + 24).unwrap();
        m.write(raw_sz, &64u32.to_le_bytes()).unwrap();
        f.dispatch(
            FrontCall::UserGetRawInputData,
            &mut m,
            &args(&[hraw2, 0x1000_0003, raw_out, raw_sz, 24]),
        )
        .unwrap();
        m.read(raw_out, &mut raw_bytes).unwrap();
        assert_eq!(
            u16::from_le_bytes(raw_bytes[28..30].try_into().unwrap()),
            0x0001
        );

        // release_host_input resets raw_cursor so the next move produces (0, 0) instead of a jump.
        f.release_host_input();
        f.inject_host_input(0x0200, 0, 100 | (120 << 16));
        assert_eq!(
            f.try_get_message_for_tid(11, &mut m, msg_out, hwnd1, WM_INPUT, WM_INPUT)
                .unwrap(),
            Some(1)
        );
        let hraw3 = read_u64(&m, msg_out + 24).unwrap();
        m.write(raw_sz, &64u32.to_le_bytes()).unwrap();
        f.dispatch(
            FrontCall::UserGetRawInputData,
            &mut m,
            &args(&[hraw3, 0x1000_0003, raw_out, raw_sz, 24]),
        )
        .unwrap();
        m.read(raw_out, &mut raw_bytes).unwrap();
        assert_eq!(i32::from_le_bytes(raw_bytes[36..40].try_into().unwrap()), 0);
        assert_eq!(i32::from_le_bytes(raw_bytes[40..44].try_into().unwrap()), 0);
    }

    #[test]
    fn dialog_controls_project_into_dialog_set_and_build_hwnd_list() {
        let (mut m, mut f) = fronts();
        let scratch = 0x2000_0000u64;
        m.map_zeroed(
            scratch,
            2 * 4096,
            adv_cpu::amd64::Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();

        // Populate pfnClientW[0..25] with fake built-in WndProcs (index 10 = #32770).
        let pfn_w = scratch;
        for i in 0u64..25 {
            m.write(pfn_w + i * 8, &(0x1_0000_0000 + i * 0x10).to_le_bytes())
                .unwrap();
        }
        f.init_client_pfn_arrays(&m, 0, pfn_w);
        assert_eq!(
            f.classes.get(&0x8002).copied(),
            Some(0x1_0000_0000 + 10 * 0x10)
        );
        let dlg_atom = f.class_names.get("#32770").copied().unwrap();
        assert_eq!(dlg_atom, 0x8002);

        let write_wstr = |mem: &mut GuestAddressSpace, addr: u64, s: &str| {
            let bytes: Vec<u8> = s
                .encode_utf16()
                .chain(std::iter::once(0))
                .flat_map(u16::to_le_bytes)
                .collect();
            mem.write(addr, &bytes).unwrap();
        };
        let title_ptr = scratch + 0x100;
        let btn_cls_ptr = scratch + 0x140;
        let radio_txt_ptr = scratch + 0x160;
        let ok_txt_ptr = scratch + 0x1a0;
        write_wstr(&mut m, title_ptr, "Startup");
        write_wstr(&mut m, btn_cls_ptr, "Button");
        write_wstr(&mut m, radio_txt_ptr, "1280 x 720");
        write_wstr(&mut m, ok_txt_ptr, "Start");

        // Create a visible top-level dialog (#32770) and two child controls (radio + push button).
        let dlg = f
            .create_window(
                &mut m,
                &[0, 0x8002, title_ptr, 0x10c8_0000, 100, 100, 400, 300],
            )
            .unwrap();
        f.attach_window_extra(dlg, 0, 0, 0);
        let radio = f
            .create_window(
                &mut m,
                &[0, btn_cls_ptr, radio_txt_ptr, 0x5001_0009, 20, 30, 160, 24],
            )
            .unwrap();
        f.attach_window_extra(radio, dlg, 1001, 0);
        let ok_btn = f
            .create_window(
                &mut m,
                &[0, btn_cls_ptr, ok_txt_ptr, 0x5001_0001, 200, 240, 100, 28],
            )
            .unwrap();
        f.attach_window_extra(ok_btn, dlg, 1, 0);
        f.update_dialog_control_state(radio, Some(1), None, None, None, None);

        // NtUserBuildHwndList enumerates children of `dlg` for GetDlgItem.
        let out_list = scratch + 0x200;
        let out_count = scratch + 0x300;
        assert_eq!(
            f.build_hwnd_list(&mut m, &[0, dlg, 1, 0, 0, 8, out_list, out_count]),
            Ok(0)
        );
        let mut count_bytes = [0u8; 4];
        m.read(out_count, &mut count_bytes).unwrap();
        // NtUserBuildHwndList appends Wine's HWND_BOTTOM (0) sentinel after the children.
        assert_eq!(u32::from_le_bytes(count_bytes), 3);
        assert_eq!(read_u64(&m, out_list).unwrap(), radio);
        assert_eq!(read_u64(&m, out_list + 8).unwrap(), ok_btn);
        assert_eq!(read_u64(&m, out_list + 16).unwrap(), 0);

        // build_dialog_set projects the dialog and both controls with check state.
        let set = f.build_dialog_set();
        assert_eq!(set.dialogs.len(), 1);
        assert_eq!(set.dialogs[0].text, "Startup");
        assert_eq!(set.dialogs[0].controls.len(), 2);
        let r = set.dialogs[0]
            .controls
            .iter()
            .find(|c| c.target.id == 1001)
            .unwrap();
        assert_eq!(r.text, "1280 x 720");
        assert_eq!(r.check, 1);

        // Codepage 936 switches WM_GETTEXT ANSI encoding to GBK.
        f.set_codepage(936);
        f.note_window_message(&m, dlg, 0x000c, 0, 0, true);
        if let Some(w) = f.windows.get_mut(&dlg) {
            w.text = "中文".to_string();
        }
        let ansi_buf = scratch + 0x400;
        let written = f.def_window_proc_full(&mut m, dlg, 0x000d, 16, ansi_buf, false);
        assert_eq!(written, 4);
        let mut raw = [0u8; 4];
        m.read(ansi_buf, &mut raw).unwrap();
        assert_eq!(raw, adv_os::nls::Codec::new(936).encode("中文").as_slice());
    }
}
