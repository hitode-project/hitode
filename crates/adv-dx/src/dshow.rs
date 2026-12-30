//! DirectShow (quartz) front: the filter graph manager, the system filters a game
//! can name by CLSID, and the pin, allocator and sample protocol shared with filters
//! the game implements itself. Graph semantics live here; demuxing and decoding are
//! adv-device's `media` decoder, and audio output is the DirectSound mixer.
//!
//! Every interface pointer handed to the guest is a guest-memory vtable of host
//! thunks. Pointers the guest hands back are called through their own vtables, so
//! host and guest objects are interchangeable on either side of a connection.
use std::collections::{BTreeMap, VecDeque};

use adv_abi::{AnsiStr, Registry, win32};
use adv_cpu::backend::{GuestExt, MemFault, Prot};
use adv_device::media::CodecFormat;
use adv_machine::{Conv, Env, Outcome};
use adv_os::Heaps;
use adv_os::com::{Com, Iid, QueryError};

mod automation;
mod dmo;
#[cfg(test)]
mod error_text_tests;
mod evr;
mod filter;
mod graph;
pub(crate) mod host;
pub use host::{
    DemuxFile, Host, MediaEntry, MediaTypes, Opened, Ranges, ReadFile, Sampled, WINE_EVR,
    WINE_QUARTZ,
};
mod sample;
mod stream;
mod task;
pub(crate) use stream::convert_bgra;
#[cfg(feature = "gpu")]
pub(crate) use stream::presented_video;
mod video;
mod vmr;
pub use video::{VideoProvider, VideoWindowGeometry, pump_video, set_video_provider};

/// Playback performed by the native graph, retained after graph release.
#[derive(Default)]
pub struct Playback {
    pub sources: u64,
    pub video_frames: u64,
    pub audio_frames: u64,
    pub completions: u64,
}

/// Count-only observations of DirectShow video publication and layer geometry.
#[derive(Default)]
pub struct VideoDiagnostics {
    pub published_frames: u64,
    pub layer_updates: u64,
    pub visible_updates: u64,
    pub empty_updates: u64,
    pub layer_errors: u64,
    pub last_frame_width: u32,
    pub last_frame_height: u32,
    pub last_visible_layer: Option<VideoLayerDiagnostics>,
}

#[derive(Clone, Copy, Default)]
pub struct VideoLayerDiagnostics {
    pub frame_width: u32,
    pub frame_height: u32,
    pub source: [u32; 4],
    pub destination: [i64; 4],
    pub clip: [u32; 4],
    pub canvas: [u32; 2],
}

pub(crate) const S_OK: u32 = 0;
pub(crate) const S_FALSE: u32 = 1;
pub(crate) const E_NOTIMPL: u32 = 0x8000_4001;
pub(crate) const E_NOINTERFACE: u32 = 0x8000_4002;
pub(crate) const E_POINTER: u32 = 0x8000_4003;
pub(crate) const E_UNEXPECTED: u32 = 0x8000_ffff;
pub(crate) const E_OUTOFMEMORY: u32 = 0x8007_000e;
pub(crate) const E_INVALIDARG: u32 = 0x8007_0057;
pub(crate) const VFW_E_NOT_CONNECTED: u32 = 0x8004_0209;
pub(crate) const VFW_E_NO_ALLOCATOR: u32 = 0x8004_020a;
pub(crate) const VFW_E_ALREADY_CONNECTED: u32 = 0x8004_0204;
pub(crate) const VFW_E_NOT_STOPPED: u32 = 0x8004_0224;
pub(crate) const VFW_E_CIRCULAR_GRAPH: u32 = 0x8004_0231;
pub(crate) const VFW_E_NO_ACCEPTABLE_TYPES: u32 = 0x8004_0207;
pub(crate) const VFW_E_INVALID_DIRECTION: u32 = 0x8004_0208;
pub(crate) const VFW_E_TYPE_NOT_ACCEPTED: u32 = 0x8004_022a;
pub(crate) const VFW_E_NOT_COMMITTED: u32 = 0x8004_0211;
pub(crate) const VFW_E_WRONG_STATE: u32 = 0x8004_0227;
pub(crate) const VFW_E_TIMEOUT: u32 = 0x8004_022e;
pub(crate) const VFW_E_NOT_FOUND: u32 = 0x8004_0216;
pub(crate) const VFW_S_DUPLICATE_NAME: u32 = 0x0004_022d;
pub(crate) const REGDB_E_CLASSNOTREG: u32 = 0x8004_0154;
pub(crate) const VFW_E_DUPLICATE_NAME: u32 = 0x8004_022d;
pub(crate) const VFW_E_ENUM_OUT_OF_SYNC: u32 = 0x8004_0203;
pub(crate) const VFW_E_UNSUPPORTED_STREAM: u32 = 0x8004_0265;

/// A GUID in its in-memory (little-endian first three fields) byte order.
pub(crate) const fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Iid {
    let a = d1.to_le_bytes();
    let b = d2.to_le_bytes();
    let c = d3.to_le_bytes();
    [
        a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d4[0], d4[1], d4[2], d4[3], d4[4], d4[5],
        d4[6], d4[7],
    ]
}
const fn quartz(d1: u32) -> Iid {
    guid(
        d1,
        0x0ad4,
        0x11ce,
        [0xb0, 0x3a, 0x00, 0x20, 0xaf, 0x0b, 0xa7, 0x70],
    )
}
const fn amovie(d1: u32) -> Iid {
    guid(
        d1,
        0x524f,
        0x11ce,
        [0x9f, 0x53, 0x00, 0x20, 0xaf, 0x0b, 0xa7, 0x70],
    )
}
pub(crate) const fn fourcc_type(d1: u32) -> Iid {
    guid(
        d1,
        0x0000,
        0x0010,
        [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71],
    )
}

