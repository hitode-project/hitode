//! Video Mixing Renderer (VMR-7) config/windowless interfaces and push-mode
//! `IMemInputPin` reception on host `Role::VideoRenderer` filters.

use adv_cpu::backend::Prot;
use adv_device::media::{RawVideoOutput, VideoInfo};
use adv_machine::{Conv, Env, Handle, Object, Outcome, Wait};

use super::filter::INPUT;
use super::video::window::Rect;
use super::*;

pub(crate) const CLSID_VIDEO_MIXING_RENDERER: Iid = guid(
    0xb87b_eb7b,
    0x8d29,
    0x423f,
    [0xae, 0x4d, 0x65, 0x82, 0xc1, 0x01, 0x75, 0xac],
);
pub(crate) const IID_IVMRFILTERCONFIG: Iid = guid(
    0x9e55_30c5,
    0x7034,
    0x48b4,
    [0xbb, 0x46, 0x0b, 0x8a, 0x6e, 0xfc, 0x8e, 0x36],
);
pub(crate) const IID_IVMRWINDOWLESSCONTROL: Iid = guid(
    0x0eb1_088c,
    0x4dcd,
    0x46f0,
    [0x87, 0x8f, 0x39, 0xda, 0xe8, 0x6a, 0x51, 0xb7],
);
pub(crate) const MEDIASUBTYPE_ARGB32: Iid = guid(
    0x773c_9ac0,
    0x3274,
    0x11d0,
    [0xb7, 0x24, 0x00, 0xaa, 0x00, 0x6c, 0x1a, 0x01],
);
pub(crate) const FORMAT_VIDEOINFO2: Iid = guid(
    0xf72a_76a0,
    0xeb0a,
    0x11d0,
    [0xac, 0xe4, 0x00, 0x00, 0xc0, 0xcc, 0x16, 0xba],
);

pub(crate) const IID_IAMCERTIFIEDOUTPUTPROTECTION: Iid = guid(
    0x6feded3e,
    0x0ff1,
    0x4901,
    [0xa2, 0xf1, 0x43, 0xf7, 0x01, 0x2c, 0x85, 0x15],
);
pub(crate) const IID_IAMFILTERMISCFLAGS: Iid = guid(
    0x2dd74950,
    0xa890,
    0x11d1,
    [0xab, 0xe8, 0x00, 0xa0, 0xc9, 0x05, 0xf3, 0x75],
);
pub(crate) const IID_IKSPROPERTYSET: Iid = guid(
    0x31efac30,
    0x515c,
    0x11d0,
    [0xa9, 0xaa, 0x00, 0xaa, 0x00, 0x61, 0xbe, 0x93],
);
pub(crate) const IID_IQUALITYCONTROL: Iid = guid(
    0x56a868a5,
    0x0ad4,
    0x11ce,
    [0xb0, 0x3a, 0x00, 0x20, 0xaf, 0x0b, 0xa7, 0x70],
);
pub(crate) const IID_IQUALPROP: Iid = guid(
    0x1bd0ecb0,
    0xf8e2,
    0x11ce,
    [0xaa, 0xc6, 0x00, 0x20, 0xaf, 0x0b, 0x99, 0xa3],
);
pub(crate) const IID_IVMRASPECTRATIOCONTROL: Iid = guid(
    0xede80b5c,
    0xbad6,
    0x4623,
    [0xb5, 0x37, 0x65, 0x58, 0x6c, 0x9f, 0x8d, 0xfd],
);
pub(crate) const IID_IVMRDEINTERLACECONTROL: Iid = guid(
    0xbb057577,
    0x0db8,
    0x4e6a,
    [0x87, 0xa7, 0x1a, 0x8c, 0x9a, 0x50, 0x5a, 0x0f],
);
pub(crate) const IID_IVMRMIXERBITMAP: Iid = guid(
    0x1e673275,
    0x0257,
    0x40aa,
    [0xaf, 0x20, 0x7c, 0x60, 0x8d, 0x4a, 0x04, 0x28],
);
pub(crate) const IID_IVMRMIXERCONTROL: Iid = guid(
    0x1c1a17b0,
    0xbed0,
    0x415d,
    [0x97, 0x4b, 0xdc, 0x66, 0x96, 0x13, 0x15, 0x99],
);
pub(crate) const IID_IVMRMONITORCONFIG: Iid = guid(
    0x9cf0b1b6,
    0xfbaa,
    0x4b7f,
    [0x88, 0xcf, 0xcf, 0x1f, 0x13, 0x0a, 0x0d, 0xce],
);
pub(crate) const IID_IVMRSURFACEALLOCATORNOTIFY: Iid = guid(
    0xaada05a8,
    0x5a4e,
    0x4729,
    [0xaf, 0x0b, 0xce, 0xa2, 0x7a, 0xed, 0x51, 0xe2],
);
pub(crate) const IID_IAMVIDEOACCELERATOR: Iid = guid(
    0x256a6a22,
    0xfbad,
    0x11d1,
    [0x82, 0xbf, 0x00, 0xa0, 0xc9, 0x69, 0x6c, 0x8f],
);
pub(crate) const IID_IOVERLAY: Iid = guid(
    0x56a868a1,
    0x0ad4,
    0x11ce,
    [0xb0, 0x3a, 0x00, 0x20, 0xaf, 0x0b, 0xa7, 0x70],
);

const VMRPROTECTION_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("KeyExchange", Conv::Stdcall { argc: 4 }, 3),
    ("SessionSequenceStart", Conv::Stdcall { argc: 2 }, 4),
    ("ProtectionCommand", Conv::Stdcall { argc: 2 }, 5),
    ("ProtectionStatus", Conv::Stdcall { argc: 3 }, 6),
];
const VMRMISC_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("GetMiscFlags", Conv::Stdcall { argc: 1 }, 3),
];
const VMRPROPERTIES_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("Set", Conv::Stdcall { argc: 7 }, 3),
    ("Get", Conv::Stdcall { argc: 8 }, 4),
    ("QuerySupported", Conv::Stdcall { argc: 4 }, 5),
];
const VMRQUALITY_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("Notify", Conv::Stdcall { argc: 8 }, 3),
    ("SetSink", Conv::Stdcall { argc: 2 }, 4),
];
const VMRSTATISTICS_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("FramesDroppedInRenderer", Conv::Stdcall { argc: 2 }, 3),
    ("FramesDrawn", Conv::Stdcall { argc: 2 }, 4),
    ("AvgFrameRate", Conv::Stdcall { argc: 2 }, 5),
    ("Jitter", Conv::Stdcall { argc: 2 }, 6),
    ("AvgSyncOffset", Conv::Stdcall { argc: 2 }, 7),
    ("DevSyncOffset", Conv::Stdcall { argc: 2 }, 8),
];
const VMRASPECT_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("GetAspectRatioMode", Conv::Stdcall { argc: 2 }, 3),
    ("SetAspectRatioMode", Conv::Stdcall { argc: 2 }, 4),
];
const VMRDEINTERLACE_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("GetNumberOfDeinterlaceModes", Conv::Stdcall { argc: 4 }, 3),
    ("GetDeinterlaceModeCaps", Conv::Stdcall { argc: 4 }, 4),
    ("GetDeinterlaceMode", Conv::Stdcall { argc: 3 }, 5),
    ("SetDeinterlaceMode", Conv::Stdcall { argc: 3 }, 6),
    ("GetDeinterlacePrefs", Conv::Stdcall { argc: 2 }, 7),
    ("SetDeinterlacePrefs", Conv::Stdcall { argc: 2 }, 8),
    ("GetActualDeinterlaceMode", Conv::Stdcall { argc: 3 }, 9),
];
const VMRBITMAP_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("SetAlphaBitmap", Conv::Stdcall { argc: 2 }, 3),
    ("UpdateAlphaBitmapParameters", Conv::Stdcall { argc: 2 }, 4),
    ("GetAlphaBitmapParameters", Conv::Stdcall { argc: 2 }, 5),
];
const VMRMIXER_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("SetAlpha", Conv::Stdcall { argc: 3 }, 3),
    ("GetAlpha", Conv::Stdcall { argc: 3 }, 4),
    ("SetZOrder", Conv::Stdcall { argc: 3 }, 5),
    ("GetZOrder", Conv::Stdcall { argc: 3 }, 6),
    ("SetOutputRect", Conv::Stdcall { argc: 3 }, 7),
    ("SetBackgroundClr", Conv::Stdcall { argc: 2 }, 8),
    ("GetBackgroundClr", Conv::Stdcall { argc: 2 }, 9),
    ("SetMixingPrefs", Conv::Stdcall { argc: 2 }, 10),
    ("GetMixingPrefs", Conv::Stdcall { argc: 2 }, 11),
];
const VMRMONITOR_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("SetMonitor", Conv::Stdcall { argc: 2 }, 3),
    ("GetMonitor", Conv::Stdcall { argc: 2 }, 4),
    ("SetDefaultMonitor", Conv::Stdcall { argc: 2 }, 5),
    ("GetDefaultMonitor", Conv::Stdcall { argc: 2 }, 6),
    ("GetAvailableMonitors", Conv::Stdcall { argc: 4 }, 7),
];
const VMRNOTIFY_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("AdviseSurfaceAllocator", Conv::Stdcall { argc: 3 }, 3),
    ("SetDDrawDevice", Conv::Stdcall { argc: 3 }, 4),
    ("ChangeDDrawDevice", Conv::Stdcall { argc: 3 }, 5),
    ("RestoreDDrawSurfaces", Conv::Stdcall { argc: 1 }, 6),
    ("NotifyEvent", Conv::Stdcall { argc: 4 }, 7),
    ("SetBorderColor", Conv::Stdcall { argc: 2 }, 8),
];
const VMRACCELERATOR_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("GetVideoAcceleratorGUIDs", Conv::Stdcall { argc: 3 }, 3),
    ("GetUncompFormatsSupported", Conv::Stdcall { argc: 4 }, 4),
    ("GetInternalMemInfo", Conv::Stdcall { argc: 4 }, 5),
    ("GetCompBufferInfo", Conv::Stdcall { argc: 5 }, 6),
    ("GetInternalCompBufferInfo", Conv::Stdcall { argc: 3 }, 7),
    ("BeginFrame", Conv::Stdcall { argc: 2 }, 8),
    ("EndFrame", Conv::Stdcall { argc: 2 }, 9),
    ("GetBuffer", Conv::Stdcall { argc: 6 }, 10),
    ("ReleaseBuffer", Conv::Stdcall { argc: 3 }, 11),
    ("Execute", Conv::Stdcall { argc: 8 }, 12),
    ("QueryRenderStatus", Conv::Stdcall { argc: 4 }, 13),
    ("DisplayFrame", Conv::Stdcall { argc: 3 }, 14),
];
const VMROVERLAY_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("GetPalette", Conv::Stdcall { argc: 3 }, 3),
    ("SetPalette", Conv::Stdcall { argc: 3 }, 4),
    ("GetDefaultColorKey", Conv::Stdcall { argc: 2 }, 5),
    ("GetColorKey", Conv::Stdcall { argc: 2 }, 6),
    ("SetColorKey", Conv::Stdcall { argc: 2 }, 7),
    ("GetWindowHandle", Conv::Stdcall { argc: 2 }, 8),
    ("GetClipList", Conv::Stdcall { argc: 4 }, 9),
    ("GetVideoPosition", Conv::Stdcall { argc: 3 }, 10),
    ("Advise", Conv::Stdcall { argc: 3 }, 11),
    ("Unadvise", Conv::Stdcall { argc: 1 }, 12),
];

const VMR_MODE_WINDOWED: u32 = 1;
const VMR_MODE_WINDOWLESS: u32 = 2;
const VMR_MODE_RENDERLESS: u32 = 4;
const VMR_MAX_STREAMS: u32 = 16;
const VMR_ARMODE_NONE: u32 = 0;
const VMR_ARMODE_LETTER_BOX: u32 = 1;
const EC_COMPLETE: u32 = 1;
const EC_ERRORABORT: u32 = 3;
const E_FAIL: u32 = 0x8000_4005;
const VFW_S_NO_STOP_TIME: u32 = 0x0004_0270;
const VFW_E_INVALIDMEDIATYPE: u32 = 0x8004_0200;
const WS_CHILD: u32 = 0x4000_0000;
const WS_CLIPSIBLINGS: u32 = 0x0400_0000;
const POLL_US: u64 = 10_000;
const MAX_VIDEO_DIMENSION: u32 = 8192;

pub(crate) struct Vmr {
    pub device: u32,
    pub surface_allocator: u32,
    pub presenter: u32,
    pub cookie: u32,
    pub surfaces: Vec<u32>,
    pub surface_next: usize,
    pub hwnd: u32,
    pub drain: u32,
    pub closed: bool,
    pub mode: u32,
    pub streams: u32,
    pub prefs: u32,
    pub aspect_mode: u32,
    pub color_key: u32,
    pub wake: Handle,
    pub flushing: bool,
    stream_generation: u64,
    pub stopping: bool,
    pub eos: bool,
    pub complete_sent: bool,
    pub prerolled: bool,
    pub allocator: u32,
    pub output: Option<RawVideoOutput>,
    sample_pool: Vec<Vec<u8>>,
    bgra_pool: Vec<Vec<u8>>,
}

impl Vmr {
    pub fn new(env: &mut Env<'_>) -> Self {
        let wake = env.sys.objects.insert(Object::Event {
            manual_reset: true,
            signaled: false,
        });
        Self {
            device: 0,
            surface_allocator: 0,
            presenter: 0,
            cookie: 0,
            surfaces: Vec::new(),
            surface_next: 0,
            hwnd: 0,
            drain: 0,
            closed: false,
            mode: 0,
            streams: 0,
            prefs: 0,
            aspect_mode: VMR_ARMODE_NONE,
            color_key: 0,
            wake,
            flushing: false,
            stream_generation: 0,
            stopping: false,
            eos: false,
            complete_sent: false,
            prerolled: false,
            allocator: 0,
            output: None,
            sample_pool: Vec::new(),
            bgra_pool: Vec::new(),
        }
    }

