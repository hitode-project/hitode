//! Enhanced Video Renderer (EVR) COM interfaces backed by the host video
//! layer and VMR push-mode `IMemInputPin` pipeline.
use adv_cpu::backend::Prot;
use adv_machine::{Conv, Env, Outcome};

use super::filter::INPUT;
use super::video::window::Rect;
use super::*;

pub(crate) const CLSID_ENHANCED_VIDEO_RENDERER: Iid = guid(
    0xfa10_746c,
    0x9b63,
    0x4b6c,
    [0xbc, 0x49, 0xfc, 0x30, 0x0e, 0xa5, 0xf2, 0x56],
);
pub(crate) const MR_VIDEO_RENDER_SERVICE: Iid = guid(
    0x1092_a86c,
    0xab1a,
    0x459a,
    [0xa3, 0x36, 0x83, 0x1f, 0xbc, 0x4d, 0x11, 0xff],
);
pub(crate) const MR_VIDEO_MIXER_SERVICE: Iid = guid(
    0x073c_d2fc,
    0x6cf4,
    0x40b7,
    [0x88, 0x59, 0xe8, 0x95, 0x52, 0xc8, 0x41, 0xf8],
);
pub(crate) const IID_IMFGETSERVICE: Iid = guid(
    0xfa99_3888,
    0x4383,
    0x415a,
    [0xa9, 0x30, 0xdd, 0x47, 0x2a, 0x8c, 0xf6, 0xf7],
);
pub(crate) const IID_IEVRFILTERCONFIG: Iid = guid(
    0x83e9_1e85,
    0x82c1,
    0x4ea7,
    [0x80, 0x1d, 0x85, 0xdc, 0x50, 0xb7, 0x50, 0x86],
);
pub(crate) const IID_IEVRFILTERCONFIGEX: Iid = guid(
    0xaea3_6028,
    0x796d,
    0x454f,
    [0xbe, 0xee, 0xb4, 0x80, 0x71, 0xe2, 0x43, 0x04],
);
pub(crate) const IID_IMFVIDEORENDERER: Iid = guid(
    0xdfdfd197,
    0xa9ca,
    0x43d8,
    [0xb3, 0x41, 0x6a, 0xf3, 0x50, 0x37, 0x92, 0xcd],
);
pub(crate) const IID_IMFVIDEODISPLAYCONTROL: Iid = guid(
    0xa490_b1e4,
    0xab84,
    0x4d31,
    [0xa1, 0xb2, 0x18, 0x1e, 0x03, 0xb1, 0x07, 0x7a],
);
pub(crate) const IID_IMFVIDEOMIXERCONTROL: Iid = guid(
    0xa5c6_c53f,
    0xc202,
    0x4aa5,
    [0x96, 0x95, 0x17, 0x5b, 0xa8, 0xc5, 0x08, 0xa5],
);
pub(crate) const IID_IMFVIDEOMIXERCONTROL2: Iid = guid(
    0x8459_616d,
    0x966e,
    0x4930,
    [0xb6, 0x58, 0x54, 0xfa, 0x7e, 0x5a, 0x16, 0xd3],
);

const MF_E_UNSUPPORTED_SERVICE: u32 = 0xc00d_36ba;
const E_FAIL: u32 = 0x8000_4005;
const WS_CHILD: u32 = 0x4000_0000;
const WS_CLIPSIBLINGS: u32 = 0x0400_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const EVR_MAX_STREAMS: u32 = 16;
const MF_VIDEO_ARMODE_PRESERVE_PICTURE: u32 = 0x1;
const MF_VIDEO_ARMODE_PRESERVE_PIXEL: u32 = 0x2;
const MF_VIDEO_ARMODE_VALID_MASK: u32 = 0x7;

const GET_SERVICE_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("GetService", Conv::Stdcall { argc: 4 }, 3),
];

const FILTER_CONFIG_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("SetNumberOfStreams", Conv::Stdcall { argc: 2 }, 3),
    ("GetNumberOfStreams", Conv::Stdcall { argc: 2 }, 4),
    ("SetConfigPrefs", Conv::Stdcall { argc: 2 }, 5),
    ("GetConfigPrefs", Conv::Stdcall { argc: 2 }, 6),
];

const VIDEO_RENDERER_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("InitializeRenderer", Conv::Stdcall { argc: 3 }, 3),
];

const DISPLAY_CONTROL_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("GetNativeVideoSize", Conv::Stdcall { argc: 3 }, 3),
    ("GetIdealVideoSize", Conv::Stdcall { argc: 3 }, 4),
    ("SetVideoPosition", Conv::Stdcall { argc: 3 }, 5),
    ("GetVideoPosition", Conv::Stdcall { argc: 3 }, 6),
    ("SetAspectRatioMode", Conv::Stdcall { argc: 2 }, 7),
    ("GetAspectRatioMode", Conv::Stdcall { argc: 2 }, 8),
    ("SetVideoWindow", Conv::Stdcall { argc: 2 }, 9),
    ("GetVideoWindow", Conv::Stdcall { argc: 2 }, 10),
    ("RepaintVideo", Conv::Stdcall { argc: 1 }, 11),
    ("GetCurrentImage", Conv::Stdcall { argc: 5 }, 12),
    ("SetBorderColor", Conv::Stdcall { argc: 2 }, 13),
    ("GetBorderColor", Conv::Stdcall { argc: 2 }, 14),
    ("SetRenderingPrefs", Conv::Stdcall { argc: 2 }, 15),
    ("GetRenderingPrefs", Conv::Stdcall { argc: 2 }, 16),
    ("SetFullscreen", Conv::Stdcall { argc: 2 }, 17),
    ("GetFullscreen", Conv::Stdcall { argc: 2 }, 18),
];

const MIXER_CONTROL_METHODS: &[(&str, Conv, u16)] = &[
    ("QueryInterface", Conv::Stdcall { argc: 3 }, 0),
    ("AddRef", Conv::Stdcall { argc: 1 }, 1),
    ("Release", Conv::Stdcall { argc: 1 }, 2),
    ("SetStreamZOrder", Conv::Stdcall { argc: 3 }, 3),
    ("GetStreamZOrder", Conv::Stdcall { argc: 3 }, 4),
    ("SetStreamOutputRect", Conv::Stdcall { argc: 3 }, 5),
    ("GetStreamOutputRect", Conv::Stdcall { argc: 3 }, 6),
    ("SetMixingPrefs", Conv::Stdcall { argc: 2 }, 7),
    ("GetMixingPrefs", Conv::Stdcall { argc: 2 }, 8),
];