pub(crate) const IID_IPERSIST: Iid = guid(0x0000_010c, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
pub(crate) const IID_IFILTERGRAPH: Iid = quartz(0x56a8_689f);
pub(crate) const IID_IGRAPHBUILDER: Iid = quartz(0x56a8_68a9);
pub(crate) const IID_IFILTERGRAPH2: Iid = guid(
    0x36b7_3882,
    0xc2c8,
    0x11cf,
    [0x8b, 0x46, 0x00, 0x80, 0x5f, 0x6c, 0xef, 0x60],
);
pub(crate) const IID_IMEDIACONTROL: Iid = quartz(0x56a8_68b1);
pub(crate) const IID_IMEDIAEVENT: Iid = quartz(0x56a8_68b6);
pub(crate) const IID_IMEDIAEVENTEX: Iid = quartz(0x56a8_68c0);
pub(crate) const IID_IMEDIAEVENTSINK: Iid = quartz(0x56a8_68a2);
pub(crate) const IID_IMEDIASEEKING: Iid = guid(
    0x36b7_3880,
    0xc2c8,
    0x11cf,
    [0x8b, 0x46, 0x00, 0x80, 0x5f, 0x6c, 0xef, 0x60],
);
pub(crate) const IID_IMEDIAPOSITION: Iid = quartz(0x56a8_68b2);
pub(crate) const IID_IBASICAUDIO: Iid = quartz(0x56a8_68b3);
pub(crate) const IID_IVIDEOWINDOW: Iid = quartz(0x56a8_68b4);
pub(crate) const IID_IBASICVIDEO: Iid = quartz(0x56a8_68b5);
pub(crate) const IID_IBASICVIDEO2: Iid = guid(
    0x329b_b360,
    0xf6ea,
    0x11d1,
    [0x90, 0x38, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x98],
);
pub(crate) const IID_IGRAPHCONFIG: Iid = guid(
    0x03a1_eb8e,
    0x32bf,
    0x4245,
    [0x85, 0x02, 0x11, 0x4d, 0x08, 0xa9, 0xcb, 0x88],
);
pub(crate) const IID_IGRAPHVERSION: Iid = quartz(0x56a8_68ab);
pub(crate) const IID_IVIDEOFRAMESTEP: Iid = guid(
    0xe46a_9787,
    0x2b71,
    0x444d,
    [0xa4, 0xb5, 0x1f, 0xab, 0x7b, 0x70, 0x8d, 0x6a],
);
pub(crate) const IID_IOBJECTWITHSITE: Iid = guid(
    0xfc48_01a3,
    0x2ba9,
    0x11cf,
    [0xa2, 0x29, 0x00, 0xaa, 0x00, 0x3d, 0x73, 0x52],
);
pub(crate) const IID_IMEDIAFILTER: Iid = quartz(0x56a8_6899);
pub(crate) const IID_IBASEFILTER: Iid = quartz(0x56a8_6895);
pub(crate) const IID_IENUMFILTERS: Iid = quartz(0x56a8_6893);
pub(crate) const IID_IENUMPINS: Iid = quartz(0x56a8_6892);
pub(crate) const IID_IPIN: Iid = quartz(0x56a8_6891);
pub(crate) const IID_IENUMMEDIATYPES: Iid = guid(
    0x89c3_1040,
    0x846b,
    0x11ce,
    [0x97, 0xd3, 0x00, 0xaa, 0x00, 0x55, 0x59, 0x5a],
);
const IID_IQUALITYCONTROL: Iid = quartz(0x56a8_68a5);
const IID_IMPEGAUDIODECODER: Iid = guid(
    0xb45d_d570,
    0x3c77,
    0x11d1,
    [0xab, 0xe1, 0, 0xa0, 0xc9, 5, 0xf3, 0x75],
);
const IID_IAMSTREAMSELECT: Iid = guid(
    0xc196_0960,
    0x17f5,
    0x11d1,
    [0xab, 0xe1, 0, 0xa0, 0xc9, 5, 0xf3, 0x75],
);
pub(crate) const IID_IMEMINPUTPIN: Iid = quartz(0x56a8_689d);
pub(crate) const IID_IMEMALLOCATOR: Iid = quartz(0x56a8_689c);
pub(crate) const IID_IMEDIASAMPLE: Iid = quartz(0x56a8_689a);
pub(crate) const IID_IASYNCREADER: Iid = quartz(0x56a8_68aa);
pub(crate) const IID_IFILESOURCEFILTER: Iid = quartz(0x56a8_68a6);

pub(crate) const MEDIATYPE_VIDEO: Iid = fourcc_type(0x7364_6976);
pub(crate) const MEDIATYPE_AUDIO: Iid = fourcc_type(0x7364_7561);
pub(crate) const MEDIATYPE_STREAM: Iid = amovie(0xe436_eb83);
pub(crate) const MEDIASUBTYPE_MPEG1SYSTEM: Iid = amovie(0xe436_eb84);
pub(crate) const MEDIASUBTYPE_MPEG1PAYLOAD: Iid = amovie(0xe436_eb81);
pub(crate) const MEDIASUBTYPE_MPEG1AUDIOPAYLOAD: Iid = fourcc_type(0x0000_0050);
pub(crate) const MEDIASUBTYPE_RGB565: Iid = amovie(0xe436_eb7b);
pub(crate) const MEDIASUBTYPE_RGB555: Iid = amovie(0xe436_eb7c);
pub(crate) const MEDIASUBTYPE_RGB24: Iid = amovie(0xe436_eb7d);
pub(crate) const MEDIASUBTYPE_RGB32: Iid = amovie(0xe436_eb7e);
pub(crate) const MEDIASUBTYPE_UYVY: Iid = fourcc_type(u32::from_le_bytes(*b"UYVY"));
pub(crate) const MEDIASUBTYPE_PCM: Iid = fourcc_type(0x0000_0001);
pub(crate) const FORMAT_VIDEOINFO: Iid = guid(
    0x0558_9f80,
    0xc356,
    0x11ce,
    [0xbf, 0x01, 0x00, 0xaa, 0x00, 0x55, 0x59, 0x5a],
);
pub(crate) const FORMAT_WAVEFORMATEX: Iid = guid(
    0x0558_9f81,
    0xc356,
    0x11ce,
    [0xbf, 0x01, 0x00, 0xaa, 0x00, 0x55, 0x59, 0x5a],
);
pub(crate) const GUID_NULL: Iid = [0; 16];

const CLSID_FILTERGRAPH: Iid = amovie(0xe436_ebb3);
const CLSID_VIDEO_RENDER: Iid = guid(
    0x70e1_02b0,
    0x5556,
    0x11ce,
    [0x97, 0xc0, 0, 0xaa, 0, 0x55, 0x59, 0x5a],
);
const CLSID_FILTERGRAPH_NO_THREAD: Iid = amovie(0xe436_ebb8);
const CLSID_MPEG1_SPLITTER: Iid = guid(
    0x3364_75d0,
    0x942a,
    0x11ce,
    [0xa8, 0x70, 0x00, 0xaa, 0x00, 0x2f, 0xea, 0xb5],
);
const CLSID_MPEG_VIDEO_CODEC: Iid = guid(
    0xfeb5_0740,
    0x7bef,
    0x11ce,
    [0x9b, 0xd9, 0x00, 0x00, 0xe2, 0x02, 0x59, 0x9c],
);
const CLSID_MPEG_AUDIO_CODEC: Iid = guid(
    0x4a22_86e0,
    0x7bef,
    0x11ce,
    [0x9b, 0xd9, 0x00, 0x00, 0xe2, 0x02, 0x59, 0x9c],
);
/// qasf's WM ASF Reader: a file source whose Load hands the file to the
/// common decoder, so Windows Media streams render natively.
pub(crate) const CLSID_WMASF_READER: Iid = guid(
    0x1874_63a0,
    0x5bb7,
    0x11d3,
    [0xac, 0xbe, 0x00, 0x80, 0xc7, 0x5e, 0x24, 0x6e],
);
const CLSID_DSOUND_RENDER: Iid = guid(
    0x7937_6820,
    0x07d0,
    0x11cf,
    [0xa2, 0x4d, 0x00, 0x20, 0xaf, 0xd7, 0x97, 0x67],
);
const CLSID_AUDIO_RENDER: Iid = guid(
    0xe306_29d1,
    0x27e5,
    0x11ce,
    [0x87, 0x5d, 0x00, 0x60, 0x8c, 0xb7, 0x80, 0x66],
);

const IID_IPERSISTSTREAM: Iid = guid(0x0000_0109, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);

/// One guest-visible vtable layout. The generated COM table supplies slots and
/// stack widths; a face may answer for every IID its vtable is a superset of.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Face {
    FilterGraph,
    MediaControl,
    MediaEvent,
    MediaEventSink,
    MediaSeeking,
    MediaPosition,
    BasicAudio,
    BasicVideo,
    VideoWindow,
    MediaFilter,
    ObjectWithSite,
    GraphConfig,
    GraphVersion,
    VideoFrameStep,
    BaseFilter,
    FileSource,
    EnumFilters,
    EnumPins,
    Pin,
    MemInputPin,
    EnumMediaTypes,
    MemAllocator,
    MediaSample,
    DmoWrapper,
    MediaBuffer,
    QualityControl,
    PersistStream,
    VmrFilterConfig,
    VmrWindowlessControl,
    VmrProtection,
    VmrMisc,
    VmrProperties,
    VmrQuality,
    VmrStatistics,
    VmrAspect,
    VmrDeinterlace,
    VmrBitmap,
    VmrMixer,
    VmrMonitor,
    VmrNotify,
    VmrAccelerator,
    VmrOverlay,
    EvrGetService,
    EvrFilterConfig,
    EvrVideoRenderer,
    EvrDisplayControl,
    EvrMixerControl,
    MpegAudioDecoder,
    StreamSelect,
    /// An aggregated object's own, non-delegating IUnknown.
    Inner,
}