    pub fn new_evr(env: &mut Env<'_>) -> Self {
        let mut vmr = Self::new(env);
        vmr.mode = VMR_MODE_WINDOWLESS;
        vmr.streams = 1;
        vmr
    }

    fn take_sample_buf(&mut self, len: usize) -> Vec<u8> {
        let mut buf = self.sample_pool.pop().unwrap_or_default();
        buf.resize(len, 0);
        buf
    }

    fn return_sample_buf(&mut self, mut buf: Vec<u8>) {
        if self.sample_pool.len() < 2 && buf.capacity() > 0 && buf.capacity() <= 32 * 1024 * 1024 {
            buf.clear();
            self.sample_pool.push(buf);
        }
    }

    fn take_bgra_buf(&mut self) -> Vec<u8> {
        self.bgra_pool.pop().unwrap_or_default()
    }

    fn return_bgra_buf(&mut self, mut buf: Vec<u8>) {
        if self.bgra_pool.len() < 2 && buf.capacity() > 0 && buf.capacity() <= 32 * 1024 * 1024 {
            buf.clear();
            self.bgra_pool.push(buf);
        }
    }
}

pub(super) const FILTER_CONFIG_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("SetImageCompositor", Conv::Stdcall { argc: 2 }, 3),
    ("SetNumberOfStreams", Conv::Stdcall { argc: 2 }, 4),
    ("GetNumberOfStreams", Conv::Stdcall { argc: 2 }, 5),
    ("SetRenderingPrefs", Conv::Stdcall { argc: 2 }, 6),
    ("GetRenderingPrefs", Conv::Stdcall { argc: 2 }, 7),
    ("SetRenderingMode", Conv::Stdcall { argc: 2 }, 8),
    ("GetRenderingMode", Conv::Stdcall { argc: 2 }, 9),
];

pub(super) const WINDOWLESS_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("GetNativeVideoSize", Conv::Stdcall { argc: 5 }, 3),
    ("GetMinIdealVideoSize", Conv::Stdcall { argc: 3 }, 4),
    ("GetMaxIdealVideoSize", Conv::Stdcall { argc: 3 }, 5),
    ("SetVideoPosition", Conv::Stdcall { argc: 3 }, 6),
    ("GetVideoPosition", Conv::Stdcall { argc: 3 }, 7),
    ("GetAspectRatioMode", Conv::Stdcall { argc: 2 }, 8),
    ("SetAspectRatioMode", Conv::Stdcall { argc: 2 }, 9),
    ("SetVideoClippingWindow", Conv::Stdcall { argc: 2 }, 10),
    ("RepaintVideo", Conv::Stdcall { argc: 3 }, 11),
    ("DisplayModeChanged", Conv::Stdcall { argc: 1 }, 12),
    ("GetCurrentImage", Conv::Stdcall { argc: 2 }, 13),
    ("SetBorderColor", Conv::Stdcall { argc: 2 }, 14),
    ("GetBorderColor", Conv::Stdcall { argc: 2 }, 15),
    ("SetColorKey", Conv::Stdcall { argc: 2 }, 16),
    ("GetColorKey", Conv::Stdcall { argc: 2 }, 17),
];

