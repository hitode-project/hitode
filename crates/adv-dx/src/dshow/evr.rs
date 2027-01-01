//! Enhanced Video Renderer (EVR) COM interfaces backed by the host video
//! layer and VMR push-mode `IMemInputPin` pipeline. A custom mixer or presenter
//! hands the filter to Wine's EVR ([`custom`]).
use adv_cpu::backend::Prot;
use adv_device::media::VideoInfo;
use adv_device::surface::{BlitRect, VideoFrame, VideoLayer};
use adv_machine::{Conv, Env, Outcome};

use super::filter::INPUT;
use super::video::window::{Rect, writable};
use super::vmr::{FORMAT_VIDEOINFO2, write_word};
use super::*;

pub(crate) mod custom;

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
const MF_E_INVALIDREQUEST: u32 = 0xc00d_36b2;
const MF_E_INVALIDSTREAMNUMBER: u32 = 0xc00d_36b3;
const E_FAIL: u32 = 0x8000_4005;
const WS_CHILD: u32 = 0x4000_0000;
const WS_CLIPSIBLINGS: u32 = 0x0400_0000;
const EVR_MAX_STREAMS: u32 = 16;
const MF_VIDEO_ARMODE_PRESERVE_PICTURE: u32 = 0x1;
const MF_VIDEO_ARMODE_PRESERVE_PIXEL: u32 = 0x2;
const MF_VIDEO_ARMODE_VALID_MASK: u32 = 0x7;
const FULL_SOURCE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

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
    custom: Option<custom::Custom>,
    /// Its default presenter's and mixer's objects, which hand out the service
    /// interfaces. A renderer with custom ones has neither.
    services: Option<Services>,
    /// The application has chosen the number of streams.
    configured: bool,
    config_prefs: u32,
}

#[derive(Clone, Copy)]
struct Services {
    display: u32,
    mixer: u32,
}

/// The default presenter. As on Windows, the application may keep it, with its
/// settings, longer than the filter.
pub(crate) struct Display {
    /// The filter presenting through it, or zero.
    filter: u32,
    hwnd: u32,
    source_norm: [f32; 4],
    /// Nothing is shown before the application places the video.
    dest_rect: Option<Rect>,
    fullscreen: bool,
    aspect_mode: u32,
    border_color: u32,
    rendering_prefs: u32,
}

/// The default mixer.
pub(crate) struct Mixer {
    streams: Vec<Stream>,
    prefs: u32,
}

struct Stream {
    order: u32,
    rect: [f32; 4],
}

impl Evr {
    pub(crate) fn new(env: &mut Env<'_>, filter: u32) -> Result<Self, u32> {
        let faces = [Face::EvrDisplayControl, Face::EvrGetService];
        let display = create_internal(env, &faces, Obj::EvrDisplay(Display::new(filter)))?;
        let mixer = Mixer {
            streams: vec![Stream::new(0)],
            prefs: 0,
        };
        let mixer = match create_internal(env, &[Face::EvrMixerControl], Obj::EvrMixer(mixer)) {
            Ok(mixer) => mixer,
            Err(hr) => {
                release_internal(env, display);
                return Err(hr);
            }
        };
        Ok(Self {
            custom: None,
            services: Some(Services { display, mixer }),
            configured: false,
            config_prefs: 0,
        })
    }

    /// Part from the default presenter and mixer.
    pub(crate) fn detach(&mut self) -> Detached {
        Detached(self.services.take())
    }
}

/// Default objects no filter uses any more.
#[must_use]
pub(crate) struct Detached(Option<Services>);

impl Detached {
    pub(crate) fn release(self, env: &mut Env<'_>) {
        let Some(Services { display, mixer }) = self.0 else {
            return;
        };
        if let Some(Obj::EvrDisplay(display)) = payload_mut(env, display) {
            display.filter = 0;
        }
        release_internal(env, display);
        release_internal(env, mixer);
    }
}

impl Stream {
    fn new(order: u32) -> Self {
        Self {
            order,
            rect: FULL_SOURCE,
        }
    }
}

impl Display {
    fn new(filter: u32) -> Self {
        Self {
            filter,
            hwnd: 0,
            source_norm: FULL_SOURCE,
            dest_rect: None,
            fullscreen: false,
            aspect_mode: MF_VIDEO_ARMODE_PRESERVE_PICTURE | MF_VIDEO_ARMODE_PRESERVE_PIXEL,
            border_color: 0,
            rendering_prefs: 0,
        }
    }