const FACES: [(Face, &str); 50] = [
    (Face::FilterGraph, "IFilterGraph2"),
    (Face::MediaControl, "IMediaControl"),
    (Face::MediaEvent, "IMediaEventEx"),
    (Face::MediaEventSink, "IMediaEventSink"),
    (Face::MediaSeeking, "IMediaSeeking"),
    (Face::MediaPosition, "IMediaPosition"),
    (Face::BasicAudio, "IBasicAudio"),
    (Face::BasicVideo, "IBasicVideo2"),
    (Face::VideoWindow, "IVideoWindow"),
    (Face::MediaFilter, "IMediaFilter"),
    (Face::ObjectWithSite, "IObjectWithSite"),
    (Face::GraphConfig, "IGraphConfig"),
    (Face::GraphVersion, "IGraphVersion"),
    (Face::VideoFrameStep, "IVideoFrameStep"),
    (Face::BaseFilter, "IBaseFilter"),
    (Face::FileSource, "IFileSourceFilter"),
    (Face::EnumFilters, "IEnumFilters"),
    (Face::EnumPins, "IEnumPins"),
    (Face::Pin, "IPin"),
    (Face::MemInputPin, "IMemInputPin"),
    (Face::EnumMediaTypes, "IEnumMediaTypes"),
    (Face::MemAllocator, "IMemAllocator"),
    (Face::MediaSample, "IMediaSample"),
    (Face::DmoWrapper, "IDMOWrapperFilter"),
    (Face::MediaBuffer, "IMediaBuffer"),
    (Face::QualityControl, "IQualityControl"),
    (Face::PersistStream, "IPersistStream"),
    (Face::VmrFilterConfig, "IVMRFilterConfig"),
    (Face::VmrWindowlessControl, "IVMRWindowlessControl"),
    (Face::VmrProtection, "IAMCertifiedOutputProtection"),
    (Face::VmrMisc, "IAMFilterMiscFlags"),
    (Face::VmrProperties, "IKsPropertySet"),
    (Face::VmrQuality, "IQualityControl"),
    (Face::VmrStatistics, "IQualProp"),
    (Face::VmrAspect, "IVMRAspectRatioControl"),
    (Face::VmrDeinterlace, "IVMRDeinterlaceControl"),
    (Face::VmrBitmap, "IVMRMixerBitmap"),
    (Face::VmrMixer, "IVMRMixerControl"),
    (Face::VmrMonitor, "IVMRMonitorConfig"),
    (Face::VmrNotify, "IVMRSurfaceAllocatorNotify"),
    (Face::VmrAccelerator, "IAMVideoAccelerator"),
    (Face::VmrOverlay, "IOverlay"),
    (Face::EvrGetService, "IMFGetService"),
    (Face::EvrFilterConfig, "IEVRFilterConfigEx"),
    (Face::EvrVideoRenderer, "IMFVideoRenderer"),
    (Face::EvrDisplayControl, "IMFVideoDisplayControl"),
    (Face::EvrMixerControl, "IMFVideoMixerControl2"),
    (Face::MpegAudioDecoder, "IMpegAudioDecoder"),
    (Face::StreamSelect, "IAMStreamSelect"),
    (Face::Inner, "IUnknown"),
];

impl Face {
    fn interface(self) -> &'static str {
        FACES[self as usize].1
    }
    /// The IIDs this vtable answers for, besides IUnknown.
    fn iids(self) -> &'static [Iid] {
        match self {
            Face::FilterGraph => &[IID_IFILTERGRAPH, IID_IGRAPHBUILDER, IID_IFILTERGRAPH2],
            Face::MediaControl => &[IID_IMEDIACONTROL],
            Face::MediaEvent => &[IID_IMEDIAEVENT, IID_IMEDIAEVENTEX],
            Face::MediaEventSink => &[IID_IMEDIAEVENTSINK],
            Face::MediaSeeking => &[IID_IMEDIASEEKING],
            Face::MediaPosition => &[IID_IMEDIAPOSITION],
            Face::BasicAudio => &[IID_IBASICAUDIO],
            Face::BasicVideo => &[IID_IBASICVIDEO, IID_IBASICVIDEO2],
            Face::VideoWindow => &[IID_IVIDEOWINDOW],
            Face::MediaFilter => &[IID_IMEDIAFILTER, IID_IPERSIST],
            Face::ObjectWithSite => &[IID_IOBJECTWITHSITE],
            Face::GraphConfig => &[IID_IGRAPHCONFIG],
            Face::GraphVersion => &[IID_IGRAPHVERSION],
            Face::VideoFrameStep => &[IID_IVIDEOFRAMESTEP],
            Face::BaseFilter => &[IID_IBASEFILTER, IID_IMEDIAFILTER, IID_IPERSIST],
            Face::FileSource => &[IID_IFILESOURCEFILTER],
            Face::EnumFilters => &[IID_IENUMFILTERS],
            Face::EnumPins => &[IID_IENUMPINS],
            Face::Pin => &[IID_IPIN],
            Face::MemInputPin => &[IID_IMEMINPUTPIN],
            Face::EnumMediaTypes => &[IID_IENUMMEDIATYPES],
            Face::MemAllocator => &[IID_IMEMALLOCATOR],
            Face::MediaSample => &[IID_IMEDIASAMPLE],
            Face::DmoWrapper => &[dmo::IID_IDMOWRAPPERFILTER],
            Face::MediaBuffer => &[dmo::IID_IMEDIABUFFER],
            Face::QualityControl => &[IID_IQUALITYCONTROL],
            Face::PersistStream => &[IID_IPERSISTSTREAM],
            Face::VmrFilterConfig => &[vmr::IID_IVMRFILTERCONFIG],
            Face::VmrWindowlessControl => &[vmr::IID_IVMRWINDOWLESSCONTROL],
            Face::VmrProtection => &[vmr::IID_IAMCERTIFIEDOUTPUTPROTECTION],
            Face::VmrMisc => &[vmr::IID_IAMFILTERMISCFLAGS],
            Face::VmrProperties => &[vmr::IID_IKSPROPERTYSET],
            Face::VmrQuality => &[vmr::IID_IQUALITYCONTROL],
            Face::VmrStatistics => &[vmr::IID_IQUALPROP],
            Face::VmrAspect => &[vmr::IID_IVMRASPECTRATIOCONTROL],
            Face::VmrDeinterlace => &[vmr::IID_IVMRDEINTERLACECONTROL],
            Face::VmrBitmap => &[vmr::IID_IVMRMIXERBITMAP],
            Face::VmrMixer => &[vmr::IID_IVMRMIXERCONTROL],
            Face::VmrMonitor => &[vmr::IID_IVMRMONITORCONFIG],
            Face::VmrNotify => &[vmr::IID_IVMRSURFACEALLOCATORNOTIFY],
            Face::VmrAccelerator => &[vmr::IID_IAMVIDEOACCELERATOR],
            Face::VmrOverlay => &[vmr::IID_IOVERLAY],
            Face::EvrGetService => &[evr::IID_IMFGETSERVICE],
            Face::EvrFilterConfig => &[evr::IID_IEVRFILTERCONFIG, evr::IID_IEVRFILTERCONFIGEX],
            Face::EvrVideoRenderer => &[evr::IID_IMFVIDEORENDERER],
            Face::EvrDisplayControl => &[evr::IID_IMFVIDEODISPLAYCONTROL],
            Face::EvrMixerControl => &[
                evr::IID_IMFVIDEOMIXERCONTROL,
                evr::IID_IMFVIDEOMIXERCONTROL2,
            ],
            Face::MpegAudioDecoder => &[IID_IMPEGAUDIODECODER],
            Face::StreamSelect => &[IID_IAMSTREAMSELECT],
            Face::Inner => &[],
        }
    }
}

/// COM payload. Larger state lives in [`State`] maps keyed by the canonical pointer.
pub(crate) enum Obj {
    Graph,
    Filter,
    Pin,
    /// A snapshot of `graph`'s filters; quartz reports VFW_E_ENUM_OUT_OF_SYNC
    /// once the graph changes, until Reset takes a new snapshot.
    EnumFilters {
        graph: u32,
        list: Vec<u32>,
        position: usize,
    },
    EnumPins {
        filter: u32,
        list: Vec<u32>,
        position: usize,
    },
    EnumTypes {
        types: Vec<MediaType>,
        position: usize,
    },
    Allocator,
    Sample,
    DmoBuffer {
        sample: u32,
        length: u32,
    },
    EvrDisplay(evr::Display),
    EvrMixer(evr::Mixer),
}