pub(super) fn interface_methods(interface: &str) -> Option<&'static [(&'static str, Conv, u16)]> {
    match interface {
        "IAMCertifiedOutputProtection" => Some(VMRPROTECTION_METHODS),
        "IAMFilterMiscFlags" => Some(VMRMISC_METHODS),
        "IKsPropertySet" => Some(VMRPROPERTIES_METHODS),
        "IQualityControl" => Some(VMRQUALITY_METHODS),
        "IQualProp" => Some(VMRSTATISTICS_METHODS),
        "IVMRAspectRatioControl" => Some(VMRASPECT_METHODS),
        "IVMRDeinterlaceControl" => Some(VMRDEINTERLACE_METHODS),
        "IVMRMixerBitmap" => Some(VMRBITMAP_METHODS),
        "IVMRMixerControl" => Some(VMRMIXER_METHODS),
        "IVMRMonitorConfig" => Some(VMRMONITOR_METHODS),
        "IVMRSurfaceAllocatorNotify" => Some(VMRNOTIFY_METHODS),
        "IAMVideoAccelerator" => Some(VMRACCELERATOR_METHODS),
        "IOverlay" => Some(VMROVERLAY_METHODS),
        "IVMRFilterConfig" => Some(FILTER_CONFIG_METHODS),
        "IVMRWindowlessControl" => Some(WINDOWLESS_METHODS),
        _ => None,
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct PixelFormat {
    sub: Iid,
    width: u32,
    height: u32,
    top_down: bool,
    frame_100ns: i64,
}

fn parse_video_format(mt: &MediaType) -> Option<PixelFormat> {
    if mt.major != MEDIATYPE_VIDEO || mt.sub == amovie(0xe436_eb7a) {
        return None;
    }
    let header_offset = if mt.format_type == FORMAT_VIDEOINFO && mt.format.len() >= 88 {
        48
    } else if mt.format_type == FORMAT_VIDEOINFO2 && mt.format.len() >= 112 {
        72
    } else {
        return None;
    };
    let word = |at: usize| u32::from_le_bytes(mt.format[at..at + 4].try_into().unwrap());
    let bmi_size = word(header_offset);
    if bmi_size < 40 {
        return None;
    }
    let width = word(header_offset + 4) as i32;
    let raw_height = word(header_offset + 8) as i32;
    if width <= 0 || raw_height == 0 {
        return None;
    }
    let height = raw_height.unsigned_abs();
    if width as u32 > MAX_VIDEO_DIMENSION || height > MAX_VIDEO_DIMENSION {
        return None;
    }
    let frame_100ns = i64::from_le_bytes(mt.format[40..48].try_into().unwrap());
    let depth = (word(header_offset + 12) >> 16) as u16;
    let uyvy = mt.sub == MEDIASUBTYPE_UYVY;
    if uyvy && (depth != 16 || width % 2 != 0) {
        return None;
    }
    let sub = match depth {
        32 => {
            if mt.sub == MEDIASUBTYPE_ARGB32 {
                MEDIASUBTYPE_ARGB32
            } else {
                MEDIASUBTYPE_RGB32
            }
        }
        24 => MEDIASUBTYPE_RGB24,
        16 if mt.sub == MEDIASUBTYPE_RGB565 => MEDIASUBTYPE_RGB565,
        16 if mt.sub == MEDIASUBTYPE_RGB555 => MEDIASUBTYPE_RGB555,
        16 if uyvy => mt.sub,
        _ => return None,
    };
    let top_down = raw_height < 0 || uyvy;
    Some(PixelFormat {
        sub,
        width: width as u32,
        height,
        top_down,
        frame_100ns,
    })
}

pub(crate) fn accepts_input(mt: &MediaType) -> bool {
    if mt.sub == MEDIASUBTYPE_UYVY {
        return connects_input(mt);
    }
    mt.major == MEDIATYPE_VIDEO
        && matches!(mt.format_type, FORMAT_VIDEOINFO | FORMAT_VIDEOINFO2)
        && [
            GUID_NULL,
            MEDIASUBTYPE_RGB32,
            MEDIASUBTYPE_ARGB32,
            MEDIASUBTYPE_RGB24,
            MEDIASUBTYPE_RGB565,
            MEDIASUBTYPE_RGB555,
        ]
        .contains(&mt.sub)
}

pub(crate) fn connects_input(mt: &MediaType) -> bool {
    parse_video_format(mt).is_some()
}

pub(crate) fn video_info_from_media_type(mt: &MediaType) -> Option<VideoInfo> {
    let fmt = parse_video_format(mt)?;
    let frame_rate = if fmt.frame_100ns > 0 {
        (10_000_000, fmt.frame_100ns.min(i64::from(i32::MAX)) as i32)
    } else {
        (30, 1)
    };
    Some(VideoInfo {
        codec: "rgb".into(),
        width: fmt.width,
        height: fmt.height,
        frame_rate,
    })
}

/// Show the windowed renderer through USER before graph startup.
pub(crate) fn show_windows(env: &mut Env<'_>, graph: u32, then: Then) -> Outcome {
    let hwnd = state(env).filters.values().find_map(|f| {
        let v = f.vmr.as_ref()?;
        (f.graph == graph && v.mode <= VMR_MODE_WINDOWED && v.hwnd != 0).then_some(v.hwnd)
    });
    let video = &state(env).graphs[&graph].video;
    if let Some(hwnd) = hwnd
        && video.auto_show
        && (video.owner == 0 || video.owner == hwnd)
    {
        state(env)
            .graphs
            .get_mut(&graph)
            .unwrap()
            .video
            .set_visible(true);
        video::window::user(env, "ShowWindow", vec![hwnd, 5], move |env, _| {
            then(env, Vec::new())
        })
    } else {
        then(env, Vec::new())
    }
}

pub(crate) fn release_window(env: &mut Env<'_>, this: u32) -> Option<Outcome> {
    let filter = filter::host_pin(env, this)
        .map(|pin| env.ext.get::<State>().pins[&pin].filter)
        .or_else(|| canonical(env, this))?;
    let f = state(env).filters.get(&filter)?;
    let hwnd = f.vmr.as_ref()?.hwnd;
    if hwnd == 0 {
        return None;
    }
    let com = state(env).com;
    let id = com.identity::<Obj>(&env.sys.objects, filter)?;
    if com.references(&env.sys.objects, id) != Some(1) {
        return None;
    }
    Some(video::window::user(
        env,
        "DestroyWindow",
        vec![hwnd],
        move |env, _| {
            state(env)
                .filters
                .get_mut(&filter)
                .unwrap()
                .vmr
                .as_mut()
                .unwrap()
                .hwnd = 0;
            let v = state(env)
                .filters
                .get_mut(&filter)
                .unwrap()
                .vmr
                .as_mut()
                .unwrap();
            let calls = [v.device, v.surface_allocator, v.presenter]
                .into_iter()
                .filter(|&p| p != 0)
                .map(|p| Call(p, 2, vec![]))
                .collect();
            v.device = 0;
            v.surface_allocator = 0;
            v.presenter = 0;
            chain(
                env,
                calls,
                Vec::new(),
                Box::new(move |env, _| Outcome::Return(release(env, this))),
            )
        },
    ))
}

fn notify_call(env: &mut Env<'_>, filter: u32, method: &str) -> Outcome {
    let a1 = env.arg(1);
    match method {
        "SetDDrawDevice" | "ChangeDDrawDevice" => {
            let v = filter_vmr(env, filter).unwrap();
            let old = std::mem::replace(&mut v.device, a1);
            let mut calls = VecDeque::new();
            if a1 != 0 {
                calls.push_back(Call(a1, 1, vec![]));
            }
            if old != 0 {
                calls.push_back(Call(old, 2, vec![]));
            }
            chain(
                env,
                calls,
                Vec::new(),
                Box::new(|_, _| Outcome::Return(S_OK)),
            )
        }
        "AdviseSurfaceAllocator" => {
            let allocator = env.arg(2);
            if !filter_vmr(env, filter).unwrap().surfaces.is_empty() {
                return Outcome::Return(VFW_E_WRONG_STATE);
            }
            let Some(scratch) = alloc(env, 20) else {
                return Outcome::Return(E_OUTOFMEMORY);
            };
            let iid = guid(
                0xce70_4fe7,
                0xe71e,
                0x41fb,
                [0xba, 0xa2, 0xc4, 0x40, 0x3e, 0x11, 0x82, 0xf5],
            );
            let _ = env.cpu.write(scratch, &iid);
            guest_call(
                env,
                allocator,
                0,
                vec![scratch, scratch + 16],
                move |env, hr| {
                    let presenter = env.cpu.read_u32(scratch + 16).unwrap_or(0);
                    free(env, scratch);
                    if hr != S_OK {
                        return Outcome::Return(hr);
                    }
                    let v = filter_vmr(env, filter).unwrap();
                    let old_allocator = std::mem::replace(&mut v.surface_allocator, allocator);
                    let old_presenter = std::mem::replace(&mut v.presenter, presenter);
                    v.cookie = a1;
                    let mut calls = VecDeque::from([Call(allocator, 1, vec![])]);
                    for p in [old_allocator, old_presenter] {
                        if p != 0 {
                            calls.push_back(Call(p, 2, vec![]));
                        }
                    }
                    chain(
                        env,
                        calls,
                        Vec::new(),
                        Box::new(|_, _| Outcome::Return(S_OK)),
                    )
                },
            )
        }
        "RestoreDDrawSurfaces" => Outcome::Return(S_OK),
        "NotifyEvent" => {
            let graph = state(env).filters[&filter].graph;
            graph::notify(env, graph, a1, env.arg(2), env.arg(3));
            graph::flush_posts(env, Box::new(|_, _| Outcome::Return(S_OK)))
        }
        _ => Outcome::Return(E_NOTIMPL),
    }
}

/// Allocate renderless surfaces only when the upstream allocator is configured.
pub(crate) fn allocated(env: &mut Env<'_>, allocator: u32) -> Option<Outcome> {
    let filter = state(env).filters.iter().find_map(|(&id, f)| {
        f.vmr
            .as_ref()
            .filter(|v| v.allocator == allocator && v.mode == VMR_MODE_RENDERLESS)
            .map(|_| id)
    })?;
    let (owner, cookie) = {
        let v = filter_vmr(env, filter)?;
        (v.surface_allocator, v.cookie)
    };
    let mt = connected_type(env, filter)?;
    let fmt = parse_video_format(mt)?;
    let (width, height) = (fmt.width, fmt.height);
    // present_renderless writes the converted BGRA rows, including for UYVY input.
    let rgb = MediaType::video_rgb(MEDIASUBTYPE_RGB32, width, height, fmt.frame_100ns);
    let word = |at: usize| u32::from_le_bytes(mt.format[at..at + 4].try_into().unwrap());
    let aspect = (
        word(24).wrapping_sub(word(16)),
        word(28).wrapping_sub(word(20)),
    );
    let Ok(count) = env.cpu.read_u32(env.arg(1)) else {
        return Some(Outcome::Return(E_POINTER));
    };
    let Some(scratch) = alloc(env, 112) else {
        return Some(Outcome::Return(E_OUTOFMEMORY));
    };
    let raw: Vec<u8> = [
        0x14,
        scratch + 40,
        0,
        aspect.0,
        aspect.1,
        count,
        count,
        0,
        width,
        height,
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    let _ = env.cpu.write(scratch, &raw);
    let _ = env.cpu.write(scratch + 40, &rgb.format[48..88]);
    let _ = env.cpu.write_u32(scratch + 80, count);
    Some(guest_call(
        env,
        owner,
        3,
        vec![cookie, scratch, scratch + 80, scratch + 84],
        move |env, hr| {
            if hr != S_OK {
                free(env, scratch);
                return Outcome::Return(hr);
            }
            let surface = env.cpu.read_u32(scratch + 84).unwrap();
            let count = env.cpu.read_u32(scratch + 80).unwrap();
            let v = filter_vmr(env, filter).unwrap();
            v.surfaces = vec![surface];
            v.surface_next = count as usize - 1;
            guest_call(env, surface, 1, vec![], move |env, _| {
                collect_surfaces(env, filter, scratch, count)
            })
        },
    ))
}

fn collect_surfaces(env: &mut Env<'_>, filter: u32, scratch: u32, count: u32) -> Outcome {
    let v = filter_vmr(env, filter).unwrap();
    if v.surfaces.len() == count as usize {
        free(env, scratch);
        return Outcome::Return(S_OK);
    }
    let previous = *v.surfaces.last().unwrap();
    let _ = env.cpu.write(scratch + 88, &[0; 16]);
    let _ = env.cpu.write_u32(scratch + 88, 0x10);
    guest_call(
        env,
        previous,
        12,
        vec![scratch + 88, scratch + 84],
        move |env, hr| {
            if hr != S_OK {
                free(env, scratch);
                return Outcome::Return(hr);
            }
            let surface = env.cpu.read_u32(scratch + 84).unwrap();
            filter_vmr(env, filter).unwrap().surfaces.push(surface);
            collect_surfaces(env, filter, scratch, count)
        },
    )
}

fn connected_type<'a>(env: &'a Env<'_>, filter: u32) -> Option<&'a MediaType> {
    let s = env.ext.get::<State>();
    s.filters[&filter]
        .pins
        .iter()
        .map(|p| &s.pins[p])
        .find(|p| p.peer != 0)?
        .mt
        .as_ref()
}

pub(crate) fn disconnect_calls(env: &mut Env<'_>, pin: u32) -> VecDeque<Call> {
    let filter = state(env).pins[&pin].filter;
    // Renderless surfaces belong to the filter and remain live for its other inputs.
    if connected_type(env, filter).is_some() {
        return VecDeque::new();
    }
    let Some(v) = filter_vmr(env, filter) else {
        return VecDeque::new();
    };
    if v.surfaces.is_empty() {
        return VecDeque::new();
    }
    let mut calls: VecDeque<_> = std::mem::take(&mut v.surfaces)
        .into_iter()
        .rev()
        .map(|p| Call(p, 2, vec![]))
        .collect();
    calls.push_back(Call(v.surface_allocator, 4, vec![v.cookie]));
    calls
}

pub(crate) fn supports(env: &Env<'_>, filter: u32, iid: Iid) -> bool {
    let Some(vmr) = env
        .ext
        .get::<State>()
        .filters
        .get(&filter)
        .and_then(|f| f.vmr.as_ref())
    else {
        return true;
    };
    match iid {
        IID_IBASICVIDEO | IID_IBASICVIDEO2 | IID_IVIDEOWINDOW => vmr.mode <= VMR_MODE_WINDOWED,
        IID_IVMRWINDOWLESSCONTROL => vmr.mode == VMR_MODE_WINDOWLESS,
        IID_IVMRSURFACEALLOCATORNOTIFY => vmr.mode == VMR_MODE_RENDERLESS,
        IID_IVMRMONITORCONFIG => vmr.mode != VMR_MODE_RENDERLESS,
        IID_IVMRMIXERCONTROL => vmr.streams != 0,
        _ => true,
    }
}

/// Result of the renderer's latest Pause/Run transition.
pub(crate) fn transition_result(env: &mut Env<'_>, filter: u32) -> u32 {
    let state = env.ext.get::<State>();
    let f = &state.filters[&filter];
    let connected = f.pins.iter().any(|pin| state.pins[pin].peer != 0);
    let v = f.vmr.as_ref().unwrap();
    if connected
        && f.state != graph::STOPPED
        && !v.prerolled
        && !v.eos
        && !(f.state == graph::RUNNING && v.closed)
    {
        S_FALSE
    } else {
        S_OK
    }
}

/// Current IBaseFilter::GetState result, without waiting.
pub(crate) fn state_result(env: &mut Env<'_>, filter: u32) -> u32 {
    if transition_result(env, filter) == S_FALSE {
        0x0004_0237
    } else {
        S_OK
    }
}

fn filter_vmr<'a>(env: &'a mut Env<'_>, filter: u32) -> Option<&'a mut Vmr> {
    state(env).filters.get_mut(&filter)?.vmr.as_mut()
}

fn writable(env: &Env<'_>, pointer: u32, len: u32) -> bool {
    pointer != 0 && env.cpu.accessible(pointer, len, Prot::WRITE)
}

fn write_word(env: &mut Env<'_>, pointer: u32, value: u32) -> u32 {
    if !writable(env, pointer, 4) || env.cpu.write_u32(pointer, value).is_err() {
        E_POINTER
    } else {
        S_OK
    }
}

fn read_rect(env: &Env<'_>, pointer: u32) -> Result<Rect, u32> {
    if pointer == 0 {
        return Err(E_POINTER);
    }
    let mut raw = [0u8; 16];
    env.cpu.read(pointer, &mut raw).map_err(|_| E_POINTER)?;
    let word = |at: usize| i32::from_le_bytes(raw[at..at + 4].try_into().unwrap());
    let (left, top, right, bottom) = (word(0), word(4), word(8), word(12));
    let (Some(width), Some(height)) = (right.checked_sub(left), bottom.checked_sub(top)) else {
        return Err(E_INVALIDARG);
    };
    Ok(Rect {
        left,
        top,
        width,
        height,
    })
}

fn write_rect(env: &mut Env<'_>, pointer: u32, rect: Rect) -> u32 {
    if !writable(env, pointer, 16) {
        return E_POINTER;
    }
    let Some(right) = rect.left.checked_add(rect.width) else {
        return E_INVALIDARG;
    };
    let Some(bottom) = rect.top.checked_add(rect.height) else {
        return E_INVALIDARG;
    };
    let bytes: Vec<u8> = [rect.left, rect.top, right, bottom]
        .into_iter()
        .flat_map(i32::to_le_bytes)
        .collect();
    if env.cpu.write(pointer, &bytes).is_err() {
        E_POINTER
    } else {
        S_OK
    }
}

pub(crate) fn call(env: &mut Env<'_>, face: Face, method: &str, this: u32) -> Option<Outcome> {
    let object = canonical(env, this)?;
    let filter = state(env).pins.get(&object).map_or(object, |p| p.filter);
    if !state(env).filters.contains_key(&filter) {
        return None;
    }
    let result = match face {
        Face::VmrNotify => return Some(notify_call(env, filter, method)),
        Face::VmrFilterConfig => config_call(env, filter, method),
        Face::VmrWindowlessControl => windowless_call(env, filter, method),
        Face::VmrMisc if method == "GetMiscFlags" => 1,
        Face::VmrOverlay if method == "GetWindowHandle" => {
            let hwnd = filter_vmr(env, filter)?.hwnd;
            write_word(env, env.arg(1), hwnd)
        }
        Face::BasicVideo => return Some(video::window::vmr_basic_call(env, filter, method)),
        Face::VideoWindow => return Some(video::window::vmr_window_call(env, filter, method)),
        _ => return None,
    };
    Some(Outcome::Return(result))
}

fn config_call(env: &mut Env<'_>, filter: u32, method: &str) -> u32 {
    let a1 = env.arg(1);
    let graph = state(env).filters[&filter].graph;
    match method {
        "SetImageCompositor" => {
            if a1 == 0 {
                S_OK
            } else {
                adv_abi::warn_unavailable(
                    env,
                    "IVMRFilterConfig::SetImageCompositor",
                    "custom VMR image compositors are not supported",
                );
                E_NOTIMPL
            }
        }
        "SetNumberOfStreams" => {
            if !(1..=VMR_MAX_STREAMS).contains(&a1) {
                return E_INVALIDARG;
            }
            const NAMES: [&str; 16] = [
                "VMR Input0",
                "VMR Input1",
                "VMR Input2",
                "VMR Input3",
                "VMR Input4",
                "VMR Input5",
                "VMR Input6",
                "VMR Input7",
                "VMR Input8",
                "VMR Input9",
                "VMR Input10",
                "VMR Input11",
                "VMR Input12",
                "VMR Input13",
                "VMR Input14",
                "VMR Input15",
            ];
            let count = state(env).filters[&filter].pins.len();
            for &name in NAMES.iter().take(a1 as usize).skip(count) {
                if let Err(hr) = filter::new_pin(env, filter, INPUT, name, MEDIATYPE_VIDEO, None) {
                    return hr;
                }
            }
            filter_vmr(env, filter).unwrap().streams = a1;
            S_OK
        }
        "GetNumberOfStreams" => {
            let value = filter_vmr(env, filter).unwrap().streams;
            if value == 0 {
                0x8004_0296
            } else {
                write_word(env, a1, value)
            }
        }
        "SetRenderingPrefs" => {
            filter_vmr(env, filter).unwrap().prefs = a1;
            S_OK
        }
        "GetRenderingPrefs" => {
            let value = filter_vmr(env, filter).unwrap().prefs;
            write_word(env, a1, value)
        }
        "SetRenderingMode" => {
            if !matches!(
                a1,
                VMR_MODE_WINDOWED | VMR_MODE_WINDOWLESS | VMR_MODE_RENDERLESS
            ) {
                return E_INVALIDARG;
            }
            let vmr = filter_vmr(env, filter).unwrap();
            if vmr.mode != 0 {
                return VFW_E_WRONG_STATE;
            }
            vmr.mode = a1;
            if a1 != VMR_MODE_WINDOWED
                && let Some(g) = state(env).graphs.get_mut(&graph)
            {
                g.video.auto_show = false;
            }
            S_OK
        }
        "GetRenderingMode" => {
            let value = filter_vmr(env, filter).unwrap().mode.max(VMR_MODE_WINDOWED);
            write_word(env, a1, value)
        }
        _ => E_NOTIMPL,
    }
}

fn connected_info(env: &Env<'_>, filter: u32) -> (u32, Option<VideoInfo>) {
    let state = env.ext.get::<State>();
    let graph = state.filters[&filter].graph;
    let info = if graph != 0 {
        video::info(env, graph)
    } else {
        connected_type(env, filter).and_then(video_info_from_media_type)
    };
    (graph, info)
}

fn letterbox_destination(position: Rect, info: &VideoInfo) -> Option<Rect> {
    if position.width <= 0 || position.height <= 0 || info.width == 0 || info.height == 0 {
        return None;
    }
    let pw = i64::from(position.width);
    let ph = i64::from(position.height);
    let vw = i64::from(info.width);
    let vh = i64::from(info.height);
    let (w, h) = if pw * vh <= ph * vw {
        (pw, (pw * vh / vw).max(1))
    } else {
        ((ph * vw / vh).max(1), ph)
    };
    Some(Rect {
        left: ((pw - w) / 2) as i32,
        top: ((ph - h) / 2) as i32,
        width: w as i32,
        height: h as i32,
    })
}

fn windowless_call(env: &mut Env<'_>, filter: u32, method: &str) -> u32 {
    let (graph, info) = connected_info(env, filter);
    match method {
        "GetNativeVideoSize" => {
            let (lp_w, lp_h, lp_ar_w, lp_ar_h) = (env.arg(1), env.arg(2), env.arg(3), env.arg(4));
            if lp_w == 0 || lp_h == 0 {
                return E_POINTER;
            }
            let (w, h) = info.map_or((0, 0), |i| (i.width, i.height));
            for &(ptr, val) in &[(lp_w, w), (lp_h, h), (lp_ar_w, w), (lp_ar_h, h)] {
                if ptr != 0 && write_word(env, ptr, val) != S_OK {
                    return E_POINTER;
                }
            }
            S_OK
        }
        "GetMinIdealVideoSize" | "GetMaxIdealVideoSize" => {
            let (lp_w, lp_h) = (env.arg(1), env.arg(2));
            if lp_w == 0 && lp_h == 0 {
                return E_POINTER;
            }
            let (w, h) = info.map_or((0, 0), |i| (i.width, i.height));
            for &(ptr, val) in &[(lp_w, w), (lp_h, h)] {
                if ptr != 0 && write_word(env, ptr, val) != S_OK {
                    return E_POINTER;
                }
            }
            S_OK
        }
        "SetVideoPosition" => {
            if graph == 0 {
                return E_UNEXPECTED;
            }
            let (src_ptr, dst_ptr) = (env.arg(1), env.arg(2));
            let src = if src_ptr != 0 {
                let r = match read_rect(env, src_ptr) {
                    Ok(r) => r,
                    Err(e) => return e,
                };
                if r.width <= 0 || r.height <= 0 {
                    return E_INVALIDARG;
                }
                if let Some(ref i) = info
                    && (r.left < 0
                        || r.top < 0
                        || i64::from(r.left) + i64::from(r.width) > i64::from(i.width)
                        || i64::from(r.top) + i64::from(r.height) > i64::from(i.height))
                {
                    return E_INVALIDARG;
                }
                Some(r)
            } else {
                None
            };
            let dst = if dst_ptr != 0 {
                let r = match read_rect(env, dst_ptr) {
                    Ok(r) => r,
                    Err(e) => return e,
                };
                if r.width <= 0 || r.height <= 0 {
                    return E_INVALIDARG;
                }
                Some(r)
            } else {
                None
            };
            let aspect = filter_vmr(env, filter).unwrap().aspect_mode;
            let Some(g) = state(env).graphs.get_mut(&graph) else {
                return E_UNEXPECTED;
            };
            if let Some(src) = src {
                g.video.source = Some(src);
            }
            if let Some(dst) = dst {
                g.video.position = Some(dst);
                g.video.destination = (aspect == VMR_ARMODE_LETTER_BOX)
                    .then(|| info.as_ref().and_then(|i| letterbox_destination(dst, i)))
                    .flatten();
            }
            if info.is_some() {
                video::refresh(env, graph)
            } else {
                S_OK
            }
        }
        "GetVideoPosition" => {
            if graph == 0 {
                return E_UNEXPECTED;
            }
            let (src_ptr, dst_ptr) = (env.arg(1), env.arg(2));
            let Some(info) = info else {
                return VFW_E_NOT_CONNECTED;
            };
            let (src_rect, abs_dst) = {
                let w = &state(env).graphs[&graph].video;
                let pos = w.effective_position(&info);
                let dst = w.effective_destination(&info);
                (
                    w.effective_source(&info),
                    Rect {
                        left: pos.left + dst.left,
                        top: pos.top + dst.top,
                        width: dst.width,
                        height: dst.height,
                    },
                )
            };
            if src_ptr != 0 && write_rect(env, src_ptr, src_rect) != S_OK {
                return E_POINTER;
            }
            if dst_ptr != 0 && write_rect(env, dst_ptr, abs_dst) != S_OK {
                return E_POINTER;
            }
            S_OK
        }
        "GetAspectRatioMode" => {
            let value = filter_vmr(env, filter).unwrap().aspect_mode;
            write_word(env, env.arg(1), value)
        }
        "SetAspectRatioMode" => match env.arg(1) {
            VMR_ARMODE_NONE | VMR_ARMODE_LETTER_BOX => {
                filter_vmr(env, filter).unwrap().aspect_mode = env.arg(1);
                S_OK
            }
            _ => E_INVALIDARG,
        },
        "SetVideoClippingWindow" => {
            let hwnd = env.arg(1);
            if graph == 0 {
                return E_UNEXPECTED;
            }
            if hwnd != 0 && video::owner_geometry(env, hwnd).is_none() {
                return E_INVALIDARG;
            }
            let Some(g) = state(env).graphs.get_mut(&graph) else {
                return E_UNEXPECTED;
            };
            g.video.owner = hwnd;
            if hwnd != 0 {
                g.video.style = WS_CHILD | WS_CLIPSIBLINGS;
                g.video.visible = true;
                g.video.auto_show = false;
            } else {
                g.video.visible = false;
            }
            if info.is_some() {
                video::refresh(env, graph)
            } else {
                S_OK
            }
        }
        "RepaintVideo" | "DisplayModeChanged" => {
            if graph != 0 && info.is_some() {
                video::refresh(env, graph)
            } else {
                S_OK
            }
        }
        "GetCurrentImage" => {
            let output = env.arg(1);
            if !writable(env, output, 4) {
                return E_POINTER;
            }
            if graph == 0 {
                return E_UNEXPECTED;
            }
            let Some(info) = info else {
                return VFW_E_NOT_CONNECTED;
            };
            let bytes = match super::video::window::current_image_dib(env, graph, &info) {
                Ok(bytes) => bytes,
                Err(error) => return error,
            };
            let dib = adv_os::com::task_alloc(env, bytes.len() as u32);
            if dib == 0 {
                return E_OUTOFMEMORY;
            }
            if env.cpu.write(dib, &bytes).is_err() || env.cpu.write_u32(output, dib).is_err() {
                adv_os::com::task_free(env, dib);
                return E_POINTER;
            }
            S_OK
        }
        "SetBorderColor" => {
            if graph == 0 {
                return E_UNEXPECTED;
            }
            let color = env.arg(1);
            if color > 0x00ff_ffff {
                return E_INVALIDARG;
            }
            state(env)
                .graphs
                .get_mut(&graph)
                .unwrap()
                .video
                .border_color = color;
            if info.is_some() {
                video::refresh(env, graph)
            } else {
                S_OK
            }
        }
        "GetBorderColor" => {
            if graph == 0 {
                return E_UNEXPECTED;
            }
            let color = state(env).graphs[&graph].video.border_color;
            write_word(env, env.arg(1), color)
        }
        "SetColorKey" => {
            filter_vmr(env, filter).unwrap().color_key = env.arg(1);
            S_OK
        }
        "GetColorKey" => {
            let key = filter_vmr(env, filter).unwrap().color_key;
            write_word(env, env.arg(1), key)
        }
        _ => E_NOTIMPL,
    }
}

pub(crate) fn state_changed(env: &mut Env<'_>, filter: u32, value: u32, previous: u32) {
    let connected = {
        let s = state(env);
        s.filters[&filter].pins.iter().any(|p| s.pins[p].peer != 0)
    };
    let Some(v) = filter_vmr(env, filter) else {
        return;
    };
    let (wake, allocator) = (v.wake, v.allocator);
    v.stopping = false;
    let mut deliver_eos = false;
    if value == graph::STOPPED {
        v.stream_generation = v.stream_generation.wrapping_add(1);
        v.prerolled = false;
        v.flushing = false;
        v.eos = false;
        v.complete_sent = false;
        v.closed = false;
    } else if value == graph::PAUSED && previous != graph::PAUSED {
        v.prerolled = false;
    } else if value == graph::RUNNING && v.eos && !v.complete_sent && !v.flushing {
        v.complete_sent = true;
        deliver_eos = true;
    }
    if allocator != 0 && value == graph::STOPPED {
        sample::decommit(env, allocator);
    }
    env.sys.set_event(wake);
    if value == graph::RUNNING && !connected {
        deliver_eos = true;
    }
    if deliver_eos {
        let graph = state(env).filters[&filter].graph;
        if graph != 0 && state(env).graphs.contains_key(&graph) {
            graph::notify(env, graph, EC_COMPLETE, 0, 0);
        }
    }
}

pub(crate) fn begin_stop(env: &mut Env<'_>, graph: u32) {
    let items: Vec<(Handle, u32)> = state(env)
        .filters
        .values_mut()
        .filter(|f| f.graph == graph)
        .filter_map(|f| {
            let v = f.vmr.as_mut()?;
            v.stopping = true;
            Some((v.wake, v.allocator))
        })
        .collect();
    for (wake, allocator) in items {
        if allocator != 0 {
            sample::decommit(env, allocator);
        }
        env.sys.set_event(wake);
    }
}

pub(crate) fn destroyed(env: &mut Env<'_>, vmr: Vmr) {
    if vmr.allocator != 0 {
        sample::decommit(env, vmr.allocator);
        release(env, vmr.allocator);
    }
    env.sys.objects.close(vmr.wake);
}

/// Connected guest-fed `Role::VideoRenderer` filters expected to deliver EC_COMPLETE.
pub(crate) fn renderers(env: &Env<'_>, graph: u32) -> u32 {
    let state = env.ext.get::<State>();
    state
        .filters
        .values()
        .filter(|f| f.graph == graph && f.role == super::filter::Role::VideoRenderer)
        .filter(|f| {
            f.pins.iter().any(|p| {
                let pin = &state.pins[p];
                pin.dir == INPUT && (pin.peer == 0 || !state.pins.contains_key(&pin.peer))
            })
        })
        .count() as u32
}

/// Guest sources connected directly or indirectly to a host video renderer.
pub(crate) fn upstream_filters(env: &Env<'_>, graph: u32) -> Vec<u32> {
    let state = env.ext.get::<State>();
    let mut sources = Vec::new();
    for m in &state.graphs[&graph].members {
        if m.host.is_some() {
            continue;
        }
        let connected_to_host_renderer = state.filters.values().any(|f| {
            f.graph == graph
                && f.role == super::filter::Role::VideoRenderer
                && f.pins.iter().any(|p| {
                    state.pins[p].peer != 0 && !state.pins.contains_key(&state.pins[p].peer)
                })
        });
        if connected_to_host_renderer {
            sources.push(m.filter);
        }
    }
    sources
}

pub(crate) fn pin_method(env: &mut Env<'_>, pin: u32, method: &str) -> Option<Outcome> {
    let p = state(env).pins.get(&pin)?;
    if p.dir != INPUT {
        return None;
    }
    let filter = p.filter;
    let f = state(env).filters.get(&filter)?;
    let (filter_state, graph) = (f.state, f.graph);
    match method {
        "BeginFlush" => {
            let v = filter_vmr(env, filter)?;
            let wake = v.wake;
            v.flushing = true;
            v.stream_generation = v.stream_generation.wrapping_add(1);
            env.sys.set_event(wake);
            Some(Outcome::Return(S_OK))
        }
        "EndFlush" => {
            let v = filter_vmr(env, filter)?;
            v.flushing = false;
            v.eos = false;
            v.complete_sent = false;
            v.prerolled = false;
            Some(Outcome::Return(S_OK))
        }
        "NewSegment" => {
            let v = filter_vmr(env, filter)?;
            v.stream_generation = v.stream_generation.wrapping_add(1);
            v.eos = false;
            v.complete_sent = false;
            v.prerolled = false;
            let wake = v.wake;
            env.sys.set_event(wake);
            Some(Outcome::Return(S_OK))
        }
        "EndOfStream" => {
            let v = filter_vmr(env, filter)?;
            if filter_state == graph::STOPPED || v.flushing || v.stopping {
                return Some(Outcome::Return(S_OK));
            }
            let wake = (!v.eos).then_some(v.wake);
            v.eos = true;
            let notify = filter_state == graph::RUNNING && !v.complete_sent;
            if notify {
                v.complete_sent = true;
            }
            if let Some(wake) = wake {
                env.sys.set_event(wake);
            }
            if notify && state(env).graphs.contains_key(&graph) {
                graph::notify(env, graph, EC_COMPLETE, 0, 0);
                return Some(graph::flush_posts(
                    env,
                    Box::new(|_, _| Outcome::Return(S_OK)),
                ));
            }
            Some(Outcome::Return(S_OK))
        }
        _ => None,
    }
}

pub(crate) fn input_method(env: &mut Env<'_>, pin: u32, method: &str) -> Option<Outcome> {
    let filter = state(env).pins[&pin].filter;
    let r = |value: u32| Some(Outcome::Return(value));
    match method {
        "GetAllocator" => {
            let output = env.arg(1);
            if output == 0 {
                return r(E_POINTER);
            }
            let existing = filter_vmr(env, filter)?.allocator;
            let allocator = if existing != 0 {
                existing
            } else {
                match sample::create_allocator(env, 0, 0) {
                    Ok(allocator) => {
                        filter_vmr(env, filter)?.allocator = allocator;
                        allocator
                    }
                    Err(error) => return r(error),
                }
            };
            add_ref(env, allocator);
            r(if env.cpu.write_u32(output, allocator).is_ok() {
                S_OK
            } else {
                E_POINTER
            })
        }
        "NotifyAllocator" => {
            let allocator = filter_vmr(env, filter)?.allocator;
            r(if env.arg(1) != 0 && env.arg(1) == allocator {
                S_OK
            } else {
                E_FAIL
            })
        }
        "GetAllocatorRequirements" => r(E_NOTIMPL),
        "ReceiveCanBlock" => r(S_OK),
        "Receive" => Some(receive(env, pin, env.arg(1))),
        "ReceiveMultiple" => {
            let processed = env.arg(3);
            if !writable(env, processed, 4) || env.cpu.write_u32(processed, 0).is_err() {
                return r(E_POINTER);
            }
            let count = env.arg(2).min(64);
            let samples: Vec<u32> = (0..count)
                .map(|i| env.cpu.read_u32(env.arg(1) + i * 4).unwrap_or(0))
                .collect();
            Some(receive_each(env, pin, samples, processed, 0))
        }
        _ => None,
    }
}

type Done = Box<dyn FnOnce(&mut Env<'_>, u32) -> Outcome>;

fn receive_each(
    env: &mut Env<'_>,
    pin: u32,
    mut samples: Vec<u32>,
    processed: u32,
    done_count: u32,
) -> Outcome {
    if samples.is_empty() {
        return Outcome::Return(S_OK);
    }
    let sample = samples.remove(0);
    receive_then(
        env,
        pin,
        sample,
        Box::new(move |env, hr| {
            if hr != S_OK {
                return Outcome::Return(hr);
            }
            let next_count = done_count + 1;
            let _ = env.cpu.write_u32(processed, next_count);
            receive_each(env, pin, samples, processed, next_count)
        }),
    )
}

fn receive(env: &mut Env<'_>, pin: u32, sample: u32) -> Outcome {
    receive_then(env, pin, sample, Box::new(|_, hr| Outcome::Return(hr)))
}

struct ReadSample {
    bytes: Vec<u8>,
    start_100ns: Option<i64>,
    end_100ns: Option<i64>,
}

fn receive_then(env: &mut Env<'_>, pin: u32, sample: u32, done: Done) -> Outcome {
    if sample == 0 {
        return done(env, E_POINTER);
    }
    let Some(p) = state(env).pins.get(&pin) else {
        return done(env, E_UNEXPECTED);
    };
    let (filter, peer, mt) = (p.filter, p.peer, p.mt.clone());
    if peer == 0 {
        return done(env, VFW_E_NOT_CONNECTED);
    }
    let Some(fmt) = mt.as_ref().and_then(parse_video_format) else {
        return done(env, VFW_E_INVALIDMEDIATYPE);
    };
    let Some(f) = state(env).filters.get(&filter) else {
        return done(env, E_UNEXPECTED);
    };
    let (filter_state, graph) = (f.state, f.graph);
    let Some(v) = f.vmr.as_ref() else {
        return done(env, E_UNEXPECTED);
    };
    if v.flushing || v.stopping {
        return done(env, S_FALSE);
    }
    if v.closed {
        return done(env, E_UNEXPECTED);
    }
    if filter_state == graph::STOPPED {
        return done(env, VFW_E_WRONG_STATE);
    }
    let delivery = Delivery {
        filter,
        graph,
        generation: v.stream_generation,
    };
    if let Some(s) = canonical(env, sample).and_then(|c| state(env).samples.get(&c).cloned()) {
        let len = s.actual as usize;
        let mut bytes =
            filter_vmr(env, filter).map_or_else(|| vec![0u8; len], |v| v.take_sample_buf(len));
        if len > 0 && env.cpu.read(s.buffer, &mut bytes).is_err() {
            if let Some(v) = filter_vmr(env, filter) {
                v.return_sample_buf(bytes);
            }
            return done(env, E_POINTER);
        }
        return present_sample(
            env,
            delivery,
            fmt,
            ReadSample {
                bytes,
                start_100ns: s.time.map(|(start, _)| start),
                end_100ns: s.time.map(|(_, end)| end),
            },
            done,
        );
    }
    read_guest_sample(env, filter, sample, move |env, result| match result {
        Ok(read) => present_sample(env, delivery, fmt, read, done),
        Err(hr) => done(env, hr),
    })
}

fn read_guest_sample(
    env: &mut Env<'_>,
    filter: u32,
    sample: u32,
    then: impl FnOnce(&mut Env<'_>, Result<ReadSample, u32>) -> Outcome + 'static,
) -> Outcome {
    let Some(scratch) = alloc(env, 24) else {
        return then(env, Err(E_OUTOFMEMORY));
    };
    guest_call(env, sample, 3, vec![scratch], move |env, hr| {
        let ptr = env.cpu.read_u32(scratch).unwrap_or(0);
        if hr != S_OK || ptr == 0 {
            free(env, scratch);
            return then(env, Err(if hr != S_OK { hr } else { E_POINTER }));
        }
        guest_call(env, sample, 11, vec![], move |env, actual| {
            let len = (actual as i32).max(0) as usize;
            let mut bytes = env
                .ext
                .try_get_mut::<State>()
                .and_then(|s| s.filters.get_mut(&filter)?.vmr.as_mut())
                .map_or_else(|| vec![0u8; len], |v| v.take_sample_buf(len));
            if len > 0 && env.cpu.read(ptr, &mut bytes).is_err() {
                if let Some(v) = env
                    .ext
                    .try_get_mut::<State>()
                    .and_then(|s| s.filters.get_mut(&filter)?.vmr.as_mut())
                {
                    v.return_sample_buf(bytes);
                }
                free(env, scratch);
                return then(env, Err(E_POINTER));
            }
            guest_call(
                env,
                sample,
                5,
                vec![scratch + 8, scratch + 16],
                move |env, time_hr| {
                    let start_100ns = matches!(time_hr, S_OK | VFW_S_NO_STOP_TIME)
                        .then(|| read_i64(env, scratch + 8))
                        .flatten();
                    let end_100ns = (time_hr == S_OK)
                        .then(|| read_i64(env, scratch + 16))
                        .flatten();
                    free(env, scratch);
                    then(
                        env,
                        Ok(ReadSample {
                            bytes,
                            start_100ns,
                            end_100ns,
                        }),
                    )
                },
            )
        })
    })
}

#[derive(Clone, Copy)]
struct Delivery {
    filter: u32,
    graph: u32,
    generation: u64,
}

impl Delivery {
    fn cancelled(self, v: &Vmr) -> bool {
        self.generation != v.stream_generation || v.flushing || v.stopping
    }

    fn current(self, env: &mut Env<'_>) -> bool {
        filter_vmr(env, self.filter).is_some_and(|v| !self.cancelled(v))
    }
}

fn present_sample(
    env: &mut Env<'_>,
    delivery: Delivery,
    fmt: PixelFormat,
    sample: ReadSample,
    done: Done,
) -> Outcome {
    let mut bgra = filter_vmr(env, delivery.filter).map_or_else(Vec::new, Vmr::take_bgra_buf);
    let conv = to_bgra_into(&sample.bytes, fmt, &mut bgra);
    if let Some(v) = filter_vmr(env, delivery.filter) {
        v.return_sample_buf(sample.bytes);
    }
    if let Err(hr) = conv {
        if let Some(v) = filter_vmr(env, delivery.filter) {
            v.return_bgra_buf(bgra);
        }
        return done(env, hr);
    }
    wait_due(env, delivery, sample.start_100ns, move |env, hr| {
        if hr != S_OK {
            if let Some(v) = filter_vmr(env, delivery.filter) {
                v.return_bgra_buf(bgra);
            }
            return done(env, hr);
        }
        if filter_vmr(env, delivery.filter).unwrap().mode == VMR_MODE_RENDERLESS {
            return present_renderless(
                env,
                delivery,
                fmt,
                sample.start_100ns,
                sample.end_100ns,
                bgra,
                done,
            );
        }
        let pts_us = (sample.start_100ns.unwrap_or(0).max(0) / 10) as u64;
        publish_frame(env, delivery, fmt, pts_us, bgra, done)
    })
}

fn wait_due(
    env: &mut Env<'_>,
    delivery: Delivery,
    start_100ns: Option<i64>,
    then: impl FnOnce(&mut Env<'_>, u32) -> Outcome + 'static,
) -> Outcome {
    let Delivery { filter, graph, .. } = delivery;
    let (filter_state, cancelled, prerolled, wake) = {
        let Some(f) = state(env).filters.get(&filter) else {
            return then(env, VFW_E_WRONG_STATE);
        };
        let Some(v) = f.vmr.as_ref() else {
            return then(env, VFW_E_WRONG_STATE);
        };
        (f.state, delivery.cancelled(v), v.prerolled, v.wake)
    };
    if cancelled {
        return then(env, S_FALSE);
    }
    if filter_state == graph::STOPPED || !state(env).graphs.contains_key(&graph) {
        return then(env, VFW_E_WRONG_STATE);
    }
    let clock = graph::clock_sample(env);
    if let Some(g) = state(env).graphs.get_mut(&graph) {
        g.sync_origin(clock);
    }
    let now = clock.guest_us;
    let position = state(env).graphs[&graph].position(clock);
    let wait_us = if filter_state == graph::RUNNING {
        let Some(due) = start_100ns else {
            return then(env, S_OK);
        };
        if position >= due {
            return then(env, S_OK);
        }
        (((due - position) / 10) as u64).min(POLL_US * 10)
    } else if !prerolled {
        return then(env, S_OK);
    } else {
        POLL_US
    };
    env.sys.reset_event(wake);
    Outcome::block(
        Wait::Object {
            handle: wake,
            deadline: Some(now + wait_us.max(1)),
        },
        move |env, _| wait_due(env, delivery, start_100ns, then),
    )
}

fn publish_frame(
    env: &mut Env<'_>,
    delivery: Delivery,
    fmt: PixelFormat,
    pts_us: u64,
    bgra: Vec<u8>,
    done: Done,
) -> Outcome {
    let Delivery { filter, graph, .. } = delivery;
    let Some(v) = filter_vmr(env, filter) else {
        return done(env, VFW_E_WRONG_STATE);
    };
    if delivery.cancelled(v) {
        v.return_bgra_buf(bgra);
        return done(env, S_FALSE);
    }
    let output = v.output.get_or_insert_with(RawVideoOutput::new);
    let frame = match output.push_bgra_slice(pts_us, fmt.width, fmt.height, &bgra) {
        Ok(frame) => {
            v.return_bgra_buf(bgra);
            frame
        }
        Err(adv_device::media::Error::Decode(message)) if message.contains("exhausted") => {
            let wake = v.wake;
            let now = env.sys.clock.now_us();
            env.sys.reset_event(wake);
            return Outcome::block(
                Wait::Object {
                    handle: wake,
                    deadline: Some(now + 1000),
                },
                move |env, _| publish_frame(env, delivery, fmt, pts_us, bgra, done),
            );
        }
        Err(_) => {
            v.return_bgra_buf(bgra);
            if state(env).graphs.contains_key(&graph) {
                graph::notify(env, graph, EC_ERRORABORT, E_FAIL, 0);
                return graph::flush_posts(env, Box::new(move |env, _| done(env, E_FAIL)));
            }
            return done(env, E_FAIL);
        }
    };
    match video::publish(env, graph, frame) {
        Ok(outcome) => {
            filter_vmr(env, filter).unwrap().prerolled = true;
            env.ext.get_or_default::<Playback>().video_frames += 1;
            match outcome {
                Some(outcome) => after(
                    env,
                    outcome,
                    Box::new(move |env, _| hold_sample(env, delivery, done)),
                ),
                None => hold_sample(env, delivery, done),
            }
        }
        Err(hr) => {
            if state(env).graphs.contains_key(&graph) {
                graph::notify(env, graph, EC_ERRORABORT, hr, 0);
                return graph::flush_posts(env, Box::new(move |env, _| done(env, hr)));
            }
            done(env, hr)
        }
    }
}

fn present_renderless(
    env: &mut Env<'_>,
    delivery: Delivery,
    fmt: PixelFormat,
    start: Option<i64>,
    end: Option<i64>,
    bgra: Vec<u8>,
    done: Done,
) -> Outcome {
    let filter = delivery.filter;
    let v = filter_vmr(env, filter).unwrap();
    let (owner, presenter, cookie) = (v.surface_allocator, v.presenter, v.cookie);
    let surface = v.surfaces[v.surface_next];
    v.surface_next = if v.surface_next == 0 {
        v.surfaces.len() - 1
    } else {
        v.surface_next - 1
    };
    let Some(scratch) = alloc(env, 124) else {
        return done(env, E_OUTOFMEMORY);
    };
    let _ = env.cpu.write_u32(scratch, 124);
    guest_call(env, surface, 25, vec![0, scratch, 1, 0], move |env, hr| {
        if hr != S_OK {
            if let Some(v) = filter_vmr(env, filter) {
                v.return_bgra_buf(bgra);
            }
            free(env, scratch);
            return done(env, hr);
        }
        let pitch = env.cpu.read_u32(scratch + 16).unwrap();
        let pixels = env.cpu.read_u32(scratch + 36).unwrap();
        let row_bytes = fmt.width * 4;
        let copied = pitch >= row_bytes
            && bgra
                .chunks_exact(row_bytes as usize)
                .enumerate()
                .all(|(y, row)| env.cpu.write(pixels + y as u32 * pitch, row).is_ok());
        if let Some(v) = filter_vmr(env, filter) {
            v.return_bgra_buf(bgra);
        }
        guest_call(env, surface, 32, vec![0], move |env, _| {
            if !copied {
                free(env, scratch);
                return done(env, E_FAIL);
            }
            if !delivery.current(env) {
                free(env, scratch);
                return done(env, S_FALSE);
            }
            guest_call(env, owner, 5, vec![cookie, surface, 0], move |env, hr| {
                if hr != S_OK {
                    free(env, scratch);
                    return done(env, hr);
                }
                if !delivery.current(env) {
                    free(env, scratch);
                    return done(env, S_FALSE);
                }
                let Some(mt) = connected_type(env, filter) else {
                    free(env, scratch);
                    return done(env, VFW_E_NOT_CONNECTED);
                };
                let word =
                    |at: usize| u32::from_le_bytes(mt.format[at..at + 4].try_into().unwrap());
                let mut info = [0u8; 72];
                info[0..4].copy_from_slice(&(if start.is_some() { 8u32 } else { 0 }).to_le_bytes());
                info[4..8].copy_from_slice(&surface.to_le_bytes());
                info[8..16].copy_from_slice(&start.unwrap_or(0).to_le_bytes());
                info[16..24].copy_from_slice(&end.unwrap_or(0).to_le_bytes());
                info[24..28].copy_from_slice(&word(24).wrapping_sub(word(16)).to_le_bytes());
                info[28..32].copy_from_slice(&word(28).wrapping_sub(word(20)).to_le_bytes());
                let _ = env.cpu.write(scratch, &info);
                guest_call(env, presenter, 5, vec![cookie, scratch], move |env, hr| {
                    free(env, scratch);
                    if hr != S_OK {
                        return done(env, hr);
                    }
                    if !delivery.current(env) {
                        return done(env, S_FALSE);
                    }
                    filter_vmr(env, filter).unwrap().prerolled = true;
                    hold_sample(env, delivery, done)
                })
            })
        })
    })
}

fn hold_sample(env: &mut Env<'_>, delivery: Delivery, done: Done) -> Outcome {
    let Some(f) = state(env).filters.get(&delivery.filter) else {
        return done(env, S_OK);
    };
    let v = f.vmr.as_ref().unwrap();
    if v.closed {
        return done(env, E_UNEXPECTED);
    }
    if f.state != graph::PAUSED || delivery.cancelled(v) {
        return done(env, S_OK);
    }
    let wake = v.wake;
    env.sys.reset_event(wake);
    Outcome::block(
        Wait::Object {
            handle: wake,
            deadline: None,
        },
        move |env, _| hold_sample(env, delivery, done),
    )
}

fn to_bgra_into(src: &[u8], fmt: PixelFormat, dst: &mut Vec<u8>) -> Result<(), u32> {
    let width = fmt.width as usize;
    let height = fmt.height as usize;
    let bpp = if fmt.sub == MEDIASUBTYPE_RGB32 || fmt.sub == MEDIASUBTYPE_ARGB32 {
        4
    } else if fmt.sub == MEDIASUBTYPE_RGB24 {
        3
    } else {
        2
    };
    let src_stride = (width * bpp + 3) & !3;
    if src.len() < src_stride * height {
        return Err(E_INVALIDARG);
    }
    dst.resize(width * height * 4, 0);
    for y in 0..height {
        let src_y = if fmt.top_down { y } else { height - 1 - y };
        let srow = &src[src_y * src_stride..src_y * src_stride + width * bpp];
        let drow = &mut dst[y * width * 4..(y + 1) * width * 4];
        if fmt.sub == MEDIASUBTYPE_RGB32 {
            for (s, d) in srow
                .as_chunks::<4>()
                .0
                .iter()
                .zip(drow.as_chunks_mut::<4>().0.iter_mut())
            {
                d[0] = s[0];
                d[1] = s[1];
                d[2] = s[2];
                d[3] = 0xff;
            }
        } else if fmt.sub == MEDIASUBTYPE_ARGB32 {
            drow.copy_from_slice(srow);
        } else if fmt.sub == MEDIASUBTYPE_RGB24 {
            for (s, d) in srow
                .as_chunks::<3>()
                .0
                .iter()
                .zip(drow.as_chunks_mut::<4>().0.iter_mut())
            {
                d[0] = s[0];
                d[1] = s[1];
                d[2] = s[2];
                d[3] = 0xff;
            }
        } else if fmt.sub == MEDIASUBTYPE_UYVY {
            for (s, d) in srow
                .as_chunks::<4>()
                .0
                .iter()
                .zip(drow.as_chunks_mut::<8>().0.iter_mut())
            {
                let u = i32::from(s[0]) - 128;
                let y0 = (i32::from(s[1]) - 16).max(0);
                let v = i32::from(s[2]) - 128;
                let y1 = (i32::from(s[3]) - 16).max(0);
                let r_off = 409 * v + 128;
                let g_off = -100 * u - 208 * v + 128;
                let b_off = 516 * u + 128;
                for (i, yv) in [y0, y1].into_iter().enumerate() {
                    let c = 298 * yv;
                    d[i * 4] = ((c + b_off) >> 8).clamp(0, 255) as u8;
                    d[i * 4 + 1] = ((c + g_off) >> 8).clamp(0, 255) as u8;
                    d[i * 4 + 2] = ((c + r_off) >> 8).clamp(0, 255) as u8;
                    d[i * 4 + 3] = 0xff;
                }
            }
        } else if fmt.sub == MEDIASUBTYPE_RGB565 {
            for (s, d) in srow
                .as_chunks::<2>()
                .0
                .iter()
                .zip(drow.as_chunks_mut::<4>().0.iter_mut())
            {
                let p = u16::from_le_bytes([s[0], s[1]]);
                let r5 = ((p >> 11) & 0x1f) as u8;
                let g6 = ((p >> 5) & 0x3f) as u8;
                let b5 = (p & 0x1f) as u8;
                d[0] = (b5 << 3) | (b5 >> 2);
                d[1] = (g6 << 2) | (g6 >> 4);
                d[2] = (r5 << 3) | (r5 >> 2);
                d[3] = 0xff;
            }
        } else {
            for (s, d) in srow
                .as_chunks::<2>()
                .0
                .iter()
                .zip(drow.as_chunks_mut::<4>().0.iter_mut())
            {
                let p = u16::from_le_bytes([s[0], s[1]]);
                let r5 = ((p >> 10) & 0x1f) as u8;
                let g5 = ((p >> 5) & 0x1f) as u8;
                let b5 = (p & 0x1f) as u8;
                d[0] = (b5 << 3) | (b5 >> 2);
                d[1] = (g5 << 3) | (g5 >> 2);
                d[2] = (r5 << 3) | (r5 >> 2);
                d[3] = 0xff;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use adv_cpu::backend::{Guest, GuestExt, Reg};
    use adv_device::surface::VideoLayer;

    use super::*;
    use crate::dshow::tests::{DATA, STACK, activate, machine, method};

    fn query(m: &mut adv_machine::Machine<adv_cpu::JitCpu>, iface: u32, iid: Iid) -> u32 {
        m.cpu.write(DATA, &iid).unwrap();
        assert_eq!(
            method(m, "IBaseFilter::QueryInterface", &[iface, DATA, DATA + 16]),
            S_OK
        );
        m.cpu.read_u32(DATA + 16).unwrap()
    }

    fn setup_windowless() -> (
        adv_machine::Machine<adv_cpu::JitCpu>,
        u32,
        u32,
        u32,
        u32,
        u32,
    ) {
        let mut m = machine();
        m.ext.insert(VideoProvider {
            window: |_, _, hwnd| {
                (hwnd == 0x200).then_some(VideoWindowGeometry {
                    width: 800,
                    height: 600,
                    origin: (10, 20),
                    canvas: (1024, 768),
                    visible: true,
                })
            },
            update: |ext, _, _, layer| {
                let updates = ext.get_or_default::<Vec<Option<VideoLayer>>>();
                updates.push(layer);
                Ok(updates.len() as u64)
            },
            completed: |_, _| None,
        });
        let graph = activate(&mut m, CLSID_FILTERGRAPH, IID_IFILTERGRAPH2);
        let control = query(&mut m, graph, IID_IMEDIACONTROL);
        let vmr = activate(&mut m, CLSID_VIDEO_MIXING_RENDERER, IID_IBASEFILTER);
        assert_eq!(
            method(&mut m, "IFilterGraph2::AddFilter", &[graph, vmr, 0]),
            S_OK
        );

        let config = query(&mut m, vmr, IID_IVMRFILTERCONFIG);
        assert_eq!(
            method(&mut m, "IVMRFilterConfig::SetRenderingMode", &[config, 2]),
            S_OK
        );
        assert_eq!(
            method(&mut m, "IVMRFilterConfig::SetNumberOfStreams", &[config, 1]),
            S_OK
        );
        let windowless = query(&mut m, vmr, IID_IVMRWINDOWLESSCONTROL);

        // Locate VMR input pin ("VMR Input0") and connect a guest output pin.
        let name: Vec<u8> = "VMR Input0"
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        m.cpu.write(DATA + 64, &name).unwrap();
        assert_eq!(
            method(&mut m, "IBaseFilter::FindPin", &[vmr, DATA + 64, DATA]),
            S_OK
        );
        let input_pin = m.cpu.read_u32(DATA).unwrap();

        // Install a dummy guest pin vtable whose AddRef (slot 1) returns S_OK.
        let guest_vt = DATA + 1024;
        let guest_pin = DATA + 1100;
        let add_ref_ret = DATA + 1200;
        m.cpu
            .write(add_ref_ret, &[0xb8, 1, 0, 0, 0, 0xc2, 4, 0])
            .unwrap();
        m.cpu.write_u32(guest_vt + 4, add_ref_ret).unwrap();
        m.cpu.write_u32(guest_pin, guest_vt).unwrap();

        let mt = MediaType::video_rgb(MEDIASUBTYPE_RGB32, 2, 2, 333_333);
        let mt_addr = DATA + 256;
        let fmt_addr = DATA + 512;
        m.cpu.write(fmt_addr, &mt.format).unwrap();
        let mut raw_mt = [0u8; MEDIA_TYPE_SIZE as usize];
        raw_mt[0..16].copy_from_slice(&mt.major);
        raw_mt[16..32].copy_from_slice(&mt.sub);
        raw_mt[32..36].copy_from_slice(&1u32.to_le_bytes());
        raw_mt[40..44].copy_from_slice(&mt.sample_size.to_le_bytes());
        raw_mt[44..60].copy_from_slice(&mt.format_type);
        raw_mt[64..68].copy_from_slice(&(mt.format.len() as u32).to_le_bytes());
        raw_mt[68..72].copy_from_slice(&fmt_addr.to_le_bytes());
        m.cpu.write(mt_addr, &raw_mt).unwrap();

        // IPin::ReceiveConnection succeeds before SetVideoClippingWindow.
        let mut env = Env {
            context: m.sys.current,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: 0,
        };
        let thunk = env
            .sys
            .thunks
            .iter()
            .find(|(_, t)| t.name == "IPin::ReceiveConnection")
            .unwrap()
            .0;
        env.thunk = thunk;
        env.cpu.set_reg(Reg::Esp, STACK);
        for (i, word) in [input_pin, guest_pin, mt_addr].into_iter().enumerate() {
            env.cpu.write_u32(STACK + 4 + i as u32 * 4, word).unwrap();
        }
        let hr = match filter::call(&mut env, Face::Pin, "ReceiveConnection", input_pin).unwrap() {
            Outcome::Call {
                target, args, then, ..
            } => {
                assert_eq!(target, add_ref_ret);
                assert_eq!(args, vec![guest_pin]);
                match then(&mut env, adv_machine::Resume::Returned(1)) {
                    Outcome::Return(hr) => hr,
                    _ => panic!("unexpected continuation"),
                }
            }
            Outcome::Return(hr) => hr,
            _ => panic!("unexpected ReceiveConnection outcome"),
        };
        assert_eq!(hr, S_OK);
        (m, graph, control, windowless, input_pin, config)
    }

    // spec: MEDIA-VIDEO-8, MEDIA-VIDEO-9
    #[test]
    fn rendering_mode_locks_and_mixing_adds_pins_without_changing_mode() {
        let mut m = machine();
        let filter = activate(&mut m, CLSID_VIDEO_MIXING_RENDERER, IID_IBASEFILTER);
        let config = query(&mut m, filter, IID_IVMRFILTERCONFIG);
        assert_eq!(
            method(
                &mut m,
                "IVMRFilterConfig::GetNumberOfStreams",
                &[config, DATA]
            ),
            0x8004_0296
        );
        assert_eq!(
            method(&mut m, "IVMRFilterConfig::SetNumberOfStreams", &[config, 3]),
            S_OK
        );
        assert_eq!(
            method(
                &mut m,
                "IVMRFilterConfig::GetNumberOfStreams",
                &[config, DATA]
            ),
            S_OK
        );
        assert_eq!(m.cpu.read_u32(DATA).unwrap(), 3);
        assert_eq!(m.ext.get::<State>().filters[&filter].pins.len(), 3);
        assert_eq!(
            method(&mut m, "IBaseFilter::EnumPins", &[filter, DATA]),
            S_OK
        );
        let pins = m.cpu.read_u32(DATA).unwrap();
        assert_eq!(method(&mut m, "IBaseFilter::AddRef", &[filter]), 4);
        assert_eq!(method(&mut m, "IBaseFilter::Release", &[filter]), 3);
        assert_eq!(method(&mut m, "IEnumPins::Next", &[pins, 1, DATA, 0]), S_OK);
        let pin = m.cpu.read_u32(DATA).unwrap();
        assert_eq!(method(&mut m, "IPin::AddRef", &[pin]), 5);
        assert_eq!(method(&mut m, "IPin::Release", &[pin]), 4);
        assert_eq!(method(&mut m, "IPin::Release", &[pin]), 3);
        assert_eq!(method(&mut m, "IEnumPins::Release", &[pins]), 0);
        assert_eq!(
            method(&mut m, "IVMRFilterConfig::SetRenderingMode", &[config, 4]),
            S_OK
        );
        assert_eq!(
            method(&mut m, "IVMRFilterConfig::SetRenderingMode", &[config, 2]),
            VFW_E_WRONG_STATE
        );
        m.cpu.write(DATA, &IID_IVMRWINDOWLESSCONTROL).unwrap();
        assert_eq!(
            method(
                &mut m,
                "IBaseFilter::QueryInterface",
                &[filter, DATA, DATA + 16]
            ),
            E_NOINTERFACE
        );
        assert_eq!(m.cpu.read_u32(DATA + 16).unwrap(), 0);
    }

    // spec: MEDIA-VIDEO-10, MEDIA-VIDEO-13
    #[test]
    fn bitmap_depth_decides_connection_and_basic_video_checks_outputs_first() {
        let mut mt = MediaType::video_rgb(MEDIASUBTYPE_RGB32, 32, 16, 200_000);
        mt.sub = GUID_NULL;
        assert!(accepts_input(&mt));
        mt.sub = amovie(0xe436_eb7a);
        assert!(!connects_input(&mt));
        mt.sub = guid(
            0x4556_4157,
            0,
            0x10,
            [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71],
        );
        assert!(connects_input(&mt));
        mt.format[62..64].copy_from_slice(&16u16.to_le_bytes());
        assert!(!connects_input(&mt));
        let mut m = machine();
        let video = activate(&mut m, CLSID_VIDEO_MIXING_RENDERER, IID_IBASICVIDEO);
        assert_eq!(
            method(&mut m, "IBasicVideo2::get_VideoWidth", &[video, 0]),
            E_POINTER
        );
        assert_eq!(
            method(&mut m, "IBasicVideo2::get_VideoWidth", &[video, DATA]),
            VFW_E_NOT_CONNECTED
        );
    }

    #[test]
    fn uyvy_requires_even_width_and_converts_every_pixel() {
        for format_type in [FORMAT_VIDEOINFO, FORMAT_VIDEOINFO2] {
            let mut mt = MediaType::video_uyvy(2, 2, 333_333);
            let header = if format_type == FORMAT_VIDEOINFO2 {
                mt.format.resize(112, 0);
                mt.format.copy_within(48..88, 72);
                mt.format[48..72].fill(0);
                mt.format_type = format_type;
                72
            } else {
                48
            };
            assert!(accepts_input(&mt));
            assert!(connects_input(&mt));

            let fmt = parse_video_format(&mt).unwrap();
            let source = [128, 16, 128, 235, 128, 235, 128, 16];
            let mut bgra = vec![42; 16];
            to_bgra_into(&source, fmt, &mut bgra).unwrap();
            let black = [0, 0, 0, 255];
            let white = [255; 4];
            assert_eq!(bgra.as_chunks::<4>().0, &[black, white, white, black]);
            let short = &source[..source.len() - 1];
            assert_eq!(to_bgra_into(short, fmt, &mut bgra), Err(E_INVALIDARG));

            mt.format[header + 4..header + 8].copy_from_slice(&3u32.to_le_bytes());
            assert!(!accepts_input(&mt));
            assert!(!connects_input(&mt));
        }
    }

    // spec: MEDIA-VIDEO-11
    #[test]
    fn old_vmr_sample_cannot_resume_after_a_complete_flush() {
        let (mut m, graph, _, _, pin, _) = setup_windowless();
        let filter = m.ext.get::<State>().pins[&pin].filter;
        assert_eq!(method(&mut m, "IBaseFilter::Pause", &[filter]), S_FALSE);
        let mut e = crate::dshow::tests::env(&mut m);
        filter_vmr(&mut e, filter).unwrap().prerolled = true;
        let Outcome::Block { then, .. } = wait_due(
            &mut e,
            Delivery {
                filter,
                graph,
                generation: 0,
            },
            Some(0),
            |_, hr| Outcome::Return(hr),
        ) else {
            panic!("expected an old sample waiting while paused");
        };
        assert_eq!(method(&mut m, "IPin::BeginFlush", &[pin]), S_OK);
        assert_eq!(method(&mut m, "IPin::EndFlush", &[pin]), S_OK);
        let resumed = then(
            &mut crate::dshow::tests::env(&mut m),
            adv_machine::Resume::Woke(adv_machine::WakeReason::Signaled),
        );
        assert!(
            matches!(resumed, Outcome::Return(S_FALSE)),
            "the old sample became eligible for preroll after EndFlush"
        );
    }

    // spec: MEDIA-VIDEO-11
    #[test]
    fn renderer_readiness_tracks_samples_eos_flush_and_stop() {
        let (mut m, _graph, _, _, pin, _) = setup_windowless();
        let filter = m.ext.get::<State>().pins[&pin].filter;
        assert_eq!(method(&mut m, "IBaseFilter::Pause", &[filter]), S_FALSE);
        assert_eq!(
            method(&mut m, "IBaseFilter::GetState", &[filter, 0, DATA]),
            0x0004_0237
        );
        assert_eq!(m.cpu.read_u32(DATA).unwrap(), graph::PAUSED);
        assert_eq!(method(&mut m, "IBaseFilter::Run", &[filter, 0, 0]), S_FALSE);
        assert_eq!(
            method(&mut m, "IBaseFilter::GetState", &[filter, 0, DATA]),
            0x0004_0237
        );
        assert_eq!(m.cpu.read_u32(DATA).unwrap(), graph::RUNNING);
        assert_eq!(method(&mut m, "IBaseFilter::Pause", &[filter]), S_FALSE);
        m.ext
            .get_mut::<State>()
            .filters
            .get_mut(&filter)
            .unwrap()
            .vmr
            .as_mut()
            .unwrap()
            .prerolled = true;
        assert_eq!(
            transition_result(&mut crate::dshow::tests::env(&mut m), filter),
            S_OK
        );
        assert_eq!(
            state_result(&mut crate::dshow::tests::env(&mut m), filter),
            S_OK
        );
        assert_eq!(method(&mut m, "IPin::EndFlush", &[pin]), S_OK);
        assert_eq!(
            state_result(&mut crate::dshow::tests::env(&mut m), filter),
            0x0004_0237
        );
        assert_eq!(method(&mut m, "IPin::EndOfStream", &[pin]), S_OK);
        assert_eq!(
            state_result(&mut crate::dshow::tests::env(&mut m), filter),
            S_OK
        );
        assert_eq!(method(&mut m, "IBaseFilter::Stop", &[filter]), S_OK);
        assert_eq!(
            state_result(&mut crate::dshow::tests::env(&mut m), filter),
            S_OK
        );
    }

    // spec: MEDIA-VIDEO-12
    #[test]
    fn graph_startup_shows_only_windowed_auto_show_windows() {
        let (mut m, graph, _, _, pin, _) = setup_windowless();
        let filter = m.ext.get::<State>().pins[&pin].filter;
        m.ext.insert(host::Host {
            allocator: crate::interop::GuestAllocator {
                allocate: |_, _| unreachable!(),
                free: |_, _| unreachable!(),
            },
            open: |_, _, _| unreachable!(),
            demux: |_, _, _| unreachable!(),
            read: |_, _, _| unreachable!(),
            close: |_, _| unreachable!(),
            thread: |_, _| unreachable!(),
            event: |_| unreachable!(),
            signal: |_, _, _| unreachable!(),
            post: |_, _| unreachable!(),
            media_types: |_, _| unreachable!(),
            sample: |_, _, _, _| unreachable!(),
            export: |_, module, name| {
                assert_eq!((module, name), ("user32.dll", "ShowWindow"));
                Some(DATA + 2000)
            },
        });
        let v = m
            .ext
            .get_mut::<State>()
            .filters
            .get_mut(&filter)
            .unwrap()
            .vmr
            .as_mut()
            .unwrap();
        v.hwnd = 0x200;
        v.mode = VMR_MODE_WINDOWED;
        m.ext
            .get_mut::<State>()
            .graphs
            .get_mut(&graph)
            .unwrap()
            .video
            .auto_show = true;
        let Outcome::Call {
            target, args, then, ..
        } = show_windows(
            &mut crate::dshow::tests::env(&mut m),
            graph,
            Box::new(|_, _| Outcome::Return(123)),
        )
        else {
            panic!("ShowWindow must be called");
        };
        assert_eq!(target, DATA + 2000);
        assert_eq!(args, vec![0x200, 5]);
        assert!(matches!(
            then(
                &mut crate::dshow::tests::env(&mut m),
                adv_machine::Resume::Returned(0)
            ),
            Outcome::Return(123)
        ));
        m.ext
            .get_mut::<State>()
            .graphs
            .get_mut(&graph)
            .unwrap()
            .video
            .auto_show = false;
        assert!(matches!(
            show_windows(
                &mut crate::dshow::tests::env(&mut m),
                graph,
                Box::new(|_, _| Outcome::Return(123))
            ),
            Outcome::Return(123)
        ));
        m.ext
            .get_mut::<State>()
            .graphs
            .get_mut(&graph)
            .unwrap()
            .video
            .auto_show = true;
        m.ext
            .get_mut::<State>()
            .graphs
            .get_mut(&graph)
            .unwrap()
            .video
            .owner = 0x300;
        assert!(matches!(
            show_windows(
                &mut crate::dshow::tests::env(&mut m),
                graph,
                Box::new(|_, _| Outcome::Return(123))
            ),
            Outcome::Return(123)
        ));
        m.ext
            .get_mut::<State>()
            .graphs
            .get_mut(&graph)
            .unwrap()
            .video
            .owner = 0;
        m.ext
            .get_mut::<State>()
            .filters
            .get_mut(&filter)
            .unwrap()
            .vmr
            .as_mut()
            .unwrap()
            .mode = VMR_MODE_WINDOWLESS;
        assert!(matches!(
            show_windows(
                &mut crate::dshow::tests::env(&mut m),
                graph,
                Box::new(|_, _| Outcome::Return(123))
            ),
            Outcome::Return(123)
        ));
    }

    // spec: MEDIA-VIDEO-1, MEDIA-VIDEO-12
    #[test]
    fn graph_video_window_stays_virtual_with_windowed_vmr() {
        let (mut m, graph, _, _, pin, _) = setup_windowless();
        let filter = m.ext.get::<State>().pins[&pin].filter;
        m.ext.insert(host::Host {
            allocator: crate::interop::GuestAllocator {
                allocate: |_, _| unreachable!(),
                free: |_, _| unreachable!(),
            },
            open: |_, _, _| unreachable!(),
            demux: |_, _, _| unreachable!(),
            read: |_, _, _| unreachable!(),
            close: |_, _| unreachable!(),
            thread: |_, _| unreachable!(),
            event: |_| unreachable!(),
            signal: |_, _, _| unreachable!(),
            post: |_, _| unreachable!(),
            media_types: |_, _| unreachable!(),
            sample: |_, _, _, _| unreachable!(),
            export: |_, module, name| panic!("unexpected USER call {module}!{name}"),
        });
        let v = m
            .ext
            .get_mut::<State>()
            .filters
            .get_mut(&filter)
            .unwrap()
            .vmr
            .as_mut()
            .unwrap();
        v.hwnd = 0x999;
        v.mode = VMR_MODE_WINDOWED;
        m.ext.get_or_default::<Vec<Option<VideoLayer>>>().clear();

        let video = query(&mut m, graph, IID_IVIDEOWINDOW);
        assert_eq!(
            method(&mut m, "IVideoWindow::put_Owner", &[video, 0x200]),
            S_OK
        );
        assert_eq!(
            method(
                &mut m,
                "IVideoWindow::put_WindowStyle",
                &[video, 0x5000_0000],
            ),
            S_OK
        );
        assert_eq!(
            method(
                &mut m,
                "IVideoWindow::SetWindowPosition",
                &[video, 12, 16, 320, 240],
            ),
            S_OK
        );
        assert_eq!(m.ext.get::<State>().graphs[&graph].video.owner, 0x200);
        assert!(matches!(
            show_windows(
                &mut crate::dshow::tests::env(&mut m),
                graph,
                Box::new(|_, _| Outcome::Return(123))
            ),
            Outcome::Return(123)
        ));
        let layer = m
            .ext
            .get::<Vec<Option<VideoLayer>>>()
            .last()
            .and_then(|layer| layer.as_ref())
            .expect("virtual video window must present a video layer");
        assert!(layer.visible);
        assert_eq!((layer.destination.x, layer.destination.y), (22, 36));
        assert_eq!((layer.destination.w, layer.destination.h), (320, 240));
    }

    // spec: MEDIA-VIDEO-14
    #[test]
    fn renderless_surfaces_are_allocated_on_properties_and_presented_by_the_guest() {
        let (mut m, _graph, _, _, pin, _) = setup_windowless();
        let filter = m.ext.get::<State>().pins[&pin].filter;
        let input = MediaType::video_uyvy(2, 2, 333_333);
        let fmt = parse_video_format(&input).unwrap();
        m.ext.get_mut::<State>().pins.get_mut(&pin).unwrap().mt = Some(input);
        let owner = DATA + 1800;
        let presenter = DATA + 1816;
        let owner_vt = DATA + 1900;
        let presenter_vt = DATA + 1940;
        let surface_vt = DATA + 2048;
        m.cpu.write_u32(owner, owner_vt).unwrap();
        m.cpu.write_u32(presenter, presenter_vt).unwrap();
        m.cpu.write_u32(owner_vt + 12, 0x71000003).unwrap();
        m.cpu.write_u32(owner_vt + 20, 0x71000005).unwrap();
        m.cpu.write_u32(presenter_vt + 20, 0x73000005).unwrap();
        for slot in [1, 12, 25, 32] {
            m.cpu
                .write_u32(surface_vt + slot * 4, 0x72000000 + slot)
                .unwrap();
        }
        let surfaces: Vec<u32> = (0..6).map(|i| DATA + 2304 + i * 8).collect();
        for &surface in &surfaces {
            m.cpu.write_u32(surface, surface_vt).unwrap();
        }
        let mut env = crate::dshow::tests::env(&mut m);
        let v = filter_vmr(&mut env, filter).unwrap();
        v.mode = VMR_MODE_RENDERLESS;
        v.allocator = DATA + 1850;
        v.surface_allocator = owner;
        v.presenter = presenter;
        v.cookie = 0xabacab;
        m.cpu.write_u32(DATA + 128, 5).unwrap();
        m.cpu.write_u32(STACK + 8, DATA + 128).unwrap();
        let mut outcome = allocated(&mut crate::dshow::tests::env(&mut m), DATA + 1850).unwrap();
        let mut attached = 0;
        loop {
            match outcome {
                Outcome::Call {
                    target, args, then, ..
                } => {
                    if target == 0x71000003 {
                        assert_eq!(args[1], 0xabacab);
                        let bitmap = m.cpu.read_u32(args[2] + 4).unwrap();
                        assert_eq!(m.cpu.read_u16(bitmap + 14).unwrap(), 32);
                        assert_eq!(m.cpu.read_u32(bitmap + 16).unwrap(), 0);
                        assert_eq!(m.cpu.read_u32(bitmap + 20).unwrap(), 16);
                        assert_eq!(m.cpu.read_u32(args[2]).unwrap(), 0x14);
                        assert_eq!(m.cpu.read_u32(args[2] + 20).unwrap(), 5);
                        assert_eq!(m.cpu.read_u32(args[3]).unwrap(), 5);
                        m.cpu.write_u32(args[3], 6).unwrap();
                        m.cpu.write_u32(args[4], surfaces[0]).unwrap();
                    } else if target == 0x7200000c {
                        attached += 1;
                        m.cpu.write_u32(args[2], surfaces[attached]).unwrap();
                    } else {
                        assert_eq!(target, 0x72000001);
                    }
                    outcome = then(
                        &mut crate::dshow::tests::env(&mut m),
                        adv_machine::Resume::Returned(S_OK),
                    );
                }
                Outcome::Return(S_OK) => break,
                _ => panic!("unexpected allocation outcome"),
            }
        }
        filter::set_state(&mut crate::dshow::tests::env(&mut m), filter, graph::PAUSED);
        let updates = m.ext.get_or_default::<Vec<Option<VideoLayer>>>().len();
        let delivery = Delivery {
            filter,
            graph: 0,
            generation: 0,
        };
        outcome = present_renderless(
            &mut crate::dshow::tests::env(&mut m),
            delivery,
            fmt,
            Some(0),
            Some(333_333),
            vec![0x55; 16],
            Box::new(|_, hr| Outcome::Return(hr)),
        );
        let mut callbacks = 0;
        loop {
            match outcome {
                Outcome::Call {
                    target, args, then, ..
                } => {
                    match target {
                        0x72000019 => {
                            assert_eq!(args[0], surfaces[5]);
                            m.cpu.write_u32(args[2] + 16, 8).unwrap();
                            m.cpu.write_u32(args[2] + 36, DATA + 2600).unwrap();
                        }
                        0x72000020 => {}
                        0x71000005 => {
                            assert_eq!(args, vec![owner, 0xabacab, surfaces[5], 0]);
                            callbacks += 1;
                        }
                        0x73000005 => {
                            assert_eq!(m.cpu.read_u32(args[2]).unwrap(), 8);
                            assert_eq!(m.cpu.read_u32(args[2] + 4).unwrap(), surfaces[5]);
                            assert_eq!(
                                read_i64(&crate::dshow::tests::env(&mut m), args[2] + 16),
                                Some(333_333)
                            );
                            callbacks += 1;
                        }
                        _ => panic!("unexpected presenter call"),
                    }
                    outcome = then(
                        &mut crate::dshow::tests::env(&mut m),
                        adv_machine::Resume::Returned(S_OK),
                    );
                }
                Outcome::Block { then, .. } => {
                    assert_eq!(callbacks, 2);
                    assert_eq!(m.ext.get::<Vec<Option<VideoLayer>>>().len(), updates);
                    let mut pixels = [0; 16];
                    m.cpu.read(DATA + 2600, &mut pixels).unwrap();
                    assert_eq!(pixels, [0x55; 16]);
                    filter::set_state(
                        &mut crate::dshow::tests::env(&mut m),
                        filter,
                        graph::RUNNING,
                    );
                    assert!(matches!(
                        then(
                            &mut crate::dshow::tests::env(&mut m),
                            adv_machine::Resume::Woke(adv_machine::WakeReason::Signaled)
                        ),
                        Outcome::Return(S_OK)
                    ));
                    break;
                }
                _ => panic!("unexpected presentation outcome"),
            }
        }
    }

    // spec: MEDIA-VIDEO-2, MEDIA-VIDEO-8
    #[test]
    fn windowless_vmr_connects_before_clipping_window_and_maps_rects() {
        let (mut m, _graph, _control, windowless, _input, config) = setup_windowless();
        assert_eq!(
            method(&mut m, "IVMRFilterConfig::SetNumberOfStreams", &[config, 0]),
            E_INVALIDARG
        );
        assert_eq!(
            method(
                &mut m,
                "IVMRFilterConfig::GetNumberOfStreams",
                &[config, DATA]
            ),
            S_OK
        );
        assert_eq!(m.cpu.read_u32(DATA).unwrap(), 1);

        // Calling SetVideoClippingWindow AFTER ReceiveConnection succeeds.
        assert_eq!(
            method(
                &mut m,
                "IVMRWindowlessControl::SetVideoClippingWindow",
                &[windowless, 0x200]
            ),
            S_OK
        );
        assert_eq!(
            method(
                &mut m,
                "IVMRWindowlessControl::GetNativeVideoSize",
                &[windowless, DATA, DATA + 4, DATA + 8, DATA + 12],
            ),
            S_OK
        );
        assert_eq!(
            [
                m.cpu.read_u32(DATA).unwrap(),
                m.cpu.read_u32(DATA + 4).unwrap(),
                m.cpu.read_u32(DATA + 8).unwrap(),
                m.cpu.read_u32(DATA + 12).unwrap(),
            ],
            [2, 2, 2, 2]
        );
        let dst_rect: Vec<u8> = [10i32, 20, 410, 320]
            .into_iter()
            .flat_map(i32::to_le_bytes)
            .collect();
        m.cpu.write(DATA + 32, &dst_rect).unwrap();
        assert_eq!(
            method(
                &mut m,
                "IVMRWindowlessControl::SetVideoPosition",
                &[windowless, 0, DATA + 32],
            ),
            S_OK
        );
        assert_eq!(
            method(
                &mut m,
                "IVMRWindowlessControl::GetVideoPosition",
                &[windowless, DATA + 64, DATA + 80],
            ),
            S_OK
        );
        let got = |at: u32| -> [i32; 4] {
            let mut b = [0u8; 16];
            m.cpu.read(at, &mut b).unwrap();
            [
                i32::from_le_bytes(b[0..4].try_into().unwrap()),
                i32::from_le_bytes(b[4..8].try_into().unwrap()),
                i32::from_le_bytes(b[8..12].try_into().unwrap()),
                i32::from_le_bytes(b[12..16].try_into().unwrap()),
            ]
        };
        assert_eq!(got(DATA + 64), [0, 0, 2, 2]);
        assert_eq!(got(DATA + 80), [10, 20, 410, 320]);
    }

    #[cfg(any(not(feature = "gpu"), feature = "media"))]
    // spec: MEDIA-VIDEO-11, MEDIA-VIDEO-13
    #[test]
    fn pushed_rgb32_flips_rows_paces_pause_and_completes_on_eos() {
        let (mut m, graph, control, windowless, input_pin, _config) = setup_windowless();
        assert_eq!(
            method(
                &mut m,
                "IVMRWindowlessControl::SetVideoClippingWindow",
                &[windowless, 0x200]
            ),
            S_OK
        );
        let destination: Vec<u8> = [0i32, 0, 2, 2]
            .into_iter()
            .flat_map(i32::to_le_bytes)
            .collect();
        m.cpu.write(DATA + 32, &destination).unwrap();
        assert_eq!(
            method(
                &mut m,
                "IVMRWindowlessControl::SetVideoPosition",
                &[windowless, 0, DATA + 32]
            ),
            S_OK
        );
        let mem_input = query(&mut m, input_pin, IID_IMEMINPUTPIN);
        assert_eq!(
            method(&mut m, "IMemInputPin::GetAllocator", &[mem_input, DATA]),
            S_OK
        );
        let alloc_ptr = m.cpu.read_u32(DATA).unwrap();
        let props: Vec<u8> = [2u32, 16, 1, 0]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        m.cpu.write(DATA + 16, &props).unwrap();
        assert_eq!(
            method(
                &mut m,
                "IMemAllocator::SetProperties",
                &[alloc_ptr, DATA + 16, DATA + 32]
            ),
            S_OK
        );
        assert_eq!(method(&mut m, "IMemAllocator::Commit", &[alloc_ptr]), S_OK);
        assert_eq!(method(&mut m, "IMediaControl::Pause", &[control]), 1);

        // First buffer: bottom-up 2x2 RGB32 with zero alpha bytes; row 0 in buffer is image bottom.
        assert_eq!(
            method(
                &mut m,
                "IMemAllocator::GetBuffer",
                &[alloc_ptr, DATA, 0, 0, 0]
            ),
            S_OK
        );
        let sample = m.cpu.read_u32(DATA).unwrap();
        assert_eq!(
            method(&mut m, "IMediaSample::GetPointer", &[sample, DATA + 4]),
            S_OK
        );
        let buf = m.cpu.read_u32(DATA + 4).unwrap();
        m.cpu
            .write(
                buf,
                &[
                    1, 2, 3, 0, 4, 5, 6, 0, // bottom row
                    10, 20, 30, 0, 40, 50, 60, 0, // top row
                ],
            )
            .unwrap();
        assert_eq!(
            method(&mut m, "IMediaSample::SetActualDataLength", &[sample, 16]),
            S_OK
        );
        m.cpu.write(DATA + 64, &0i64.to_le_bytes()).unwrap();
        m.cpu.write(DATA + 72, &333_333i64.to_le_bytes()).unwrap();
        assert_eq!(
            method(
                &mut m,
                "IMediaSample::SetTime",
                &[sample, DATA + 64, DATA + 72]
            ),
            S_OK
        );
        assert_eq!(
            method(&mut m, "IMediaSample::SetPreroll", &[sample, 1]),
            S_OK
        );
        let Outcome::Block { then: received, .. } =
            receive(&mut crate::dshow::tests::env(&mut m), input_pin, sample)
        else {
            panic!("paused Receive must hold the sample after presenting it");
        };

        #[cfg(not(feature = "gpu"))]
        {
            let updates = m.ext.get::<Vec<Option<VideoLayer>>>();
            let last = updates.last().unwrap().as_ref().unwrap();
            assert_eq!(
                &*last.frame.bgra,
                &[
                    10, 20, 30, 255, 40, 50, 60, 255, // top row first
                    1, 2, 3, 255, 4, 5, 6, 255, // bottom row second
                ]
            );
        }
        assert_eq!(m.ext.get::<Playback>().video_frames, 1);
        assert_eq!(
            method(
                &mut m,
                "IVMRWindowlessControl::GetCurrentImage",
                &[windowless, DATA + 96]
            ),
            S_OK
        );
        let dib_ptr = m.cpu.read_u32(DATA + 96).unwrap();
        assert_ne!(dib_ptr, 0);

        // Flush cancels delivery while Run + EndOfStream completes the graph.
        assert_eq!(method(&mut m, "IPin::BeginFlush", &[input_pin]), S_OK);
        assert!(matches!(
            received(
                &mut crate::dshow::tests::env(&mut m),
                adv_machine::Resume::Woke(adv_machine::WakeReason::Signaled)
            ),
            Outcome::Return(S_OK)
        ));
        assert_eq!(
            method(&mut m, "IMemInputPin::Receive", &[mem_input, sample]),
            S_FALSE
        );
        assert_eq!(method(&mut m, "IPin::EndFlush", &[input_pin]), S_OK);

        assert_eq!(method(&mut m, "IMediaControl::Run", &[control]), 1);
        // VMR GetCurrentImage succeeds in RUNNING and STOPPED states as well as PAUSED.
        assert_eq!(
            method(
                &mut m,
                "IVMRWindowlessControl::GetCurrentImage",
                &[windowless, DATA + 100]
            ),
            S_OK
        );
        assert_ne!(m.cpu.read_u32(DATA + 100).unwrap(), 0);
        assert_eq!(method(&mut m, "IPin::EndOfStream", &[input_pin]), S_OK);
        let events = query(&mut m, graph, IID_IMEDIAEVENTEX);
        assert_eq!(
            method(
                &mut m,
                "IMediaEventEx::GetEvent",
                &[events, DATA, DATA + 4, DATA + 8, 0]
            ),
            S_OK
        );
        assert_eq!(m.cpu.read_u32(DATA).unwrap(), 1);
        assert_eq!(method(&mut m, "IMediaControl::Stop", &[control]), S_OK);
        assert_eq!(
            method(
                &mut m,
                "IVMRWindowlessControl::GetCurrentImage",
                &[windowless, DATA + 104]
            ),
            S_OK
        );
        assert_ne!(m.cpu.read_u32(DATA + 104).unwrap(), 0);
    }

    // spec: MEDIA-FAIL-3
    #[test]
    fn paused_eos_defers_ec_complete_until_run_once() {
        const E_ABORT: u32 = 0x8000_4004;
        let (mut m, _graph, control, _windowless, input_pin, _config) = setup_windowless();
        let events = query(&mut m, _graph, IID_IMEDIAEVENTEX);
        assert_eq!(method(&mut m, "IMediaControl::Pause", &[control]), 1);
        assert_eq!(method(&mut m, "IPin::EndOfStream", &[input_pin]), S_OK);
        assert_eq!(
            method(
                &mut m,
                "IMediaEventEx::GetEvent",
                &[events, DATA, DATA + 4, DATA + 8, 0]
            ),
            E_ABORT
        );

        // Emitting EC_COMPLETE happens once when entering RUNNING.
        assert_eq!(method(&mut m, "IMediaControl::Run", &[control]), S_OK);
        assert_eq!(
            method(
                &mut m,
                "IMediaEventEx::GetEvent",
                &[events, DATA, DATA + 4, DATA + 8, 0]
            ),
            S_OK
        );
        assert_eq!(m.cpu.read_u32(DATA).unwrap(), EC_COMPLETE);

        // Pausing and running again without flushing or a new EOS does not repeat EC_COMPLETE.
        assert_eq!(method(&mut m, "IMediaControl::Pause", &[control]), S_OK);
        assert_eq!(method(&mut m, "IMediaControl::Run", &[control]), S_OK);
        assert_eq!(
            method(
                &mut m,
                "IMediaEventEx::GetEvent",
                &[events, DATA, DATA + 4, DATA + 8, 0]
            ),
            E_ABORT
        );
    }

    // spec: MEDIA-VIDEO-10
    #[test]
    fn guest_sample_with_no_stop_time_preserves_start_timestamp() {
        let mut m = machine();
        let sample_vt = DATA + 2048;
        let sample_obj = DATA + 2120;
        let buf = DATA + 2200;
        m.cpu.write(buf, &[0u8; 16]).unwrap();
        let slots = [(3u32, DATA + 2300), (11, DATA + 2310), (5, DATA + 2320)];
        m.cpu.write_u32(sample_obj, sample_vt).unwrap();
        for (slot, addr) in slots {
            m.cpu.write_u32(sample_vt + slot * 4, addr).unwrap();
        }
        let mut env = Env {
            context: m.sys.current,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: 0,
        };
        let captured = std::rc::Rc::new(std::cell::RefCell::new(None));
        let out = captured.clone();
        let mut outcome = read_guest_sample(&mut env, 0, sample_obj, move |_, res| {
            *out.borrow_mut() = Some(res);
            Outcome::Return(0)
        });
        loop {
            match outcome {
                Outcome::Call {
                    target, args, then, ..
                } => {
                    let hr = if target == slots[0].1 {
                        env.cpu.write_u32(args[1], buf).unwrap();
                        S_OK
                    } else if target == slots[1].1 {
                        16
                    } else if target == slots[2].1 {
                        env.cpu.write(args[1], &5_000_000i64.to_le_bytes()).unwrap();
                        VFW_S_NO_STOP_TIME
                    } else {
                        panic!("unexpected sample method");
                    };
                    outcome = then(&mut env, adv_machine::Resume::Returned(hr));
                }
                Outcome::Return(0) => break,
                _ => panic!("unexpected outcome while reading guest sample"),
            }
        }
        let sample = captured.borrow_mut().take().unwrap().unwrap();
        assert_eq!(sample.bytes.len(), 16);
        assert_eq!(sample.start_100ns, Some(5_000_000));
    }

    // spec: MEDIA-VIDEO-9
    #[test]
    fn running_connected_vmr_reports_intermediate_state_before_first_sample() {
        let (mut m, _graph, _control, _windowless, input_pin, _config) = setup_windowless();
        assert_eq!(
            method(&mut m, "IPin::QueryPinInfo", &[input_pin, DATA]),
            S_OK
        );
        let vmr = m.cpu.read_u32(DATA).unwrap();
        assert_eq!(method(&mut m, "IBaseFilter::Run", &[vmr, 0, 0]), S_FALSE);
        assert_eq!(
            method(&mut m, "IBaseFilter::GetState", &[vmr, 0, DATA + 4]),
            0x0004_0237
        );
        assert_eq!(m.cpu.read_u32(DATA + 4).unwrap(), graph::RUNNING);
        assert_eq!(method(&mut m, "IBaseFilter::Stop", &[vmr]), S_OK);
        assert_eq!(
            method(&mut m, "IBaseFilter::GetState", &[vmr, 0, DATA + 4]),
            S_OK
        );
        assert_eq!(m.cpu.read_u32(DATA + 4).unwrap(), graph::STOPPED);
    }
}