const EVR_PIN_NAMES: [&str; EVR_MAX_STREAMS as usize] = [
    "EVR Input0",
    "EVR Input1",
    "EVR Input2",
    "EVR Input3",
    "EVR Input4",
    "EVR Input5",
    "EVR Input6",
    "EVR Input7",
    "EVR Input8",
    "EVR Input9",
    "EVR Input10",
    "EVR Input11",
    "EVR Input12",
    "EVR Input13",
    "EVR Input14",
    "EVR Input15",
];

pub(super) fn interface_methods(interface: &str) -> Option<&'static [(&'static str, Conv, u16)]> {
    match interface {
        "IMFGetService" => Some(GET_SERVICE_METHODS),
        "IEVRFilterConfigEx" => Some(FILTER_CONFIG_METHODS),
        "IMFVideoRenderer" => Some(VIDEO_RENDERER_METHODS),
        "IMFVideoDisplayControl" => Some(DISPLAY_CONTROL_METHODS),
        "IMFVideoMixerControl2" => Some(MIXER_CONTROL_METHODS),
        _ => None,
    }
}

pub(crate) struct Evr {
    hwnd: u32,
    source_norm: [f32; 4],
    dest_rect: Option<Rect>,
    aspect_mode: u32,
    border_color: u32,
    rendering_prefs: u32,
    config_prefs: u32,
    streams: u32,
    stream_zorder: Vec<u32>,
    stream_rects: Vec<[f32; 4]>,
    mixing_prefs: u32,
}

impl Evr {
    pub(crate) fn new() -> Self {
        Self {
            hwnd: 0,
            source_norm: [0.0, 0.0, 1.0, 1.0],
            dest_rect: None,
            aspect_mode: MF_VIDEO_ARMODE_PRESERVE_PICTURE | MF_VIDEO_ARMODE_PRESERVE_PIXEL,
            border_color: 0,
            rendering_prefs: 0,
            config_prefs: 0,
            streams: 1,
            stream_zorder: vec![0],
            stream_rects: vec![[0.0, 0.0, 1.0, 1.0]],
            mixing_prefs: 0,
        }
    }
}

fn is_face(env: &Env<'_>, pointer: u32, face: Face) -> bool {
    let Some(table) = env
        .ext
        .try_get::<State>()
        .and_then(|s| s.tables.get(&face).copied())
    else {
        return false;
    };
    env.cpu.read_u32(pointer).ok() == Some(table)
}

/// Service-only EVR interfaces are withheld from direct QueryInterface on the
/// filter object and returned only through `IMFGetService::GetService`.
pub(crate) fn supports(env: &Env<'_>, this: u32, filter: u32, iid: Iid) -> bool {
    let Some(state) = env.ext.try_get::<State>() else {
        return true;
    };
    if state
        .filters
        .get(&filter)
        .and_then(|f| f.evr.as_ref())
        .is_none()
    {
        return true;
    }
    match iid {
        IID_IMFVIDEODISPLAYCONTROL => is_face(env, this, Face::EvrDisplayControl),
        IID_IMFVIDEOMIXERCONTROL | IID_IMFVIDEOMIXERCONTROL2 => {
            is_face(env, this, Face::EvrMixerControl)
        }
        _ => true,
    }
}

fn writable(env: &Env<'_>, pointer: u32, len: u32) -> bool {
    pointer != 0 && env.cpu.accessible(pointer, len, Prot::WRITE)
}

fn readable(env: &Env<'_>, pointer: u32, len: u32) -> bool {
    pointer != 0 && env.cpu.accessible(pointer, len, Prot::READ)
}

fn write_word(env: &mut Env<'_>, pointer: u32, value: u32) -> u32 {
    if !writable(env, pointer, 4) || env.cpu.write_u32(pointer, value).is_err() {
        E_POINTER
    } else {
        S_OK
    }
}

fn write_size(env: &mut Env<'_>, pointer: u32, width: u32, height: u32) -> u32 {
    let mut bytes = [0u8; 8];
    bytes[0..4].copy_from_slice(&width.to_le_bytes());
    bytes[4..8].copy_from_slice(&height.to_le_bytes());
    if !writable(env, pointer, 8) || env.cpu.write(pointer, &bytes).is_err() {
        E_POINTER
    } else {
        S_OK
    }
}

fn read_norm_rect(env: &Env<'_>, pointer: u32) -> Result<[f32; 4], u32> {
    if !readable(env, pointer, 16) {
        return Err(E_POINTER);
    }
    let mut raw = [0u8; 16];
    env.cpu.read(pointer, &mut raw).map_err(|_| E_POINTER)?;
    Ok([
        f32::from_le_bytes(raw[0..4].try_into().unwrap()),
        f32::from_le_bytes(raw[4..8].try_into().unwrap()),
        f32::from_le_bytes(raw[8..12].try_into().unwrap()),
        f32::from_le_bytes(raw[12..16].try_into().unwrap()),
    ])
}