pub(crate) struct State {
    com: Com,
    tables: BTreeMap<Face, u32>,
    pub(crate) graphs: BTreeMap<u32, graph::Graph>,
    pub(crate) filters: BTreeMap<u32, filter::Filter>,
    pub(crate) pins: BTreeMap<u32, filter::Pin>,
    pub(crate) allocators: BTreeMap<u32, sample::Allocator>,
    pub(crate) samples: BTreeMap<u32, sample::Sample>,
    pub(crate) sessions: BTreeMap<u32, stream::Session>,
    /// Delivery threads (by thread id) of guest audio inputs.
    pub(crate) audio_feeds: BTreeMap<u32, stream::AudioFeed>,
    pub(crate) next_session: u32,
    /// Graph window notifications (PostMessageA thunk, arguments) awaiting a guest call.
    pub(crate) pending_threads: Vec<u32>,
    /// Worker threads (by thread id) finishing an asynchronous graph Run.
    pub(crate) async_runs: BTreeMap<u32, (u32, u64)>,
    pub(crate) pending_posts: Vec<(u32, [u32; 4])>,
    /// The quartz type library and the ITypeInfo of each automation
    /// interface, loaded on first use and kept for the process, as strmbase does.
    type_library: u32,
    type_infos: BTreeMap<Iid, u32>,
}

/// Dispatch data: face index and slot, bound once per thunk.
fn data(face: Face, slot: u16) -> u64 {
    ((face as u64) << 16) | u64::from(slot)
}

#[win32(quartz, name = "AMGetErrorTextA", level = safe_fail)]
fn error_text_a(env: &mut Env<'_>, _hr: i32, _output: AnsiStr, _capacity: u32) -> u32 {
    adv_abi::warn_unavailable(
        env,
        "quartz.dll!AMGetErrorTextA",
        "DirectShow error-message lookup is unavailable; caller output is retained",
    );
    0
}

fn interface_methods(interface: &str) -> Vec<(&'static str, Conv, u16)> {
    let from_abi: Vec<_> = adv_abi::signature::com_signatures()
        .iter()
        .filter(|signature| signature.module == interface)
        .filter_map(|signature| Some((signature.name, signature.conv?, signature.com_slot?)))
        .collect();
    if !from_abi.is_empty() {
        return from_abi;
    }
    dmo::interface_methods(interface)
        .or_else(|| filter::interface_methods(interface).map(<[_]>::to_vec))
        .or_else(|| vmr::interface_methods(interface).map(<[_]>::to_vec))
        .or_else(|| evr::interface_methods(interface).map(<[_]>::to_vec))
        .unwrap_or_default()
}

pub fn register(registry: &mut Registry) {
    registry.register(error_text_a_ABI);
    for (face, interface) in FACES {
        for (name, conv, slot) in interface_methods(interface) {
            registry.add_with_data(
                "quartz.dll",
                &format!("{interface}::{name}"),
                conv,
                dispatch,
                data(face, slot),
            );
        }
    }
    registry.add(
        "quartz.dll",
        stream::THREAD_ENTRY,
        Conv::Stdcall { argc: 1 },
        stream::thread_entry,
    );
    registry.add(
        "quartz.dll",
        "VMRWindowProc",
        Conv::Stdcall { argc: 4 },
        video::window::vmr_window_proc,
    );
    crate::refcounts::install(registry, "quartz.dll");
}

/// Register the classes; vtables are built on first activation.
pub fn install<B: adv_cpu::backend::Backend>(m: &mut adv_machine::Machine<B>) {
    let classes = m.ext.get_or_default::<adv_os::com::ClassFactories>();
    classes.register(CLSID_FILTERGRAPH, graph::create);
    classes.register(CLSID_FILTERGRAPH_NO_THREAD, graph::create);
    classes.register(CLSID_MPEG1_SPLITTER, filter::create_splitter);
    classes.register(CLSID_MPEG_VIDEO_CODEC, filter::create_video_decoder);
    classes.register(CLSID_MPEG_AUDIO_CODEC, filter::create_audio_decoder);
    classes.register(CLSID_DSOUND_RENDER, filter::create_audio_renderer);
    classes.register(CLSID_AUDIO_RENDER, filter::create_audio_renderer);
    classes.register(dmo::CLSID_DMO_WRAPPER, dmo::create);
    classes.register(CLSID_WMASF_READER, filter::create_asf_reader);
    classes.register(
        vmr::CLSID_VIDEO_MIXING_RENDERER,
        filter::create_vmr_renderer,
    );
    classes.register(
        evr::CLSID_ENHANCED_VIDEO_RENDERER,
        filter::create_evr_renderer,
    );
}

/// Filter graph classes implemented by the file playback front.
pub fn is_filter_graph(class: &Iid) -> bool {
    matches!(*class, CLSID_FILTERGRAPH | CLSID_FILTERGRAPH_NO_THREAD)
}

/// Shared graph identities and COM slot numbers. Each guest ABI supplies
/// its own thunks and pointer marshalling.
pub fn playback_interfaces() -> impl Iterator<Item = (&'static [Iid], Vec<(&'static str, u16)>)> {
    [
        Face::FilterGraph,
        Face::MediaControl,
        Face::MediaEvent,
        Face::MediaSeeking,
        Face::MediaPosition,
        Face::BasicAudio,
        Face::BasicVideo,
        Face::VideoWindow,
    ]
    .into_iter()
    .map(|face| {
        let methods = interface_methods(face.interface())
            .into_iter()
            .map(|(name, _, slot)| (name, slot))
            .collect();
        (face.iids(), methods)
    })
}

/// Classes exported by the native graph front. Wine retains its audio
/// renderer factories so external push graphs receive their samples.
pub fn has_graph_class(class: &Iid) -> bool {
    [
        CLSID_FILTERGRAPH,
        CLSID_FILTERGRAPH_NO_THREAD,
        CLSID_MPEG1_SPLITTER,
        CLSID_MPEG_VIDEO_CODEC,
        CLSID_MPEG_AUDIO_CODEC,
        dmo::CLSID_DMO_WRAPPER,
        CLSID_WMASF_READER,
        vmr::CLSID_VIDEO_MIXING_RENDERER,
        evr::CLSID_ENHANCED_VIDEO_RENDERER,
    ]
    .contains(class)
}

fn initialize(env: &mut Env<'_>) -> Result<(), String> {
    if env.ext.try_get::<State>().is_some() {
        return Ok(());
    }
    let mut tables = BTreeMap::new();
    for (face, interface) in FACES {
        let methods = interface_methods(interface);
        let slots = methods
            .iter()
            .map(|&(_, _, slot)| usize::from(slot) + 1)
            .max()
            .unwrap_or(0);
        let table = alloc(env, slots as u32 * 4).ok_or("DirectShow vtable allocation")?;
        for (name, _, slot) in methods {
            let name = format!("{interface}::{name}");
            let method = env
                .sys
                .thunks
                .publish(env.cpu, "quartz.dll", &name)
                .map_err(|e| e.to_string())?;
            env.cpu
                .write_u32(table + u32::from(slot) * 4, method)
                .map_err(|e| e.to_string())?;
        }
        tables.insert(face, table);
    }
    let com = Com::new(&mut env.sys.objects).ok_or("COM namespace exhausted")?;
    env.ext.insert(State {
        com,
        tables,
        graphs: BTreeMap::new(),
        filters: BTreeMap::new(),
        pins: BTreeMap::new(),
        allocators: BTreeMap::new(),
        samples: BTreeMap::new(),
        sessions: BTreeMap::new(),
        audio_feeds: BTreeMap::new(),
        next_session: 1,
        pending_threads: Vec::new(),
        async_runs: BTreeMap::new(),
        pending_posts: Vec::new(),
        type_library: 0,
        type_infos: BTreeMap::new(),
    });
    Ok(())
}

pub(crate) fn state<'a>(env: &'a mut Env<'_>) -> &'a mut State {
    env.ext.get_mut::<State>()
}

pub(crate) fn alloc(env: &mut Env<'_>, len: u32) -> Option<u32> {
    if let Some(host) = env.ext.try_get::<Host>() {
        return (host.allocator.allocate)(env, len);
    }
    let heaps = env.ext.get_mut::<Heaps>();
    heaps.alloc(env.cpu, &mut env.sys.vm, heaps.process_heap, len, true)
}

pub(crate) fn free(env: &mut Env<'_>, pointer: u32) {
    if let Some(host) = env.ext.try_get::<Host>() {
        (host.allocator.free)(env, pointer);
        return;
    }
    let heaps = env.ext.get_mut::<Heaps>();
    heaps.free(env.cpu, &mut env.sys.vm, heaps.process_heap, pointer);
}