    /// Where the owner's client area shows video: the screen, or the placed
    /// rectangle.
    fn area(&self, env: &Env<'_>) -> Option<Rect> {
        if !self.fullscreen {
            return self.dest_rect;
        }
        video::owner_geometry(env, self.hwnd).map(|geometry| Rect {
            left: 0,
            top: 0,
            width: geometry.canvas.0 as i32,
            height: geometry.canvas.1 as i32,
        })
    }

    /// The source pixels shown of `info`'s picture, and where they lie in
    /// `area`, relative to its corner.
    fn place(&self, info: &VideoInfo, aspect: (u32, u32), area: Rect) -> (Rect, Rect) {
        let edge = |fraction: f32, size: u32| (fraction * size as f32).round() as i32;
        let (width, height) = (info.width as i32, info.height as i32);
        let [left, top, right, bottom] = self.source_norm;
        let left = edge(left, info.width).min(width - 1);
        let top = edge(top, info.height).min(height - 1);
        let source = Rect {
            left,
            top,
            width: edge(right, info.width).max(left + 1) - left,
            height: edge(bottom, info.height).max(top + 1) - top,
        };
        let filled = Rect {
            left: 0,
            top: 0,
            ..area
        };
        let preserve = MF_VIDEO_ARMODE_PRESERVE_PICTURE | MF_VIDEO_ARMODE_PRESERVE_PIXEL;
        if self.aspect_mode & preserve == 0 {
            return (source, filled);
        }
        // A crop keeps the shape its pixels have in the whole picture.
        let shown = area.letterboxed(
            i64::from(source.width) * i64::from(aspect.0) * i64::from(height),
            i64::from(source.height) * i64::from(aspect.1) * i64::from(width),
        );
        (source, shown.unwrap_or(filled))
    }
}

/// The picture's proportions: what the connected type states, or its size.
fn picture_aspect(env: &Env<'_>, filter: u32, info: &VideoInfo) -> (u32, u32) {
    const LARGEST: u32 = 0xffff;
    let stated = vmr::connected_type(env, filter)
        .filter(|mt| mt.format_type == FORMAT_VIDEOINFO2 && mt.format.len() >= 72)
        .map(|mt| {
            let word = |at: usize| u32::from_le_bytes(mt.format[at..at + 4].try_into().unwrap());
            (word(56), word(60))
        })
        .filter(|&(x, y)| (1..=LARGEST).contains(&x) && (1..=LARGEST).contains(&y));
    let (x, y) = stated.unwrap_or((info.width, info.height));
    let (mut divisor, mut rest) = (x, y);
    while rest != 0 {
        (divisor, rest) = (rest, divisor % rest);
    }
    (x / divisor.max(1), y / divisor.max(1))
}

/// Whether `pin` feeds the presented picture. Only an EVR's reference stream
/// does; its substreams accept no type.
pub(crate) fn presents(env: &Env<'_>, pin: u32) -> bool {
    let state = env.ext.get::<State>();
    let filter = &state.filters[&state.pins[&pin].filter];
    filter.evr.is_none() || filter.pins.first() == Some(&pin)
}