fn write_norm_rect(env: &mut Env<'_>, pointer: u32, rect: [f32; 4]) -> u32 {
    let mut raw = [0u8; 16];
    for (i, value) in rect.into_iter().enumerate() {
        raw[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    if env.cpu.write(pointer, &raw).is_err() {
        E_POINTER
    } else {
        S_OK
    }
}

fn read_rect(env: &Env<'_>, pointer: u32) -> Result<Rect, u32> {
    if !readable(env, pointer, 16) {
        return Err(E_POINTER);
    }
    let mut raw = [0u8; 16];
    env.cpu.read(pointer, &mut raw).map_err(|_| E_POINTER)?;
    let left = i32::from_le_bytes(raw[0..4].try_into().unwrap());
    let top = i32::from_le_bytes(raw[4..8].try_into().unwrap());
    let right = i32::from_le_bytes(raw[8..12].try_into().unwrap());
    let bottom = i32::from_le_bytes(raw[12..16].try_into().unwrap());
    let width = right.checked_sub(left).ok_or(E_INVALIDARG)?;
    let height = bottom.checked_sub(top).ok_or(E_INVALIDARG)?;
    if width < 0 || height < 0 {
        return Err(E_INVALIDARG);
    }
    Ok(Rect {
        left,
        top,
        width,
        height,
    })
}

fn write_rect(env: &mut Env<'_>, pointer: u32, rect: Rect) -> u32 {
    let Some(right) = rect.left.checked_add(rect.width) else {
        return E_INVALIDARG;
    };
    let Some(bottom) = rect.top.checked_add(rect.height) else {
        return E_INVALIDARG;
    };
    let mut raw = [0u8; 16];
    raw[0..4].copy_from_slice(&rect.left.to_le_bytes());
    raw[4..8].copy_from_slice(&rect.top.to_le_bytes());
    raw[8..12].copy_from_slice(&right.to_le_bytes());
    raw[12..16].copy_from_slice(&bottom.to_le_bytes());
    if env.cpu.write(pointer, &raw).is_err() {
        E_POINTER
    } else {
        S_OK
    }
}

fn letterbox_destination(position: Rect, src_w: u32, src_h: u32) -> Option<Rect> {
    if position.width <= 0 || position.height <= 0 || src_w == 0 || src_h == 0 {
        return None;
    }
    let pw = i64::from(position.width);
    let ph = i64::from(position.height);
    let vw = i64::from(src_w);
    let vh = i64::from(src_h);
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

fn effective_dest_rect(env: &Env<'_>, hwnd: u32, dest_rect: Option<Rect>) -> Rect {
    if let Some(rect) = dest_rect {
        return rect;
    }
    if hwnd != 0
        && let Some(geometry) = video::owner_geometry(env, hwnd)
    {
        return Rect {
            left: 0,
            top: 0,
            width: geometry.width.min(i32::MAX as u32) as i32,
            height: geometry.height.min(i32::MAX as u32) as i32,
        };
    }
    Rect {
        left: 0,
        top: 0,
        width: 0,
        height: 0,
    }
}

/// Synchronize EVR's retained display state into the graph's embedded video
/// window state. Called from setters, `JoinFilterGraph`, and both host and
/// guest pin connections so pre-graph and pre-connect configuration survives.
pub(crate) fn sync_video(env: &mut Env<'_>, filter: u32) {
    let (graph, hwnd, source_norm, dest_rect, aspect_mode, border_color) = {
        let Some(f) = env.ext.get::<State>().filters.get(&filter) else {
            return;
        };
        let Some(evr) = f.evr.as_ref() else {
            return;
        };
        (
            f.graph,
            evr.hwnd,
            evr.source_norm,
            evr.dest_rect,
            evr.aspect_mode,
            evr.border_color,
        )
    };
    if graph == 0 || !env.ext.get::<State>().graphs.contains_key(&graph) {
        return;
    }
    let info = video::info(env, graph);
    let source = match info.as_ref() {
        Some(info) if info.width > 0 && info.height > 0 && source_norm != [0.0, 0.0, 1.0, 1.0] => {
            let w = info.width as f32;
            let h = info.height as f32;
            let left = (source_norm[0] * w)
                .round()
                .clamp(0.0, (info.width - 1) as f32) as i32;
            let top = (source_norm[1] * h)
                .round()
                .clamp(0.0, (info.height - 1) as f32) as i32;
            let right = (source_norm[2] * w).round().clamp((left + 1) as f32, w) as i32;
            let bottom = (source_norm[3] * h).round().clamp((top + 1) as f32, h) as i32;
            Some(Rect {
                left,
                top,
                width: right - left,
                height: bottom - top,
            })
        }
        _ => None,
    };
    let position = effective_dest_rect(env, hwnd, dest_rect);
    let destination = if (aspect_mode & MF_VIDEO_ARMODE_PRESERVE_PICTURE) != 0 {
        info.as_ref().and_then(|info| {
            let (sw, sh) = source.map_or((info.width, info.height), |s| {
                (s.width as u32, s.height as u32)
            });
            letterbox_destination(position, sw, sh)
        })
    } else {
        None
    };
    let window = &mut state(env).graphs.get_mut(&graph).unwrap().video;
    window.owner = hwnd;
    window.auto_show = false;
    window.visible = hwnd != 0;
    window.style = WS_CHILD | WS_CLIPSIBLINGS | if hwnd != 0 { WS_VISIBLE } else { 0 };
    window.position = Some(position);
    window.source = source;
    window.destination = destination;
    window.border_color = border_color;
}

pub(crate) fn call(env: &mut Env<'_>, face: Face, method: &str, this: u32) -> Option<Outcome> {
    let filter = canonical(env, this)?;
    state(env)
        .filters
        .get(&filter)
        .and_then(|f| f.evr.as_ref())?;
    let result = match face {
        Face::EvrGetService if method == "GetService" => get_service(env, filter),
        Face::EvrFilterConfig => filter_config(env, filter, method),
        Face::EvrVideoRenderer if method == "InitializeRenderer" => initialize_renderer(env),
        Face::EvrDisplayControl => display_control(env, filter, method),
        Face::EvrMixerControl => mixer_control(env, filter, method),
        _ => return None,
    };
    Some(Outcome::Return(result))
}

fn filter_evr<'a>(env: &'a mut Env<'_>, filter: u32) -> Option<&'a mut Evr> {
    state(env).filters.get_mut(&filter)?.evr.as_mut()
}

fn get_service(env: &mut Env<'_>, filter: u32) -> u32 {
    let (service_ptr, riid_ptr, output) = (env.arg(1), env.arg(2), env.arg(3));
    if service_ptr == 0 || riid_ptr == 0 || !writable(env, output, 4) {
        return E_POINTER;
    }
    let _ = env.cpu.write_u32(output, 0);
    let (Ok(service), Ok(requested)) = (read_guid(env, service_ptr), read_guid(env, riid_ptr))
    else {
        return E_POINTER;
    };
    let allowed = match service {
        MR_VIDEO_RENDER_SERVICE => {
            requested == IID_IMFVIDEODISPLAYCONTROL
                || requested == IID_IMFGETSERVICE
                || requested == adv_os::com::IUNKNOWN
        }
        MR_VIDEO_MIXER_SERVICE => {
            requested == IID_IMFVIDEOMIXERCONTROL
                || requested == IID_IMFVIDEOMIXERCONTROL2
                || requested == IID_IMFGETSERVICE
                || requested == adv_os::com::IUNKNOWN
        }
        _ => return MF_E_UNSUPPORTED_SERVICE,
    };
    if !allowed {
        return E_NOINTERFACE;
    }
    let com = state(env).com;
    match com.resolve_interface::<Obj>(&mut env.sys.objects, filter, requested) {
        Ok(pointer) => {
            if add_ref(env, pointer) == 0 {
                return E_OUTOFMEMORY;
            }
            if env.cpu.write_u32(output, pointer).is_err() {
                release(env, pointer);
                return E_POINTER;
            }
            S_OK
        }
        Err(QueryError::NoInterface) => E_NOINTERFACE,
        Err(QueryError::ReferenceLimit) => E_OUTOFMEMORY,
        Err(QueryError::InvalidObject) => E_POINTER,
    }
}

fn filter_config(env: &mut Env<'_>, filter: u32, method: &str) -> u32 {
    let arg = env.arg(1);
    match method {
        "SetNumberOfStreams" => {
            if !(1..=EVR_MAX_STREAMS).contains(&arg) {
                return E_INVALIDARG;
            }
            let (connected, pin_count) = {
                let s = state(env);
                let f = &s.filters[&filter];
                let connected = f.pins.iter().any(|p| s.pins[p].peer != 0);
                (connected, f.pins.len())
            };
            if connected {
                return VFW_E_WRONG_STATE;
            }
            for &name in EVR_PIN_NAMES.iter().take(arg as usize).skip(pin_count) {
                if let Err(hr) = filter::new_pin(env, filter, INPUT, name, MEDIATYPE_VIDEO, None) {
                    return hr;
                }
            }
            let f = state(env).filters.get_mut(&filter).unwrap();
            let evr = f.evr.as_mut().unwrap();
            evr.streams = arg;
            let old_len = evr.stream_zorder.len();
            if (arg as usize) > old_len {
                evr.stream_zorder.extend((old_len as u32)..arg);
                evr.stream_rects.resize(arg as usize, [0.0, 0.0, 1.0, 1.0]);
            }
            if let Some(vmr) = f.vmr.as_mut() {
                vmr.streams = arg;
            }
            S_OK
        }
        "GetNumberOfStreams" => {
            let value = filter_evr(env, filter).unwrap().streams;
            write_word(env, arg, value)
        }
        "SetConfigPrefs" => {
            filter_evr(env, filter).unwrap().config_prefs = arg;
            S_OK
        }
        "GetConfigPrefs" => {
            let value = filter_evr(env, filter).unwrap().config_prefs;
            write_word(env, arg, value)
        }
        _ => E_NOTIMPL,
    }
}

fn initialize_renderer(env: &mut Env<'_>) -> u32 {
    if env.arg(1) == 0 && env.arg(2) == 0 {
        S_OK
    } else {
        adv_abi::warn_unavailable(
            env,
            "IMFVideoRenderer::InitializeRenderer",
            "custom EVR mixer or presenter objects are not supported",
        );
        E_NOTIMPL
    }
}

fn refresh_if_connected(env: &mut Env<'_>, filter: u32) -> u32 {
    sync_video(env, filter);
    let graph = state(env).filters[&filter].graph;
    if graph != 0 && video::info(env, graph).is_some() {
        video::refresh(env, graph)
    } else {
        S_OK
    }
}

fn display_control(env: &mut Env<'_>, filter: u32, method: &str) -> u32 {
    let graph = state(env).filters[&filter].graph;
    let info = if graph != 0 {
        video::info(env, graph)
    } else {
        None
    };
    match method {
        "GetNativeVideoSize" | "GetIdealVideoSize" => {
            let (first, second) = (env.arg(1), env.arg(2));
            if (first != 0 && !writable(env, first, 8))
                || (second != 0 && !writable(env, second, 8))
            {
                return E_POINTER;
            }
            let (w, h) = info.map_or((0, 0), |i| (i.width, i.height));
            for ptr in [first, second] {
                if ptr != 0 && write_size(env, ptr, w, h) != S_OK {
                    return E_POINTER;
                }
            }
            S_OK
        }
        "SetVideoPosition" => {
            let (src_ptr, dst_ptr) = (env.arg(1), env.arg(2));
            if src_ptr == 0 && dst_ptr == 0 {
                return E_POINTER;
            }
            let src = if src_ptr != 0 {
                let r = match read_norm_rect(env, src_ptr) {
                    Ok(r) => r,
                    Err(e) => return e,
                };
                if r.iter().any(|v| !v.is_finite())
                    || r[0] < 0.0
                    || r[1] < 0.0
                    || r[2] > 1.0
                    || r[3] > 1.0
                    || r[0] >= r[2]
                    || r[1] >= r[3]
                {
                    return E_INVALIDARG;
                }
                Some(r)
            } else {
                None
            };
            let dst = if dst_ptr != 0 {
                match read_rect(env, dst_ptr) {
                    Ok(r) => Some(r),
                    Err(e) => return e,
                }
            } else {
                None
            };
            let evr = filter_evr(env, filter).unwrap();
            if let Some(src) = src {
                evr.source_norm = src;
            }
            if let Some(dst) = dst {
                evr.dest_rect = Some(dst);
            }
            refresh_if_connected(env, filter)
        }
        "GetVideoPosition" => {
            let (src_ptr, dst_ptr) = (env.arg(1), env.arg(2));
            if src_ptr == 0 && dst_ptr == 0 {
                return E_POINTER;
            }
            if (src_ptr != 0 && !writable(env, src_ptr, 16))
                || (dst_ptr != 0 && !writable(env, dst_ptr, 16))
            {
                return E_POINTER;
            }
            let (source_norm, hwnd, dest_rect) = {
                let evr = filter_evr(env, filter).unwrap();
                (evr.source_norm, evr.hwnd, evr.dest_rect)
            };
            let dest = effective_dest_rect(env, hwnd, dest_rect);
            if src_ptr != 0 && write_norm_rect(env, src_ptr, source_norm) != S_OK {
                return E_POINTER;
            }
            if dst_ptr != 0 && write_rect(env, dst_ptr, dest) != S_OK {
                return E_POINTER;
            }
            S_OK
        }
        "SetAspectRatioMode" => {
            let mode = env.arg(1);
            if mode & !MF_VIDEO_ARMODE_VALID_MASK != 0 {
                return E_INVALIDARG;
            }
            filter_evr(env, filter).unwrap().aspect_mode = mode;
            refresh_if_connected(env, filter)
        }
        "GetAspectRatioMode" => {
            let mode = filter_evr(env, filter).unwrap().aspect_mode;
            write_word(env, env.arg(1), mode)
        }
        "SetVideoWindow" => {
            let hwnd = env.arg(1);
            if hwnd != 0 && video::owner_geometry(env, hwnd).is_none() {
                return E_INVALIDARG;
            }
            filter_evr(env, filter).unwrap().hwnd = hwnd;
            refresh_if_connected(env, filter)
        }
        "GetVideoWindow" => {
            let hwnd = filter_evr(env, filter).unwrap().hwnd;
            write_word(env, env.arg(1), hwnd)
        }
        "RepaintVideo" => refresh_if_connected(env, filter),
        "GetCurrentImage" => current_image(env, graph, info.as_ref()),
        "SetBorderColor" => {
            let color = env.arg(1);
            if color > 0x00ff_ffff {
                return E_INVALIDARG;
            }
            filter_evr(env, filter).unwrap().border_color = color;
            refresh_if_connected(env, filter)
        }
        "GetBorderColor" => {
            let color = filter_evr(env, filter).unwrap().border_color;
            write_word(env, env.arg(1), color)
        }
        "SetRenderingPrefs" => {
            filter_evr(env, filter).unwrap().rendering_prefs = env.arg(1);
            S_OK
        }
        "GetRenderingPrefs" => {
            let prefs = filter_evr(env, filter).unwrap().rendering_prefs;
            write_word(env, env.arg(1), prefs)
        }
        "SetFullscreen" => {
            if env.arg(1) == 0 {
                S_OK
            } else {
                adv_abi::warn_unavailable(
                    env,
                    "IMFVideoDisplayControl::SetFullscreen",
                    "fullscreen EVR rendering is not supported",
                );
                E_NOTIMPL
            }
        }
        "GetFullscreen" => write_word(env, env.arg(1), 0),
        _ => E_NOTIMPL,
    }
}

fn current_image(
    env: &mut Env<'_>,
    graph: u32,
    info: Option<&adv_device::media::VideoInfo>,
) -> u32 {
    let (bih_ptr, dib_out, size_out, timestamp_out) =
        (env.arg(1), env.arg(2), env.arg(3), env.arg(4));
    if !readable(env, bih_ptr, 40)
        || !writable(env, bih_ptr, 40)
        || !writable(env, dib_out, 4)
        || !writable(env, size_out, 4)
        || (timestamp_out != 0 && !writable(env, timestamp_out, 8))
    {
        return E_POINTER;
    }
    if env.cpu.read_u32(bih_ptr).unwrap_or(0) != 40 {
        return E_INVALIDARG;
    }
    if graph == 0 {
        return E_UNEXPECTED;
    }
    let Some(info) = info else {
        return VFW_E_NOT_CONNECTED;
    };
    let bytes = match video::window::current_image_dib(env, graph, info) {
        Ok(bytes) => bytes,
        Err(error) => return error,
    };
    if bytes.len() < 40 {
        return E_FAIL;
    }
    let pixels = &bytes[40..];
    let dib_ptr = adv_os::com::task_alloc(env, pixels.len() as u32);
    if dib_ptr == 0 {
        return E_OUTOFMEMORY;
    }
    let ok = env.cpu.write(bih_ptr, &bytes[..40]).is_ok()
        && env.cpu.write(dib_ptr, pixels).is_ok()
        && env.cpu.write_u32(dib_out, dib_ptr).is_ok()
        && env.cpu.write_u32(size_out, pixels.len() as u32).is_ok()
        && (timestamp_out == 0 || write_i64(env, timestamp_out, 0));
    if !ok {
        adv_os::com::task_free(env, dib_ptr);
        return E_POINTER;
    }
    S_OK
}

fn mixer_control(env: &mut Env<'_>, filter: u32, method: &str) -> u32 {
    let a1 = env.arg(1);
    let a2 = env.arg(2);
    match method {
        "SetStreamZOrder" => {
            let evr = filter_evr(env, filter).unwrap();
            if a1 >= evr.streams {
                return E_INVALIDARG;
            }
            evr.stream_zorder[a1 as usize] = a2;
            S_OK
        }
        "GetStreamZOrder" => {
            if !writable(env, a2, 4) {
                return E_POINTER;
            }
            let evr = filter_evr(env, filter).unwrap();
            if a1 >= evr.streams {
                return E_INVALIDARG;
            }
            let value = evr.stream_zorder[a1 as usize];
            write_word(env, a2, value)
        }
        "SetStreamOutputRect" => {
            let rect = match read_norm_rect(env, a2) {
                Ok(r) => r,
                Err(e) => return e,
            };
            if rect.iter().any(|v| !v.is_finite())
                || rect[0] < 0.0
                || rect[1] < 0.0
                || rect[2] > 1.0
                || rect[3] > 1.0
                || rect[0] > rect[2]
                || rect[1] > rect[3]
            {
                return E_INVALIDARG;
            }
            let evr = filter_evr(env, filter).unwrap();
            if a1 >= evr.streams {
                return E_INVALIDARG;
            }
            evr.stream_rects[a1 as usize] = rect;
            S_OK
        }
        "GetStreamOutputRect" => {
            if !writable(env, a2, 16) {
                return E_POINTER;
            }
            let evr = filter_evr(env, filter).unwrap();
            if a1 >= evr.streams {
                return E_INVALIDARG;
            }
            let rect = evr.stream_rects[a1 as usize];
            write_norm_rect(env, a2, rect)
        }
        "SetMixingPrefs" => {
            filter_evr(env, filter).unwrap().mixing_prefs = a1;
            S_OK
        }
        "GetMixingPrefs" => {
            let prefs = filter_evr(env, filter).unwrap().mixing_prefs;
            write_word(env, a1, prefs)
        }
        _ => E_NOTIMPL,
    }
}

#[cfg(test)]
mod tests {
    use adv_cpu::backend::{Guest, GuestExt};
    use adv_device::surface::VideoLayer;
    #[cfg(any(not(feature = "gpu"), feature = "media"))]
    use adv_machine::Resume;

    use super::*;
    use crate::dshow::tests::{DATA, activate, machine, method};

    fn query_raw(
        m: &mut adv_machine::Machine<adv_cpu::JitCpu>,
        iface: u32,
        iid: Iid,
    ) -> (u32, u32) {
        m.cpu.write(DATA, &iid).unwrap();
        m.cpu.write_u32(DATA + 16, 0xdead_beef).unwrap();
        let hr = method(m, "IBaseFilter::QueryInterface", &[iface, DATA, DATA + 16]);
        (hr, m.cpu.read_u32(DATA + 16).unwrap())
    }

    fn query(m: &mut adv_machine::Machine<adv_cpu::JitCpu>, iface: u32, iid: Iid) -> u32 {
        let (hr, out) = query_raw(m, iface, iid);
        assert_eq!(hr, S_OK);
        out
    }

    fn get_service_raw(
        m: &mut adv_machine::Machine<adv_cpu::JitCpu>,
        get_service: u32,
        service: Iid,
        iid: Iid,
    ) -> (u32, u32) {
        m.cpu.write(DATA, &service).unwrap();
        m.cpu.write(DATA + 16, &iid).unwrap();
        m.cpu.write_u32(DATA + 32, 0xdead_beef).unwrap();
        let hr = method(
            m,
            "IMFGetService::GetService",
            &[get_service, DATA, DATA + 16, DATA + 32],
        );
        (hr, m.cpu.read_u32(DATA + 32).unwrap())
    }

    fn write_norm(m: &mut adv_machine::Machine<adv_cpu::JitCpu>, addr: u32, rect: [f32; 4]) {
        let mut raw = [0u8; 16];
        for (i, v) in rect.into_iter().enumerate() {
            raw[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        m.cpu.write(addr, &raw).unwrap();
    }

    fn read_norm(m: &adv_machine::Machine<adv_cpu::JitCpu>, addr: u32) -> [f32; 4] {
        let mut raw = [0u8; 16];
        m.cpu.read(addr, &mut raw).unwrap();
        [
            f32::from_le_bytes(raw[0..4].try_into().unwrap()),
            f32::from_le_bytes(raw[4..8].try_into().unwrap()),
            f32::from_le_bytes(raw[8..12].try_into().unwrap()),
            f32::from_le_bytes(raw[12..16].try_into().unwrap()),
        ]
    }

    #[cfg(any(not(feature = "gpu"), feature = "media"))]
    fn write_rc(m: &mut adv_machine::Machine<adv_cpu::JitCpu>, addr: u32, rect: [i32; 4]) {
        let mut raw = [0u8; 16];
        for (i, v) in rect.into_iter().enumerate() {
            raw[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        m.cpu.write(addr, &raw).unwrap();
    }

    #[cfg(any(not(feature = "gpu"), feature = "media"))]
    fn read_rc(m: &adv_machine::Machine<adv_cpu::JitCpu>, addr: u32) -> [i32; 4] {
        let mut raw = [0u8; 16];
        m.cpu.read(addr, &mut raw).unwrap();
        [
            i32::from_le_bytes(raw[0..4].try_into().unwrap()),
            i32::from_le_bytes(raw[4..8].try_into().unwrap()),
            i32::from_le_bytes(raw[8..12].try_into().unwrap()),
            i32::from_le_bytes(raw[12..16].try_into().unwrap()),
        ]
    }

    fn find_pin(m: &mut adv_machine::Machine<adv_cpu::JitCpu>, filter: u32, name: &str) -> u32 {
        let wide: Vec<u8> = name
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        m.cpu.write(DATA + 64, &wide).unwrap();
        assert_eq!(
            method(m, "IBaseFilter::FindPin", &[filter, DATA + 64, DATA]),
            S_OK
        );
        m.cpu.read_u32(DATA).unwrap()
    }

    #[cfg(any(not(feature = "gpu"), feature = "media"))]
    fn connect_guest_video(
        m: &mut adv_machine::Machine<adv_cpu::JitCpu>,
        input_pin: u32,
        width: u32,
        height: u32,
    ) {
        use crate::dshow::tests::STACK;
        use adv_cpu::backend::Reg;
        let guest_vt = DATA + 1024;
        let guest_pin = DATA + 1100;
        let add_ref_ret = DATA + 1200;
        m.cpu
            .write(add_ref_ret, &[0xb8, 1, 0, 0, 0, 0xc2, 4, 0])
            .unwrap();
        m.cpu.write_u32(guest_vt + 4, add_ref_ret).unwrap();
        m.cpu.write_u32(guest_pin, guest_vt).unwrap();

        let mt = MediaType::video_rgb(MEDIASUBTYPE_RGB32, width, height, 333_333);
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
                match then(&mut env, Resume::Returned(1)) {
                    Outcome::Return(hr) => hr,
                    _ => panic!("unexpected continuation"),
                }
            }
            Outcome::Return(hr) => hr,
            _ => panic!("unexpected ReceiveConnection outcome"),
        };
        assert_eq!(hr, S_OK);
    }

    #[cfg(any(not(feature = "gpu"), feature = "media"))]
    fn receive_rgb32(
        m: &mut adv_machine::Machine<adv_cpu::JitCpu>,
        input_pin: u32,
        pixels: &[u8],
    ) -> u32 {
        use crate::dshow::tests::STACK;
        use adv_cpu::backend::Reg;
        let mem = query(m, input_pin, IID_IMEMINPUTPIN);
        let sample_ptr = DATA + 2048;
        let sample_vt = DATA + 2100;
        let buf_ptr = DATA + 2300;
        m.cpu.write(buf_ptr, pixels).unwrap();
        m.cpu.write_u32(sample_ptr, sample_vt).unwrap();

        // IMediaSample stubs: GetPointer(3), GetTime(5), IsPreroll(7), GetActualDataLength(11).
        let get_ptr = DATA + 2400;
        let get_len = DATA + 2416;
        let get_time = DATA + 2432;
        let is_preroll = DATA + 2448;
        m.cpu.write_u32(sample_vt + 3 * 4, get_ptr).unwrap();
        m.cpu.write_u32(sample_vt + 5 * 4, get_time).unwrap();
        m.cpu.write_u32(sample_vt + 7 * 4, is_preroll).unwrap();
        m.cpu.write_u32(sample_vt + 11 * 4, get_len).unwrap();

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
            .find(|(_, t)| t.name == "IMemInputPin::Receive")
            .unwrap()
            .0;
        env.thunk = thunk;
        env.cpu.set_reg(Reg::Esp, STACK);
        env.cpu.write_u32(STACK + 4, mem).unwrap();
        env.cpu.write_u32(STACK + 8, sample_ptr).unwrap();
        let mut outcome = vmr::input_method(&mut env, input_pin, "Receive").unwrap();
        loop {
            match outcome {
                Outcome::Return(hr) => return hr,
                Outcome::Call {
                    target, args, then, ..
                } => {
                    let ret = if target == get_ptr {
                        env.cpu.write_u32(args[1], buf_ptr).unwrap();
                        S_OK
                    } else if target == get_len {
                        pixels.len() as u32
                    } else if target == get_time {
                        write_i64(&mut env, args[1], 0);
                        write_i64(&mut env, args[2], 333_333);
                        S_OK
                    } else if target == is_preroll {
                        S_FALSE
                    } else {
                        panic!("unexpected sample call {target:#x}");
                    };
                    outcome = then(&mut env, Resume::Returned(ret));
                }
                Outcome::Block { .. } => {
                    let filter = env.ext.get::<State>().pins[&input_pin].filter;
                    assert!(
                        env.ext.get::<State>().filters[&filter]
                            .vmr
                            .as_ref()
                            .unwrap()
                            .prerolled
                    );
                    return S_OK;
                }
                _ => panic!("unexpected Receive outcome"),
            }
        }
    }

    fn test_machine() -> adv_machine::Machine<adv_cpu::JitCpu> {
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
        m
    }

    // spec: MEDIA-VIDEO-16
    #[test]
    fn evr_exposes_direct_config_and_service_only_display_and_mixer_interfaces() {
        let mut m = test_machine();
        let evr = activate(&mut m, CLSID_ENHANCED_VIDEO_RENDERER, IID_IBASEFILTER);
        let misc = query(&mut m, evr, vmr::IID_IAMFILTERMISCFLAGS);
        assert_eq!(
            method(&mut m, "IAMFilterMiscFlags::GetMiscFlags", &[misc]),
            1
        );

        // Display and mixer control MUST NOT be directly QI-able on the filter.
        assert_eq!(
            query_raw(&mut m, evr, IID_IMFVIDEODISPLAYCONTROL),
            (E_NOINTERFACE, 0)
        );
        assert_eq!(
            query_raw(&mut m, evr, IID_IMFVIDEOMIXERCONTROL),
            (E_NOINTERFACE, 0)
        );
        assert_eq!(
            query_raw(&mut m, evr, IID_IMFVIDEOMIXERCONTROL2),
            (E_NOINTERFACE, 0)
        );

        // Direct interfaces.
        let get_svc = query(&mut m, evr, IID_IMFGETSERVICE);
        let cfg = query(&mut m, evr, IID_IEVRFILTERCONFIG);
        let cfg_ex = query(&mut m, evr, IID_IEVRFILTERCONFIGEX);
        let vr = query(&mut m, evr, IID_IMFVIDEORENDERER);

        assert_eq!(
            method(
                &mut m,
                "IEVRFilterConfigEx::GetNumberOfStreams",
                &[cfg, DATA]
            ),
            S_OK
        );
        assert_eq!(m.cpu.read_u32(DATA).unwrap(), 1);
        assert_eq!(
            method(&mut m, "IEVRFilterConfigEx::SetNumberOfStreams", &[cfg, 3]),
            S_OK
        );
        assert_eq!(m.ext.get::<State>().filters[&evr].pins.len(), 3);
        let _ = find_pin(&mut m, evr, "EVR Input0");
        let _ = find_pin(&mut m, evr, "EVR Input1");
        let _ = find_pin(&mut m, evr, "EVR Input2");
        assert_eq!(
            method(&mut m, "IEVRFilterConfigEx::SetConfigPrefs", &[cfg_ex, 0x5]),
            S_OK
        );
        assert_eq!(
            method(
                &mut m,
                "IEVRFilterConfigEx::GetConfigPrefs",
                &[cfg_ex, DATA]
            ),
            S_OK
        );
        assert_eq!(m.cpu.read_u32(DATA).unwrap(), 0x5);

        assert_eq!(
            method(&mut m, "IMFVideoRenderer::InitializeRenderer", &[vr, 0, 0]),
            S_OK
        );
        assert_eq!(
            method(
                &mut m,
                "IMFVideoRenderer::InitializeRenderer",
                &[vr, 0x100, 0]
            ),
            E_NOTIMPL
        );

        // Services.
        let (hr, _) = get_service_raw(&mut m, get_svc, GUID_NULL, IID_IMFVIDEODISPLAYCONTROL);
        assert_eq!(
            (hr, m.cpu.read_u32(DATA + 32).unwrap()),
            (MF_E_UNSUPPORTED_SERVICE, 0)
        );
        let (hr, _) = get_service_raw(
            &mut m,
            get_svc,
            MR_VIDEO_RENDER_SERVICE,
            IID_IMFVIDEOMIXERCONTROL,
        );
        assert_eq!((hr, m.cpu.read_u32(DATA + 32).unwrap()), (E_NOINTERFACE, 0));
        let (hr, display) = get_service_raw(
            &mut m,
            get_svc,
            MR_VIDEO_RENDER_SERVICE,
            IID_IMFVIDEODISPLAYCONTROL,
        );
        assert_eq!(hr, S_OK);
        assert_ne!(display, 0);
        let (hr, mixer) = get_service_raw(
            &mut m,
            get_svc,
            MR_VIDEO_MIXER_SERVICE,
            IID_IMFVIDEOMIXERCONTROL2,
        );
        assert_eq!(hr, S_OK);
        assert_ne!(mixer, 0);

        // Mixer control state and validation.
        assert_eq!(
            method(
                &mut m,
                "IMFVideoMixerControl2::SetStreamZOrder",
                &[mixer, 1, 7]
            ),
            S_OK
        );
        assert_eq!(
            method(
                &mut m,
                "IMFVideoMixerControl2::GetStreamZOrder",
                &[mixer, 1, DATA]
            ),
            S_OK
        );
        assert_eq!(m.cpu.read_u32(DATA).unwrap(), 7);
        assert_eq!(
            method(
                &mut m,
                "IMFVideoMixerControl2::SetStreamZOrder",
                &[mixer, 9, 1]
            ),
            E_INVALIDARG
        );
        write_norm(&mut m, DATA, [0.1, 0.2, 0.9, 0.8]);
        assert_eq!(
            method(
                &mut m,
                "IMFVideoMixerControl2::SetStreamOutputRect",
                &[mixer, 0, DATA]
            ),
            S_OK
        );
        write_norm(&mut m, DATA, [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(
            method(
                &mut m,
                "IMFVideoMixerControl2::GetStreamOutputRect",
                &[mixer, 0, DATA]
            ),
            S_OK
        );
        assert_eq!(read_norm(&m, DATA), [0.1, 0.2, 0.9, 0.8]);
        assert_eq!(
            method(
                &mut m,
                "IMFVideoMixerControl2::SetMixingPrefs",
                &[mixer, 0x3]
            ),
            S_OK
        );
        assert_eq!(
            method(
                &mut m,
                "IMFVideoMixerControl2::GetMixingPrefs",
                &[mixer, DATA]
            ),
            S_OK
        );
        assert_eq!(m.cpu.read_u32(DATA).unwrap(), 0x3);

        // Fullscreen rejection.
        assert_eq!(
            method(
                &mut m,
                "IMFVideoDisplayControl::SetFullscreen",
                &[display, 0]
            ),
            S_OK
        );
        assert_eq!(
            method(
                &mut m,
                "IMFVideoDisplayControl::SetFullscreen",
                &[display, 1]
            ),
            E_NOTIMPL
        );
        assert_eq!(
            method(
                &mut m,
                "IMFVideoDisplayControl::GetFullscreen",
                &[display, DATA]
            ),
            S_OK
        );
        assert_eq!(m.cpu.read_u32(DATA).unwrap(), 0);
    }

    #[cfg(any(not(feature = "gpu"), feature = "media"))]
    // spec: MEDIA-VIDEO-16
    #[test]
    fn evr_preserves_pre_graph_config_and_publishes_frames_and_split_current_image() {
        let mut m = test_machine();
        let evr = activate(&mut m, CLSID_ENHANCED_VIDEO_RENDERER, IID_IBASEFILTER);
        let get_svc = query(&mut m, evr, IID_IMFGETSERVICE);
        let (hr, display) = get_service_raw(
            &mut m,
            get_svc,
            MR_VIDEO_RENDER_SERVICE,
            IID_IMFVIDEODISPLAYCONTROL,
        );
        assert_eq!(hr, S_OK);

        // Configure before AddFilter and before pin connection.
        assert_eq!(
            method(
                &mut m,
                "IMFVideoDisplayControl::SetVideoWindow",
                &[display, 0x200]
            ),
            S_OK
        );
        // Without SetVideoPosition, destination defaults to the owner window's client rect.
        assert_eq!(
            method(
                &mut m,
                "IMFVideoDisplayControl::GetVideoPosition",
                &[display, DATA + 64, DATA + 80],
            ),
            S_OK
        );
        assert_eq!(read_norm(&m, DATA + 64), [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(read_rc(&m, DATA + 80), [0, 0, 800, 600]);
        assert_eq!(
            method(
                &mut m,
                "IMFVideoDisplayControl::SetBorderColor",
                &[display, 0x0011_2233]
            ),
            S_OK
        );
        write_norm(&mut m, DATA, [0.25, 0.0, 0.75, 1.0]);
        write_rc(&mut m, DATA + 16, [0, 0, 400, 400]);
        assert_eq!(
            method(
                &mut m,
                "IMFVideoDisplayControl::SetVideoPosition",
                &[display, DATA, DATA + 16],
            ),
            S_OK
        );
        // Invalid source rect MUST fail without altering previous values.
        write_norm(&mut m, DATA + 32, [0.8, 0.0, 0.2, 1.0]);
        assert_eq!(
            method(
                &mut m,
                "IMFVideoDisplayControl::SetVideoPosition",
                &[display, DATA + 32, 0],
            ),
            E_INVALIDARG
        );
        assert_eq!(
            method(
                &mut m,
                "IMFVideoDisplayControl::GetVideoPosition",
                &[display, DATA + 64, DATA + 80],
            ),
            S_OK
        );
        assert_eq!(read_norm(&m, DATA + 64), [0.25, 0.0, 0.75, 1.0]);
        assert_eq!(read_rc(&m, DATA + 80), [0, 0, 400, 400]);

        let graph = activate(&mut m, CLSID_FILTERGRAPH, IID_IFILTERGRAPH2);
        let control = query(&mut m, graph, IID_IMEDIACONTROL);
        assert_eq!(
            method(&mut m, "IFilterGraph2::AddFilter", &[graph, evr, 0]),
            S_OK
        );

        // Graph IVideoWindow / IBasicVideo are withheld for EVR graphs.
        let vw = query(&mut m, graph, IID_IVIDEOWINDOW);
        let bv = query(&mut m, graph, IID_IBASICVIDEO);
        assert_eq!(
            method(&mut m, "IVideoWindow::get_Owner", &[vw, DATA]),
            E_NOINTERFACE
        );
        assert_eq!(
            method(&mut m, "IBasicVideo2::get_VideoWidth", &[bv, DATA]),
            E_NOINTERFACE
        );

        let input_pin = find_pin(&mut m, evr, "EVR Input0");
        connect_guest_video(&mut m, input_pin, 4, 2);

        // Stream count cannot change while connected.
        let cfg = query(&mut m, evr, IID_IEVRFILTERCONFIG);
        assert_eq!(
            method(&mut m, "IEVRFilterConfigEx::SetNumberOfStreams", &[cfg, 2]),
            VFW_E_WRONG_STATE
        );

        // Verify native video size and preserved pre-graph window/position.
        assert_eq!(
            method(
                &mut m,
                "IMFVideoDisplayControl::GetNativeVideoSize",
                &[display, DATA, DATA + 8]
            ),
            S_OK
        );
        assert_eq!(m.cpu.read_u32(DATA).unwrap(), 4);
        assert_eq!(m.cpu.read_u32(DATA + 4).unwrap(), 2);

        // Source crop [0.25, 0, 0.75, 1] of 4x2 => rect (1,0,2,2), square 2x2 inside 400x400.
        assert_eq!(method(&mut m, "IMediaControl::Pause", &[control]), S_FALSE);
        let frame = [
            0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255, 255, 255, 255, 255, 10, 20, 30, 255,
            40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
        ];
        assert_eq!(receive_rgb32(&mut m, input_pin, &frame), S_OK);

        let layer = m
            .ext
            .get::<Vec<Option<VideoLayer>>>()
            .last()
            .unwrap()
            .as_ref()
            .unwrap();
        assert_eq!(
            (
                layer.source.x,
                layer.source.y,
                layer.source.w,
                layer.source.h
            ),
            (1, 0, 2, 2)
        );
        assert_eq!(
            (
                layer.destination.x,
                layer.destination.y,
                layer.destination.w,
                layer.destination.h,
            ),
            (10, 20, 400, 400)
        );
        assert_eq!(layer.background.unwrap().1, [0x11, 0x22, 0x33, 255]);

        // Switching to PreservePicture with uncropped 4x2 inside 400x400 letterboxes to 400x200.
        write_norm(&mut m, DATA, [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(
            method(
                &mut m,
                "IMFVideoDisplayControl::SetVideoPosition",
                &[display, DATA, 0]
            ),
            S_OK
        );
        let layer = m
            .ext
            .get::<Vec<Option<VideoLayer>>>()
            .last()
            .unwrap()
            .as_ref()
            .unwrap();
        assert_eq!(
            (
                layer.destination.x,
                layer.destination.y,
                layer.destination.w,
                layer.destination.h,
            ),
            (10, 120, 400, 200)
        );

        // AspectRatioMode = 0 stretches to full 400x400.
        assert_eq!(
            method(
                &mut m,
                "IMFVideoDisplayControl::SetAspectRatioMode",
                &[display, 0]
            ),
            S_OK
        );
        let layer = m
            .ext
            .get::<Vec<Option<VideoLayer>>>()
            .last()
            .unwrap()
            .as_ref()
            .unwrap();
        assert_eq!(
            (
                layer.destination.x,
                layer.destination.y,
                layer.destination.w,
                layer.destination.h,
            ),
            (10, 20, 400, 400)
        );

        // GetCurrentImage returns BITMAPINFOHEADER separately from CoTaskMemAlloc pixel bytes.
        let bih = DATA + 300;
        let dib_out = DATA + 360;
        let size_out = DATA + 364;
        let ts_out = DATA + 368;
        m.cpu.write(bih, &[0u8; 40]).unwrap();
        m.cpu.write_u32(bih, 40).unwrap();
        assert_eq!(
            method(
                &mut m,
                "IMFVideoDisplayControl::GetCurrentImage",
                &[display, bih, dib_out, size_out, ts_out],
            ),
            S_OK
        );
        assert_eq!(m.cpu.read_u32(bih).unwrap(), 40);
        assert_eq!(m.cpu.read_u32(bih + 4).unwrap(), 4);
        assert_eq!(m.cpu.read_u32(bih + 8).unwrap(), 2);
        let dib_ptr = m.cpu.read_u32(dib_out).unwrap();
        let dib_size = m.cpu.read_u32(size_out).unwrap();
        assert_ne!(dib_ptr, 0);
        assert_eq!(dib_size, 4 * 2 * 4);
        let mut out_pixels = vec![0u8; dib_size as usize];
        m.cpu.read(dib_ptr, &mut out_pixels).unwrap();
        assert_eq!(out_pixels.len(), 32);
        assert_eq!(m.cpu.read_u32(ts_out).unwrap(), 0);
        assert_eq!(m.cpu.read_u32(ts_out + 4).unwrap(), 0);
    }
}