/// Publish a host object with one vtable pointer per face. Returns the face
/// pointers in order; the first is canonical. The caller stores its own state
/// under that pointer before handing any of them to the guest.
pub(crate) fn create(env: &mut Env<'_>, faces: &[Face], value: Obj) -> Result<Vec<u32>, u32> {
    create_counted(env, faces, value, false)
}

/// [`create`] for an aggregated object: IUnknown moves to the last face, which
/// keeps its own count. Host dispatch counts every face, because the others
/// forward their references to the controlling outer object.
pub(crate) fn create_aggregated(
    env: &mut Env<'_>,
    faces: &[Face],
    value: Obj,
) -> Result<Vec<u32>, u32> {
    create_counted(env, faces, value, true)
}

fn create_counted(
    env: &mut Env<'_>,
    faces: &[Face],
    value: Obj,
    aggregated: bool,
) -> Result<Vec<u32>, u32> {
    initialize(env).map_err(|error| {
        log::warn!("DirectShow: {error}");
        E_OUTOFMEMORY
    })?;
    let block = alloc(env, faces.len() as u32 * 8).ok_or(E_OUTOFMEMORY)?;
    let pointers: Vec<u32> = (0..faces.len() as u32).map(|i| block + i * 8).collect();
    for (&face, &pointer) in faces.iter().zip(&pointers) {
        let table = state(env).tables[&face];
        if env.cpu.write_u32(pointer, table).is_err() {
            free(env, block);
            return Err(E_OUTOFMEMORY);
        }
    }
    let com = state(env).com;
    let Some(id) = com.create(&mut env.sys.objects, block, faces[0].iids()[0], value) else {
        free(env, block);
        return Err(E_OUTOFMEMORY);
    };
    for (&face, &pointer) in faces.iter().zip(&pointers) {
        for &iid in face.iids() {
            if !com.register_interface(&mut env.sys.objects, id, iid, pointer) {
                release(env, block);
                return Err(E_OUTOFMEMORY);
            }
        }
    }
    if aggregated {
        let inner = *pointers.last().unwrap();
        if !com.register_separate(&mut env.sys.objects, id, adv_os::com::IUNKNOWN, inner) {
            release(env, block);
            return Err(E_OUTOFMEMORY);
        }
    } else {
        com.enable_guest(env, id);
    }
    Ok(pointers)
}

/// Canonical (IUnknown) pointer of a host object, given any of its faces.
pub(crate) fn canonical(env: &Env<'_>, pointer: u32) -> Option<u32> {
    let state = env.ext.try_get::<State>()?;
    let id = state.com.identity::<Obj>(&env.sys.objects, pointer)?;
    state.com.canonical(&env.sys.objects, id)
}

pub(crate) fn payload<'a>(env: &'a Env<'_>, pointer: u32) -> Option<&'a Obj> {
    let state = env.ext.try_get::<State>()?;
    state.com.get::<Obj>(&env.sys.objects, pointer)
}

pub(crate) fn payload_mut<'a>(env: &'a mut Env<'_>, pointer: u32) -> Option<&'a mut Obj> {
    let com = env.ext.try_get::<State>()?.com;
    com.get_mut::<Obj>(&mut env.sys.objects, pointer)
}

pub(crate) fn add_ref(env: &mut Env<'_>, pointer: u32) -> u32 {
    let Some(state) = env.ext.try_get::<State>() else {
        return 0;
    };
    let owner = state
        .pins
        .get(&canonical(env, pointer).unwrap_or(0))
        .map(|p| p.filter)
        .unwrap_or(pointer);
    state
        .com
        .add_ref::<Obj>(&mut env.sys.objects, owner)
        .unwrap_or(0)
}

/// Host-side Release; samples return to their allocator instead of being destroyed.
pub(crate) fn release(env: &mut Env<'_>, pointer: u32) -> u32 {
    let Some(state) = env.ext.try_get::<State>() else {
        return 0;
    };
    let owner = state
        .pins
        .get(&canonical(env, pointer).unwrap_or(0))
        .map(|p| p.filter);
    if let Some(owner) = owner {
        return release(env, owner);
    }
    let com = state.com;
    let canonical = canonical(env, pointer);
    let Some(released) = com.release::<Obj>(&mut env.sys.objects, pointer) else {
        return 0;
    };
    if released.references == 0
        && let Some(canonical) = canonical
    {
        sample::returned(env, canonical);
    }
    if let Some(destroyed) = released.destroyed {
        if let Some(canonical) = canonical {
            destroyed_object(env, canonical, &destroyed.value);
        }
        // All faces share one block, which starts at the canonical pointer.
        if let Some(&first) = destroyed.interfaces.iter().min() {
            free(env, first);
        }
    }
    released.references
}

fn destroyed_object(env: &mut Env<'_>, canonical: u32, value: &Obj) {
    let state = state(env);
    match value {
        Obj::Graph => {
            video::detach(env, canonical);
            self::state(env).graphs.remove(&canonical);
        }
        Obj::Filter => {
            let Some(filter) = state.filters.remove(&canonical) else {
                return;
            };
            if let Some(handle) = filter.source.and_then(|s| s.file_handle) {
                host::close(env, handle);
            }
            if let Some(dmo) = filter.dmo {
                dmo::destroyed(env, dmo);
            }
            if let Some(vmr) = filter.vmr {
                vmr::destroyed(env, vmr);
            }
            if let Some(mut evr) = filter.evr {
                evr.detach().release(env);
            }
            for pin in filter.pins {
                release_internal(env, pin);
            }
        }
        Obj::Pin => {
            state.pins.remove(&canonical);
        }
        Obj::Allocator => {
            if let Some(allocator) = state.allocators.remove(&canonical) {
                let wake = allocator.wake;
                env.sys.objects.close(wake);
            }
        }
        Obj::Sample => {
            state.samples.remove(&canonical);
        }
        Obj::EnumPins { filter, .. } => {
            release(env, *filter);
        }
        Obj::DmoBuffer { .. }
        | Obj::EnumFilters { .. }
        | Obj::EnumTypes { .. }
        | Obj::EvrDisplay(_)
        | Obj::EvrMixer(_) => {}
    }
}

/// Keep a host object alive without a guest-visible reference.
pub(crate) fn retain_internal(env: &mut Env<'_>, pointer: u32) -> bool {
    let com = state(env).com;
    let Some(id) = com.identity::<Obj>(&env.sys.objects, pointer) else {
        return false;
    };
    com.retain_internal(&mut env.sys.objects, id)
}

/// Drop a reference from [`retain_internal`].
pub(crate) fn release_internal(env: &mut Env<'_>, pointer: u32) {
    let com = state(env).com;
    if let Some(id) = com.identity::<Obj>(&env.sys.objects, pointer)
        && let Some(Some(destroyed)) = com.release_internal::<Obj>(&mut env.sys.objects, id)
    {
        destroyed_object(env, pointer, &destroyed.value);
        if let Some(&first) = destroyed.interfaces.iter().min() {
            free(env, first);
        }
    }
}

/// An object only the host holds until the application takes a reference: its
/// canonical pointer, for [`release_internal`].
pub(crate) fn create_internal(env: &mut Env<'_>, faces: &[Face], value: Obj) -> Result<u32, u32> {
    let object = create(env, faces, value)?[0];
    let retained = retain_internal(env, object);
    release(env, object);
    if retained {
        Ok(object)
    } else {
        Err(E_OUTOFMEMORY)
    }
}

/// The filter whose last reference a Release of `this` drops.
pub(crate) fn last_reference(env: &Env<'_>, this: u32) -> Option<u32> {
    let state = env.ext.try_get::<State>()?;
    let last = |object| {
        let id = state.com.identity::<Obj>(&env.sys.objects, object);
        id.and_then(|id| state.com.references(&env.sys.objects, id)) == Some(1)
    };
    let object = canonical(env, this)?;
    let filter = match payload(env, object)? {
        Obj::Filter => object,
        Obj::Pin => state.pins.get(&object)?.filter,
        // An enumerator holds its filter.
        Obj::EnumPins { filter, .. } if last(object) => *filter,
        _ => return None,
    };
    last(filter).then_some(filter)
}