fn readable(env: &Env<'_>, pointer: u32, len: u32) -> bool {
    pointer != 0 && env.cpu.accessible(pointer, len, Prot::READ)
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

/// Whether a normalized rectangle is ordered and lies in the unit square.
/// NaN fails every comparison.
fn in_picture([left, top, right, bottom]: [f32; 4]) -> bool {
    0.0 <= left && left <= right && right <= 1.0 && 0.0 <= top && top <= bottom && bottom <= 1.0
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

/// The graph `filter` presents in, unless another renderer or Wine's EVR does.
fn presenting(env: &Env<'_>, filter: u32) -> Option<(u32, VideoInfo)> {
    let state = env.ext.get::<State>();
    let graph = state.filters.get(&filter)?.graph;
    if custom::inner(env, filter).is_some() || video::renderer(env, graph) != Some(filter) {
        return None;
    }
    Some((graph, video::info(env, graph)?))
}

/// Give the graph's video the settings of the EVR presenting it, which may
/// predate the graph or the connection. Does nothing for other filters.
pub(crate) fn sync_video(env: &mut Env<'_>, filter: u32) {
    let Some((graph, info)) = presenting(env, filter) else {
        return;
    };
    let services = env.ext.get::<State>().filters[&filter].evr.as_ref();
    let Some(Services { display, .. }) = services.and_then(|evr| evr.services) else {
        return;
    };
    let display = display_of(env, display);
    let area = display.area(env);
    let position = area.unwrap_or(Rect::EMPTY);
    let (source, destination) = display.place(&info, picture_aspect(env, filter, &info), position);
    let (hwnd, fullscreen) = (display.hwnd, display.fullscreen);
    let window = &mut state(env).graphs.get_mut(&graph).unwrap().video;
    window.owner = hwnd;
    window.auto_show = false;
    window.style = WS_CHILD | WS_CLIPSIBLINGS;
    window.set_visible(hwnd != 0 && area.is_some());
    window.position = Some(position);
    window.source = Some(source);
    window.destination = Some(destination);
    window.fullscreen = fullscreen;
}

pub(crate) fn call(env: &mut Env<'_>, face: Face, method: &str, this: u32) -> Option<Outcome> {
    let object = canonical(env, this)?;
    let result = match face {
        Face::EvrVideoRenderer if method == "InitializeRenderer" => {
            return Some(custom::initialize(env, object));
        }
        Face::EvrDisplayControl if method == "GetIdealVideoSize" => {
            return Some(ideal_video_size(env));
        }
        Face::EvrDisplayControl if method == "GetCurrentImage" => {
            return Some(current_image(env, object));
        }
        Face::EvrGetService if method == "GetService" => get_service(env, object),
        Face::EvrFilterConfig => filter_config(env, object, method),
        Face::EvrDisplayControl => display_control(env, object, method),
        Face::EvrMixerControl => mixer_control(env, object, method),
        _ => return None,
    };
    Some(Outcome::Return(result))
}

fn filter_evr<'a>(env: &'a mut Env<'_>, filter: u32) -> Option<&'a mut Evr> {
    state(env).filters.get_mut(&filter)?.evr.as_mut()
}

fn display_of<'a>(env: &'a Env<'_>, object: u32) -> &'a Display {
    match payload(env, object) {
        Some(Obj::EvrDisplay(display)) => display,
        _ => unreachable!("only a display has its interface"),
    }
}

fn display_mut<'a>(env: &'a mut Env<'_>, object: u32) -> &'a mut Display {
    match payload_mut(env, object) {
        Some(Obj::EvrDisplay(display)) => display,
        _ => unreachable!("only a display has its interface"),
    }
}

fn mixer_mut<'a>(env: &'a mut Env<'_>, object: u32) -> &'a mut Mixer {
    match payload_mut(env, object) {
        Some(Obj::EvrMixer(mixer)) => mixer,
        _ => unreachable!("only a mixer has its interface"),
    }
}

pub(super) fn set_output_window(env: &mut Env<'_>, filter: u32, hwnd: u32) {
    let Some(display) = filter_evr(env, filter)
        .and_then(|evr| evr.services)
        .map(|s| s.display)
    else {
        return;
    };
    let rect = video::owner_geometry(env, hwnd).map(|size| Rect {
        left: 0,
        top: 0,
        width: size.width as i32,
        height: size.height as i32,
    });
    let d = display_mut(env, display);
    d.hwnd = hwnd;
    d.dest_rect = rect;
    sync_video(env, filter);
}

/// `IMFGetService::GetService` of a filter, or of a display, which has the
/// render service alone.
pub(super) fn get_service(env: &mut Env<'_>, object: u32) -> u32 {
    let (service_ptr, riid_ptr, output) = (env.arg(1), env.arg(2), env.arg(3));
    if service_ptr == 0 || riid_ptr == 0 || !writable(env, output, 4) {
        return E_POINTER;
    }
    let _ = env.cpu.write_u32(output, 0);
    let (Ok(service), Ok(requested)) = (read_guid(env, service_ptr), read_guid(env, riid_ptr))
    else {
        return E_POINTER;
    };
    let services = filter_evr(env, object).map(|evr| evr.services);
    let provider = match (service, services) {
        (MR_VIDEO_RENDER_SERVICE, None) => object,
        (MR_VIDEO_RENDER_SERVICE, Some(Some(services))) => services.display,
        (MR_VIDEO_MIXER_SERVICE, Some(Some(services))) => services.mixer,
        _ => return MF_E_UNSUPPORTED_SERVICE,
    };
    let com = state(env).com;
    match com.query::<Obj>(&mut env.sys.objects, provider.into(), requested) {
        Ok(pointer) => write_word(env, output, pointer as u32),
        Err(QueryError::NoInterface) => E_NOINTERFACE,
        Err(QueryError::ReferenceLimit) => E_OUTOFMEMORY,
        Err(QueryError::InvalidObject) => E_POINTER,
    }
}

fn filter_config(env: &mut Env<'_>, filter: u32, method: &str) -> u32 {
    let arg = env.arg(1);
    match method {
        // The number can be chosen once.
        "SetNumberOfStreams" => {
            let pins = state(env).filters[&filter].pins.len() as u32;
            let configured = filter_evr(env, filter).unwrap().configured;
            if arg > EVR_MAX_STREAMS || (arg == 0 && !configured) {
                return E_INVALIDARG;
            }
            if vmr::connected_type(env, filter).is_some() || (configured && arg != pins) {
                return VFW_E_WRONG_STATE;
            }
            if arg > 1 {
                adv_abi::warn_unavailable(
                    env,
                    "IEVRFilterConfig::SetNumberOfStreams",
                    "EVR substreams are not mixed; their pins accept no type",
                );
            }
            for stream in pins..arg {
                let name = EVR_PIN_NAMES[stream as usize];
                if let Err(hr) = filter::new_pin(env, filter, INPUT, name, MEDIATYPE_VIDEO, None) {
                    filter::drop_pins(env, filter, pins as usize);
                    return hr;
                }
            }
            let f = state(env).filters.get_mut(&filter).unwrap();
            f.vmr.as_mut().unwrap().streams = arg;
            let evr = f.evr.as_mut().unwrap();
            evr.configured = true;
            if let Some(Services { mixer, .. }) = evr.services {
                let streams = &mut mixer_mut(env, mixer).streams;
                streams.extend((streams.len() as u32..arg).map(Stream::new));
            }
            S_OK
        }
        "GetNumberOfStreams" => {
            let value = state(env).filters[&filter].pins.len() as u32;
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

/// Show the video with this display's present settings.
fn refresh(env: &mut Env<'_>, display: u32) -> u32 {
    let filter = display_of(env, display).filter;
    sync_video(env, filter);
    match presenting(env, filter) {
        Some((graph, _)) => video::refresh(env, graph),
        None => S_OK,
    }
}

fn display_control(env: &mut Env<'_>, object: u32, method: &str) -> u32 {
    match method {
        "GetNativeVideoSize" => {
            let (size, aspect) = (env.arg(1), env.arg(2));
            if size == 0 && aspect == 0 {
                return E_POINTER;
            }
            if [size, aspect]
                .iter()
                .any(|&pointer| pointer != 0 && !writable(env, pointer, 8))
            {
                return E_POINTER;
            }
            let filter = display_of(env, object).filter;
            let (native, shape) = match presenting(env, filter) {
                Some((_, info)) => (
                    (info.width, info.height),
                    picture_aspect(env, filter, &info),
                ),
                None => ((0, 0), (0, 0)),
            };
            for (pointer, (width, height)) in [(size, native), (aspect, shape)] {
                if pointer != 0 {
                    write_size(env, pointer, width, height);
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
                if !in_picture(r) || r[0] == r[2] || r[1] == r[3] {
                    return E_INVALIDARG;
                }
                Some(r)
            } else {
                None
            };
            let dst = if dst_ptr != 0 {
                match Rect::read(env, dst_ptr) {
                    Ok(r) if r.width >= 0 && r.height >= 0 => Some(r),
                    Ok(_) => return E_INVALIDARG,
                    Err(e) => return e,
                }
            } else {
                None
            };
            let display = display_mut(env, object);
            // As on Windows, a destination needs the window it lies in.
            if dst.is_some() && display.hwnd == 0 {
                return E_POINTER;
            }
            if let Some(src) = src {
                display.source_norm = src;
            }
            if let Some(dst) = dst {
                display.dest_rect = Some(dst);
            }
            refresh(env, object)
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
            let display = display_mut(env, object);
            let (source_norm, dest) = (
                display.source_norm,
                display.dest_rect.unwrap_or(Rect::EMPTY),
            );
            if src_ptr != 0 && write_norm_rect(env, src_ptr, source_norm) != S_OK {
                return E_POINTER;
            }
            if dst_ptr != 0 && dest.write(env, dst_ptr) != S_OK {
                return E_POINTER;
            }
            S_OK
        }
        "SetAspectRatioMode" => {
            let mode = env.arg(1);
            if mode & !MF_VIDEO_ARMODE_VALID_MASK != 0 {
                return E_INVALIDARG;
            }
            display_mut(env, object).aspect_mode = mode;
            refresh(env, object)
        }
        "GetAspectRatioMode" => {
            let mode = display_mut(env, object).aspect_mode;
            write_word(env, env.arg(1), mode)
        }
        "SetVideoWindow" => {
            let hwnd = env.arg(1);
            if video::owner_geometry(env, hwnd).is_none() {
                return E_INVALIDARG;
            }
            display_mut(env, object).hwnd = hwnd;
            refresh(env, object)
        }
        "GetVideoWindow" => {
            let hwnd = display_mut(env, object).hwnd;
            write_word(env, env.arg(1), hwnd)
        }
        "RepaintVideo" => refresh(env, object),
        // Windows stores this color but letterboxes with the mixer's black.
        "SetBorderColor" => {
            display_mut(env, object).border_color = env.arg(1);
            S_OK
        }
        "GetBorderColor" => {
            let color = display_mut(env, object).border_color;
            write_word(env, env.arg(1), color)
        }
        "SetRenderingPrefs" => {
            display_mut(env, object).rendering_prefs = env.arg(1);
            S_OK
        }
        "GetRenderingPrefs" => {
            let prefs = display_mut(env, object).rendering_prefs;
            write_word(env, env.arg(1), prefs)
        }
        "SetFullscreen" => {
            display_mut(env, object).fullscreen = env.arg(1) != 0;
            refresh(env, object)
        }
        "GetFullscreen" => {
            let fullscreen = display_mut(env, object).fullscreen;
            write_word(env, env.arg(1), fullscreen.into())
        }
        _ => E_NOTIMPL,
    }
}

/// The smallest and largest sizes worth presenting: one pixel, and the screen.
fn ideal_video_size(env: &mut Env<'_>) -> Outcome {
    let (smallest, largest) = (env.arg(1), env.arg(2));
    if (smallest == 0 && largest == 0)
        || [smallest, largest]
            .iter()
            .any(|&pointer| pointer != 0 && !writable(env, pointer, 8))
    {
        return Outcome::Return(E_POINTER);
    }
    if smallest != 0 {
        write_size(env, smallest, 1, 1);
    }
    if largest == 0 {
        return Outcome::Return(S_OK);
    }
    const SM_CXSCREEN: u32 = 0;
    const SM_CYSCREEN: u32 = 1;
    video::window::user(
        env,
        "GetSystemMetrics",
        vec![SM_CXSCREEN],
        move |env, width| {
            video::window::user(
                env,
                "GetSystemMetrics",
                vec![SM_CYSCREEN],
                move |env, height| Outcome::Return(write_size(env, largest, width, height)),
            )
        },
    )
}

/// The picture as presented, letterbox included, at the size of its area, and
/// its timestamp.
fn presented_image(env: &Env<'_>, display: &Display) -> Result<(Vec<u8>, i64), u32> {
    let filter = display.filter;
    let (graph, info) = presenting(env, filter).ok_or(MF_E_INVALIDREQUEST)?;
    let state = env.ext.get::<State>();
    let shown = &state.graphs[&graph].video_shown;
    let frame = video::latest(env, graph)
        .filter(|_| state.filters[&filter].state != graph::STOPPED && shown.frames != 0)
        .ok_or(MF_E_INVALIDREQUEST)?;
    let time = shown.time;
    let area = display
        .area(env)
        .filter(|rect| rect.width > 0 && rect.height > 0)
        .unwrap_or_else(|| Rect::image(&info));
    let (source, shown) = display.place(&info, picture_aspect(env, filter, &info), area);
    let (width, height) = (area.width as u32, area.height as u32);
    let layer = VideoLayer {
        frame,
        source: adv_device::surface::Rect {
            x: source.left as u32,
            y: source.top as u32,
            w: source.width as u32,
            h: source.height as u32,
        },
        destination: BlitRect {
            x: shown.left.into(),
            y: shown.top.into(),
            w: shown.width as u32,
            h: shown.height as u32,
        },
        background: None,
        clip: adv_device::surface::Rect {
            x: 0,
            y: 0,
            w: width,
            h: height,
        },
        canvas: (width, height),
        visible: true,
        hide_cursor: false,
    };
    let bgra = layer.image().map_err(|_| E_FAIL)?;
    let image = VideoFrame::from_bgra(width, height, width * 4, bgra.into());
    let whole = Rect {
        left: 0,
        top: 0,
        ..area
    };
    Ok((video::window::dib(&image, whole)?, time))
}

fn current_image(env: &mut Env<'_>, object: u32) -> Outcome {
    let (header_out, dib_out, size_out, time_out) =
        (env.arg(1), env.arg(2), env.arg(3), env.arg(4));
    if !readable(env, header_out, 40)
        || !writable(env, header_out, 40)
        || !writable(env, dib_out, 4)
        || !writable(env, size_out, 4)
        || (time_out != 0 && !writable(env, time_out, 8))
    {
        return Outcome::Return(E_POINTER);
    }
    if env.cpu.read_u32(header_out).unwrap_or(0) != 40 {
        return Outcome::Return(E_INVALIDARG);
    }
    let (mut header, time) = match presented_image(env, display_of(env, object)) {
        Ok(image) => image,
        Err(error) => return Outcome::Return(error),
    };
    let pixels = header.split_off(40);
    let size = pixels.len() as u32;
    task::copy(env, pixels, move |env, dib| {
        if dib == 0 {
            return Outcome::Return(E_OUTOFMEMORY);
        }
        let written = env.cpu.write(header_out, &header).is_ok()
            && env.cpu.write_u32(size_out, size).is_ok()
            && (time_out == 0 || write_i64(env, time_out, time));
        let output = if written { dib_out } else { 0 };
        task::hand_over(env, dib, output, |_, hr| Outcome::Return(hr))
    })
}

fn mixer_control(env: &mut Env<'_>, object: u32, method: &str) -> u32 {
    let a1 = env.arg(1);
    let a2 = env.arg(2);
    match method {
        "SetStreamZOrder" => {
            let streams = &mut mixer_mut(env, object).streams;
            if a2 as usize >= streams.len() {
                return E_INVALIDARG;
            }
            // The reference stream stays below every substream.
            match streams.get_mut(a1 as usize) {
                Some(stream) if (a1 == 0) == (a2 == 0) => {
                    stream.order = a2;
                    S_OK
                }
                _ => MF_E_INVALIDREQUEST,
            }
        }
        "GetStreamZOrder" => {
            if !writable(env, a2, 4) {
                return E_POINTER;
            }
            match mixer_mut(env, object).streams.get(a1 as usize) {
                Some(&Stream { order, .. }) => write_word(env, a2, order),
                None => MF_E_INVALIDSTREAMNUMBER,
            }
        }
        "SetStreamOutputRect" => {
            let rect = match read_norm_rect(env, a2) {
                Ok(r) => r,
                Err(e) => return e,
            };
            if !in_picture(rect) {
                return E_INVALIDARG;
            }
            match mixer_mut(env, object).streams.get_mut(a1 as usize) {
                Some(stream) => {
                    stream.rect = rect;
                    S_OK
                }
                None => MF_E_INVALIDSTREAMNUMBER,
            }
        }
        "GetStreamOutputRect" => {
            if !writable(env, a2, 16) {
                return E_POINTER;
            }
            match mixer_mut(env, object).streams.get(a1 as usize) {
                Some(&Stream { rect, .. }) => write_norm_rect(env, a2, rect),
                None => MF_E_INVALIDSTREAMNUMBER,
            }
        }
        "SetMixingPrefs" => {
            mixer_mut(env, object).prefs = a1;
            S_OK
        }
        "GetMixingPrefs" => {
            let prefs = mixer_mut(env, object).prefs;
            write_word(env, a1, prefs)
        }
        _ => E_NOTIMPL,
    }
}

#[cfg(test)]
mod tests;