fn dispatch(env: &mut Env<'_>) -> Outcome {
    let data = env.sys.thunks.get(env.thunk).f.data;
    let face = FACES[(data >> 16) as usize].0;
    let slot = data as u16;
    let this = env.arg(0);
    let method = env.sys.thunks.get(env.thunk).name.clone();
    let method = method.rsplit("::").next().unwrap_or("").to_owned();
    if env.ext.try_get::<State>().is_none() {
        return Outcome::Return(E_UNEXPECTED);
    }
    if payload(env, this).is_none() {
        log::warn!(
            "DirectShow {}::{method}: unknown this {this:#x}",
            face.interface()
        );
        return Outcome::Return(E_POINTER);
    }
    if slot <= 2
        && let Some((outer, inner)) = aggregate(env, this)
        && this != inner
    {
        let args = if slot == 0 {
            vec![env.arg(1), env.arg(2)]
        } else {
            vec![]
        };
        return guest_call(env, outer, slot.into(), args, |_, value| {
            Outcome::Return(value)
        });
    }
    if slot == 0 && face == Face::Inner {
        return graph::inner_query(env, this, env.arg(1), env.arg(2));
    }
    if slot == 0
        && let Some(graph) = graph::mapper::target(env, this, env.arg(1))
    {
        return graph::mapper::query(env, graph, env.arg(1), env.arg(2));
    }
    if slot == 0 && matches!(payload(env, this), Some(Obj::Filter)) {
        let hr = query_interface(env, this, env.arg(1), env.arg(2));
        let filter = canonical(env, this).unwrap();
        let inner = evr::custom::inner(env, filter).unwrap_or_else(|| dmo::inner(env, filter));
        if hr == E_NOINTERFACE && inner != 0 {
            return guest_call(env, inner, 0, vec![env.arg(1), env.arg(2)], |_, hr| {
                Outcome::Return(hr)
            });
        }
        return Outcome::Return(hr);
    }
    if slot == 2
        && let Some(outcome) = dmo::release_method(env, this)
            .or_else(|| evr::custom::release_method(env, this))
            .or_else(|| vmr::release_window(env, this))
    {
        return outcome;
    }
    match slot {
        0 => return Outcome::Return(query_interface(env, this, env.arg(1), env.arg(2))),
        1 => return Outcome::Return(add_ref(env, this)),
        2 => return graph::release_method(env, this),
        _ => {}
    }
    if let Some(outcome) = evr::custom::forward(env, face, slot.into(), this) {
        return outcome;
    }
    if let Some(outcome) = automation::call(env, face, &method, this) {
        return outcome;
    }
    if matches!(face, Face::MediaSeeking | Face::MediaPosition)
        && let Some(pin) = filter::host_pin(env, this)
    {
        return filter::seeking(env, pin, &method);
    }
    let outcome = match face {
        Face::FilterGraph
        | Face::MediaControl
        | Face::MediaEvent
        | Face::MediaEventSink
        | Face::MediaSeeking
        | Face::MediaPosition
        | Face::BasicAudio
        | Face::MediaFilter
        | Face::ObjectWithSite
        | Face::GraphConfig
        | Face::GraphVersion
        | Face::VideoFrameStep => graph::call(env, face, &method, this),
        Face::BasicVideo | Face::VideoWindow => {
            vmr::call(env, face, &method, this).or_else(|| graph::call(env, face, &method, this))
        }
        Face::BaseFilter
        | Face::FileSource
        | Face::EnumFilters
        | Face::EnumPins
        | Face::Pin
        | Face::MemInputPin
        | Face::EnumMediaTypes
        | Face::DmoWrapper
        | Face::MpegAudioDecoder
        | Face::StreamSelect => filter::call(env, face, &method, this),
        Face::QualityControl | Face::VmrQuality => vmr::call(env, face, &method, this)
            .or_else(|| filter::call(env, Face::QualityControl, &method, this)),
        Face::MemAllocator | Face::MediaSample => sample::call(env, face, &method, this),
        Face::VmrFilterConfig | Face::VmrWindowlessControl => vmr::call(env, face, &method, this),
        Face::MediaBuffer => dmo::buffer_method(env, this, &method),
        Face::PersistStream => filter::call(env, Face::BaseFilter, &method, this),
        Face::VmrProtection
        | Face::VmrMisc
        | Face::VmrProperties
        | Face::VmrStatistics
        | Face::VmrAspect
        | Face::VmrDeinterlace
        | Face::VmrBitmap
        | Face::VmrMixer
        | Face::VmrMonitor
        | Face::VmrNotify
        | Face::VmrAccelerator
        | Face::VmrOverlay => vmr::call(env, face, &method, this),
        Face::EvrGetService
        | Face::EvrFilterConfig
        | Face::EvrVideoRenderer
        | Face::EvrDisplayControl
        | Face::EvrMixerControl => evr::call(env, face, &method, this),
        Face::Inner => None,
    };
    outcome.unwrap_or_else(|| {
        log::debug!("DirectShow {}::{method}: not implemented", face.interface());
        Outcome::Return(E_NOTIMPL)
    })
}

/// The controlling outer object and the inner IUnknown of the aggregated graph
/// or filter owning `this`. Every face but the inner IUnknown forwards
/// QueryInterface, AddRef and Release to the outer object.
pub(crate) fn aggregate(env: &Env<'_>, this: u32) -> Option<(u32, u32)> {
    let key = canonical(env, this)?;
    let state = env.ext.get::<State>();
    let (outer, inner) = match state.graphs.get(&key) {
        Some(graph) => (graph.outer, graph.inner),
        None => state.filters.get(&key).map(|f| (f.outer, f.inner))?,
    };
    (outer != 0).then_some((outer, inner))
}

pub(crate) fn query_interface(env: &mut Env<'_>, this: u32, iid: u32, output: u32) -> u32 {
    if output == 0 || iid == 0 {
        return E_POINTER;
    }
    let _ = env.cpu.write_u32(output, 0);
    let Ok(requested) = read_guid(env, iid) else {
        return E_POINTER;
    };
    if let Some(filter) = canonical(env, this)
        && !vmr::supports(env, filter, requested)
    {
        return E_NOINTERFACE;
    }
    let com = state(env).com;
    let resolved = com.resolve_interface::<Obj>(&mut env.sys.objects, this, requested);
    match resolved {
        Ok(pointer) => {
            if add_ref(env, pointer) == 0 {
                return E_OUTOFMEMORY;
            }
            let _ = env.cpu.write_u32(output, pointer);
            S_OK
        }
        Err(QueryError::NoInterface) => E_NOINTERFACE,
        Err(QueryError::ReferenceLimit) => E_OUTOFMEMORY,
        Err(QueryError::InvalidObject) => E_POINTER,
    }
}

pub(crate) fn read_guid(env: &Env<'_>, pointer: u32) -> Result<Iid, MemFault> {
    let mut bytes = [0; 16];
    env.cpu.read(pointer, &mut bytes)?;
    Ok(bytes)
}

pub(crate) fn write_guid(env: &mut Env<'_>, pointer: u32, value: &Iid) -> Result<(), MemFault> {
    env.cpu.write(pointer, value)
}

pub(crate) fn write_i64(env: &mut Env<'_>, pointer: u32, value: i64) -> bool {
    pointer != 0 && env.cpu.write(pointer, &value.to_le_bytes()).is_ok()
}

pub(crate) fn read_i64(env: &Env<'_>, pointer: u32) -> Option<i64> {
    let mut bytes = [0; 8];
    (pointer != 0 && env.cpu.read(pointer, &mut bytes).is_ok()).then(|| i64::from_le_bytes(bytes))
}

/// The i64 argument occupying stack words `index` and `index + 1`.
pub(crate) fn arg_i64(env: &Env<'_>, index: u32) -> i64 {
    (u64::from(env.arg(index)) | (u64::from(env.arg(index + 1)) << 32)) as i64
}

pub(crate) fn arg_f64(env: &Env<'_>, index: u32) -> f64 {
    f64::from_bits(u64::from(env.arg(index)) | (u64::from(env.arg(index + 1)) << 32))
}

pub(crate) fn read_wide(env: &Env<'_>, pointer: u32, max: usize) -> Vec<u16> {
    let mut text = Vec::new();
    if pointer == 0 {
        return text;
    }
    while text.len() < max {
        match env.cpu.read_u16(pointer + text.len() as u32 * 2) {
            Ok(0) | Err(_) => break,
            Ok(c) => text.push(c),
        }
    }
    text
}

/// Call method `slot` of any COM pointer, host or guest, through its vtable.
pub(crate) fn guest_call(
    env: &mut Env<'_>,
    this: u32,
    slot: u32,
    args: Vec<u32>,
    then: impl FnOnce(&mut Env<'_>, u32) -> Outcome + 'static,
) -> Outcome {
    let target = env
        .cpu
        .read_u32(this)
        .and_then(|table| env.cpu.read_u32(table + slot * 4));
    match target {
        Ok(target) if this != 0 && target != 0 => {
            let mut all = Vec::with_capacity(args.len() + 1);
            all.push(this);
            all.extend(args);
            Outcome::call(target, all, move |env, resume| then(env, resume.value()))
        }
        _ => then(env, E_POINTER),
    }
}

pub(crate) type Then = Box<dyn FnOnce(&mut Env<'_>, Vec<u32>) -> Outcome>;

/// One queued guest COM call: `this`, slot, arguments after `this`.
pub(crate) struct Call(pub u32, pub u32, pub Vec<u32>);

/// Run guest calls in order, then `then` with every result.
pub(crate) fn chain(
    env: &mut Env<'_>,
    mut calls: VecDeque<Call>,
    mut results: Vec<u32>,
    then: Then,
) -> Outcome {
    let Some(Call(this, slot, args)) = calls.pop_front() else {
        return then(env, results);
    };
    guest_call(env, this, slot, args, move |env, value| {
        results.push(value);
        chain(env, calls, results, then)
    })
}

/// AM_MEDIA_TYPE without its pUnk (always null here).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MediaType {
    pub major: Iid,
    pub sub: Iid,
    pub fixed_size: bool,
    pub temporal: bool,
    pub sample_size: u32,
    pub format_type: Iid,
    pub format: Vec<u8>,
}

pub(crate) const MEDIA_TYPE_SIZE: u32 = 72;

impl MediaType {
    pub fn read(env: &Env<'_>, pointer: u32) -> Result<Self, MemFault> {
        let mut raw = [0u8; MEDIA_TYPE_SIZE as usize];
        env.cpu.read(pointer, &mut raw)?;
        let word = |at: usize| u32::from_le_bytes(raw[at..at + 4].try_into().unwrap());
        let (size, data) = (word(64), word(68));
        let mut format = vec![0; size.min(0x10000) as usize];
        if !format.is_empty() && data != 0 {
            env.cpu.read(data, &mut format)?;
        } else {
            format.clear();
        }
        Ok(Self {
            major: raw[0..16].try_into().unwrap(),
            sub: raw[16..32].try_into().unwrap(),
            fixed_size: word(32) != 0,
            temporal: word(36) != 0,
            sample_size: word(40),
            format_type: raw[44..60].try_into().unwrap(),
            format,
        })
    }

    fn header(&self, format: u32) -> [u8; MEDIA_TYPE_SIZE as usize] {
        let mut raw = [0u8; MEDIA_TYPE_SIZE as usize];
        raw[0..16].copy_from_slice(&self.major);
        raw[16..32].copy_from_slice(&self.sub);
        raw[32..36].copy_from_slice(&u32::from(self.fixed_size).to_le_bytes());
        raw[36..40].copy_from_slice(&u32::from(self.temporal).to_le_bytes());
        raw[40..44].copy_from_slice(&self.sample_size.to_le_bytes());
        raw[44..60].copy_from_slice(&self.format_type);
        raw[64..68].copy_from_slice(&(self.format.len() as u32).to_le_bytes());
        raw[68..72].copy_from_slice(&format.to_le_bytes());
        raw
    }

    /// Fill an AM_MEDIA_TYPE the host passes as an argument. Its format block
    /// is the host's: free it with [`filter::free_type_block`].
    pub fn write(&self, env: &mut Env<'_>, pointer: u32) -> Result<(), u32> {
        if pointer == 0 || !env.cpu.accessible(pointer, MEDIA_TYPE_SIZE, Prot::WRITE) {
            return Err(E_POINTER);
        }
        let format = match self.format.len() as u32 {
            0 => 0,
            length => match adv_os::com::task_alloc(env, length) {
                0 => return Err(E_OUTOFMEMORY),
                format => format,
            },
        };
        if (format != 0 && env.cpu.write(format, &self.format).is_err())
            || env.cpu.write(pointer, &self.header(format)).is_err()
        {
            adv_os::com::task_free(env, format);
            return Err(E_POINTER);
        }
        Ok(())
    }

    /// Fill the application's AM_MEDIA_TYPE, which it clears with
    /// FreeMediaType, and hand `then` the HRESULT.
    pub fn give(
        self,
        env: &mut Env<'_>,
        pointer: u32,
        then: impl FnOnce(&mut Env<'_>, u32) -> Outcome + 'static,
    ) -> Outcome {
        if pointer == 0 || !env.cpu.accessible(pointer, MEDIA_TYPE_SIZE, Prot::WRITE) {
            return then(env, E_POINTER);
        }
        if self.format.is_empty() {
            let written = env.cpu.write(pointer, &self.header(0));
            return then(env, written.map_or(E_POINTER, |()| S_OK));
        }
        task::copy(env, self.format.clone(), move |env, format| {
            if format == 0 {
                return then(env, E_OUTOFMEMORY);
            }
            match env.cpu.write(pointer, &self.header(format)) {
                Ok(()) => then(env, S_OK),
                Err(_) => task::free(env, format, move |env| then(env, E_POINTER)),
            }
        })
    }

    /// A new AM_MEDIA_TYPE, zero on failure, for the application to free with
    /// DeleteMediaType.
    pub fn create(
        self,
        env: &mut Env<'_>,
        then: impl FnOnce(&mut Env<'_>, u32) -> Outcome + 'static,
    ) -> Outcome {
        task::copy(env, vec![0; MEDIA_TYPE_SIZE as usize], move |env, block| {
            if block == 0 {
                return then(env, 0);
            }
            self.give(env, block, move |env, hr| match hr {
                S_OK => then(env, block),
                _ => task::free(env, block, move |env| then(env, 0)),
            })
        })
    }

    /// Give the application a new AM_MEDIA_TYPE through its pointer `output`.
    pub fn hand_over(
        self,
        env: &mut Env<'_>,
        output: u32,
        then: impl FnOnce(&mut Env<'_>, u32) -> Outcome + 'static,
    ) -> Outcome {
        self.create(env, move |env, block| {
            let given = output != 0 && env.cpu.write_u32(output, block).is_ok();
            match (block, given) {
                (0, _) => then(env, E_OUTOFMEMORY),
                (_, true) => then(env, S_OK),
                (_, false) => task::delete_media_type(env, block, move |env| then(env, E_POINTER)),
            }
        })
    }

    pub fn video_rgb(sub: Iid, width: u32, height: u32, frame_100ns: i64) -> Self {
        let bits: u16 = match sub {
            s if s == MEDIASUBTYPE_RGB32 => 32,
            s if s == MEDIASUBTYPE_RGB24 => 24,
            _ => 16,
        };
        Self::video_info(
            sub,
            width,
            height,
            frame_100ns,
            bits,
            if sub == MEDIASUBTYPE_RGB565 { 3 } else { 0 },
        )
    }
    pub fn video_uyvy(width: u32, height: u32, frame_100ns: i64) -> Self {
        Self::video_info(
            MEDIASUBTYPE_UYVY,
            width,
            height,
            frame_100ns,
            16,
            u32::from_le_bytes(*b"UYVY"),
        )
    }
    fn video_info(
        sub: Iid,
        width: u32,
        height: u32,
        frame_100ns: i64,
        bits: u16,
        compression: u32,
    ) -> Self {
        let stride = (width * u32::from(bits) / 8 + 3) & !3;
        let image = stride * height;
        let masks = sub == MEDIASUBTYPE_RGB565;
        let mut format = vec![0u8; 88 + if masks { 12 } else { 0 }];
        // rcSource / rcTarget stay empty: the whole image.
        let bit_rate = (u64::from(image) * 8 * 10_000_000 / frame_100ns.max(1) as u64) as u32;
        format[32..36].copy_from_slice(&bit_rate.to_le_bytes());
        format[40..48].copy_from_slice(&frame_100ns.to_le_bytes());
        let header = &mut format[48..88];
        header[0..4].copy_from_slice(&40u32.to_le_bytes());
        header[4..8].copy_from_slice(&width.to_le_bytes());
        header[8..12].copy_from_slice(&height.to_le_bytes());
        header[12..14].copy_from_slice(&1u16.to_le_bytes());
        header[14..16].copy_from_slice(&bits.to_le_bytes());
        header[16..20].copy_from_slice(&compression.to_le_bytes());
        header[20..24].copy_from_slice(&image.to_le_bytes());
        if masks {
            for (i, mask) in [0xf800u32, 0x07e0, 0x001f].into_iter().enumerate() {
                format[88 + i * 4..92 + i * 4].copy_from_slice(&mask.to_le_bytes());
            }
        }
        Self {
            major: MEDIATYPE_VIDEO,
            sub,
            fixed_size: true,
            temporal: false,
            sample_size: image,
            format_type: FORMAT_VIDEOINFO,
            format,
        }
    }

    pub fn audio_pcm(rate: u32, channels: u16) -> Self {
        let align = channels * 2;
        let mut format = vec![0u8; 18];
        format[0..2].copy_from_slice(&1u16.to_le_bytes());
        format[2..4].copy_from_slice(&channels.to_le_bytes());
        format[4..8].copy_from_slice(&rate.to_le_bytes());
        format[8..12].copy_from_slice(&(rate * u32::from(align)).to_le_bytes());
        format[12..14].copy_from_slice(&align.to_le_bytes());
        format[14..16].copy_from_slice(&16u16.to_le_bytes());
        Self {
            major: MEDIATYPE_AUDIO,
            sub: MEDIASUBTYPE_PCM,
            fixed_size: true,
            temporal: false,
            sample_size: u32::from(align),
            format_type: FORMAT_WAVEFORMATEX,
            format,
        }
    }

    /// A compressed stream as Windows Media and DMO decoders describe it: a
    /// FourCC or wave-format-tag subtype with the codec data after the header.
    pub fn compressed(format: &CodecFormat, bit_rate: u32) -> Self {
        match format {
            CodecFormat::Video {
                fourcc,
                width,
                height,
                bit_count,
                frame_100ns,
                extradata,
            } => {
                let mut block = vec![0u8; 88];
                for (at, value) in [(8, *width), (12, *height), (24, *width), (28, *height)] {
                    block[at..at + 4].copy_from_slice(&value.to_le_bytes());
                }
                block[32..36].copy_from_slice(&bit_rate.to_le_bytes());
                block[40..48].copy_from_slice(&frame_100ns.to_le_bytes());
                let header = &mut block[48..88];
                header[0..4].copy_from_slice(&(40 + extradata.len() as u32).to_le_bytes());
                header[4..8].copy_from_slice(&width.to_le_bytes());
                header[8..12].copy_from_slice(&height.to_le_bytes());
                header[12..14].copy_from_slice(&1u16.to_le_bytes());
                header[14..16].copy_from_slice(&bit_count.to_le_bytes());
                header[16..20].copy_from_slice(&fourcc.to_le_bytes());
                let image = width * height * u32::from(*bit_count) / 8;
                header[20..24].copy_from_slice(&image.to_le_bytes());
                block.extend_from_slice(extradata);
                Self {
                    major: MEDIATYPE_VIDEO,
                    sub: fourcc_type(*fourcc),
                    fixed_size: false,
                    temporal: true,
                    sample_size: 0,
                    format_type: FORMAT_VIDEOINFO,
                    format: block,
                }
            }
            CodecFormat::Audio {
                format_tag,
                rate,
                channels,
                block_align,
                bits,
                bytes_per_second,
                extradata,
            } => {
                let mut block = Vec::with_capacity(18 + extradata.len());
                block.extend_from_slice(&format_tag.to_le_bytes());
                block.extend_from_slice(&channels.to_le_bytes());
                block.extend_from_slice(&rate.to_le_bytes());
                block.extend_from_slice(&bytes_per_second.to_le_bytes());
                block.extend_from_slice(&block_align.to_le_bytes());
                block.extend_from_slice(&bits.to_le_bytes());
                block.extend_from_slice(&(extradata.len() as u16).to_le_bytes());
                block.extend_from_slice(extradata);
                Self {
                    major: MEDIATYPE_AUDIO,
                    sub: fourcc_type(u32::from(*format_tag)),
                    fixed_size: true,
                    temporal: false,
                    sample_size: u32::from(*block_align),
                    format_type: FORMAT_WAVEFORMATEX,
                    format: block,
                }
            }
        }
    }

    /// The decoder input a compressed VIDEOINFOHEADER or WAVEFORMATEX type names.
    pub fn codec_format(&self) -> Option<CodecFormat> {
        let word = |at: usize| -> Option<u32> {
            Some(u32::from_le_bytes(
                self.format.get(at..at + 4)?.try_into().ok()?,
            ))
        };
        let half = |at: usize| -> Option<u16> {
            Some(u16::from_le_bytes(
                self.format.get(at..at + 2)?.try_into().ok()?,
            ))
        };
        if self.major == MEDIATYPE_VIDEO && self.format_type == FORMAT_VIDEOINFO {
            let size = word(48)?;
            let extra = self.format.get(88..48 + (size.max(40) as usize))?.to_vec();
            let height = word(56)?;
            Some(CodecFormat::Video {
                fourcc: word(64)?,
                width: word(52)?,
                height: (height as i32).unsigned_abs(),
                bit_count: half(62)?,
                frame_100ns: u64::from_le_bytes(self.format.get(40..48)?.try_into().ok()?),
                extradata: extra,
            })
        } else if self.major == MEDIATYPE_AUDIO && self.format_type == FORMAT_WAVEFORMATEX {
            let extra = usize::from(half(16)?);
            Some(CodecFormat::Audio {
                format_tag: half(0)?,
                channels: half(2)?,
                rate: word(4)?,
                bytes_per_second: word(8)?,
                block_align: half(12)?,
                bits: half(14)?,
                extradata: self.format.get(18..18 + extra)?.to_vec(),
            })
        } else {
            None
        }
    }

    /// Image geometry of a VIDEOINFOHEADER type: width, signed height, bit depth.
    /// Bits per sample, channels and sample rate of a WAVEFORMATEX.
    pub fn audio_geometry(&self) -> Option<(u16, u16, u32)> {
        let (header, _) = self.format.split_at_checked(16)?;
        let half = |at: usize| u16::from_le_bytes([header[at], header[at + 1]]);
        Some((
            half(14),
            half(2),
            u32::from_le_bytes(header[4..8].try_into().unwrap()),
        ))
    }

    pub fn video_geometry(&self) -> Option<(u32, i32, u16)> {
        if self.format_type != FORMAT_VIDEOINFO || self.format.len() < 88 {
            return None;
        }
        let h = &self.format[48..88];
        Some((
            u32::from_le_bytes(h[4..8].try_into().unwrap()),
            i32::from_le_bytes(h[8..12].try_into().unwrap()),
            u16::from_le_bytes(h[14..16].try_into().unwrap()),
        ))
    }
}

#[cfg(test)]
pub(crate) mod tests;

/// Continue a front operation across guest calls and machine waits.
pub(crate) fn after(env: &mut Env<'_>, outcome: Outcome, finish: Then) -> Outcome {
    match outcome {
        Outcome::Return(hr) => finish(env, vec![hr]),
        Outcome::Call {
            target,
            args,
            then,
            stack,
            unwindable,
        } => Outcome::Call {
            target,
            args,
            then: Box::new(move |env, resume| {
                let outcome = then(env, resume);
                after(env, outcome, finish)
            }),
            stack,
            unwindable,
        },
        Outcome::Block {
            wait,
            then,
            allow_time_skip,
        } => Outcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, resume| {
                let outcome = then(env, resume);
                after(env, outcome, finish)
            }),
        },
        Outcome::Defer { then } => Outcome::defer(move |env| {
            let outcome = then(env);
            after(env, outcome, finish)
        }),
        other => other,
    }
}
