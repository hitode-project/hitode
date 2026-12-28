use adv_cpu::backend::{Guest, GuestExt};
use adv_device::surface::VideoLayer;
#[cfg(any(not(feature = "gpu"), feature = "media"))]
use adv_machine::Resume;

use super::*;
use crate::dshow::tests::{DATA, activate, machine, method};

fn query_raw(m: &mut adv_machine::Machine<adv_cpu::JitCpu>, iface: u32, iid: Iid) -> (u32, u32) {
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

/// Where [`write_media_type`] puts the type, with its format block after it.
const MEDIA_TYPE: u32 = DATA + 256;

fn write_media_type(m: &mut adv_machine::Machine<adv_cpu::JitCpu>, mt: &MediaType) {
    let format = DATA + 512;
    m.cpu.write(format, &mt.format).unwrap();
    let mut raw = [0u8; MEDIA_TYPE_SIZE as usize];
    raw[0..16].copy_from_slice(&mt.major);
    raw[16..32].copy_from_slice(&mt.sub);
    raw[32..36].copy_from_slice(&1u32.to_le_bytes());
    raw[40..44].copy_from_slice(&mt.sample_size.to_le_bytes());
    raw[44..60].copy_from_slice(&mt.format_type);
    raw[64..68].copy_from_slice(&(mt.format.len() as u32).to_le_bytes());
    raw[68..72].copy_from_slice(&format.to_le_bytes());
    m.cpu.write(MEDIA_TYPE, &raw).unwrap();
}

#[cfg(any(not(feature = "gpu"), feature = "media"))]
fn read_i64_at(m: &adv_machine::Machine<adv_cpu::JitCpu>, addr: u32) -> i64 {
    let mut raw = [0u8; 8];
    m.cpu.read(addr, &mut raw).unwrap();
    i64::from_le_bytes(raw)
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
    write_media_type(m, &mt);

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
    for (i, word) in [input_pin, guest_pin, MEDIA_TYPE].into_iter().enumerate() {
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
    query(&mut m, evr, IID_IMFVIDEORENDERER);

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
    // The number is chosen once.
    for (streams, hr) in [
        (3, S_OK),
        (1, VFW_E_WRONG_STATE),
        (4, VFW_E_WRONG_STATE),
        (0, VFW_E_WRONG_STATE),
        (17, E_INVALIDARG),
    ] {
        assert_eq!(
            method(
                &mut m,
                "IEVRFilterConfigEx::SetNumberOfStreams",
                &[cfg, streams]
            ),
            hr
        );
    }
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
            &[mixer, 1, 2]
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
    assert_eq!(m.cpu.read_u32(DATA).unwrap(), 2);
    // The reference stream stays at the bottom, and no order exceeds the streams.
    for (stream, order, hr) in [
        (0, 0, S_OK),
        (0, 1, MF_E_INVALIDREQUEST),
        (1, 0, MF_E_INVALIDREQUEST),
        (1, 7, E_INVALIDARG),
        (9, 1, MF_E_INVALIDREQUEST),
    ] {
        assert_eq!(
            method(
                &mut m,
                "IMFVideoMixerControl2::SetStreamZOrder",
                &[mixer, stream, order]
            ),
            hr
        );
    }
    assert_eq!(
        method(
            &mut m,
            "IMFVideoMixerControl2::GetStreamZOrder",
            &[mixer, 9, DATA]
        ),
        MF_E_INVALIDSTREAMNUMBER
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

    // A service interface leads back to its services only.
    assert_eq!(
        query_raw(&mut m, display, IID_IBASEFILTER),
        (E_NOINTERFACE, 0)
    );
    query(&mut m, display, IID_IMFGETSERVICE);

    // The window comes first, and stays once set.
    write_rc(&mut m, DATA, [0, 0, 100, 100]);
    let place = "IMFVideoDisplayControl::SetVideoPosition";
    assert_eq!(method(&mut m, place, &[display, 0, DATA]), E_POINTER);
    let set_window = "IMFVideoDisplayControl::SetVideoWindow";
    assert_eq!(method(&mut m, set_window, &[display, 0]), E_INVALIDARG);
    assert_eq!(method(&mut m, set_window, &[display, 0x200]), S_OK);
    write_rc(&mut m, DATA, [50, 50, 5, 5]);
    assert_eq!(method(&mut m, place, &[display, 0, DATA]), E_INVALIDARG);

    for fullscreen in [1, 0] {
        assert_eq!(
            method(
                &mut m,
                "IMFVideoDisplayControl::SetFullscreen",
                &[display, fullscreen]
            ),
            S_OK
        );
        assert_eq!(
            method(
                &mut m,
                "IMFVideoDisplayControl::GetFullscreen",
                &[display, DATA]
            ),
            S_OK
        );
        assert_eq!(m.cpu.read_u32(DATA).unwrap(), fullscreen);
    }
}

#[cfg(any(not(feature = "gpu"), feature = "media"))]
// spec: MEDIA-VIDEO-16
// spec: MEDIA-VIDEO-17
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
    // Nothing is placed before SetVideoPosition.
    assert_eq!(
        method(
            &mut m,
            "IMFVideoDisplayControl::GetVideoPosition",
            &[display, DATA + 64, DATA + 80],
        ),
        S_OK
    );
    assert_eq!(read_norm(&m, DATA + 64), [0.0, 0.0, 1.0, 1.0]);
    assert_eq!(read_rc(&m, DATA + 80), [0, 0, 0, 0]);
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

    // The proportions are in lowest terms.
    assert_eq!(
        method(
            &mut m,
            "IMFVideoDisplayControl::GetNativeVideoSize",
            &[display, 0, DATA]
        ),
        S_OK
    );
    assert_eq!(m.cpu.read_u32(DATA).unwrap(), 2);
    assert_eq!(m.cpu.read_u32(DATA + 4).unwrap(), 1);

    // Source crop [0.25, 0, 0.75, 1] of 4x2 => rect (1,0,2,2), square 2x2 inside 400x400.
    assert_eq!(method(&mut m, "IMediaControl::Pause", &[control]), S_FALSE);
    let frame = [
        0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255, 255, 255, 255, 255, 10, 20, 30, 255, 40,
        50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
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
    // The border color is stored but not painted.
    assert_eq!(layer.background.unwrap().1, [0, 0, 0, 255]);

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

    // GetCurrentImage returns BITMAPINFOHEADER separately from CoTaskMemAlloc
    // pixel bytes: the picture as presented, letterbox included.
    let bih = DATA + 300;
    let dib_out = DATA + 360;
    let size_out = DATA + 364;
    let ts_out = DATA + 368;
    let capture = |m: &mut adv_machine::Machine<adv_cpu::JitCpu>| {
        m.cpu.write(bih, &[0u8; 40]).unwrap();
        m.cpu.write_u32(bih, 40).unwrap();
        method(
            m,
            "IMFVideoDisplayControl::GetCurrentImage",
            &[display, bih, dib_out, size_out, ts_out],
        )
    };
    let set_aspect = "IMFVideoDisplayControl::SetAspectRatioMode";
    for (mode, corner) in [(0, [255, 0, 0]), (3, [0, 0, 0])] {
        assert_eq!(method(&mut m, set_aspect, &[display, mode]), S_OK);
        assert_eq!(capture(&mut m), S_OK);
        assert_eq!(m.cpu.read_u32(bih + 4).unwrap(), 400);
        assert_eq!(m.cpu.read_u32(bih + 8).unwrap(), 400);
        assert_eq!(m.cpu.read_u32(size_out).unwrap(), 400 * 400 * 4);
        // The first stored row is the bottom one.
        let pixels = m.cpu.read_u32(dib_out).unwrap();
        let mut bottom = [0u8; 400 * 4];
        m.cpu.read(pixels, &mut bottom).unwrap();
        assert_eq!(bottom[250 * 4..][..3], corner, "aspect mode {mode}");
        assert_eq!(read_i64_at(&m, ts_out), 0);
    }

    // Fullscreen covers the owner's canvas instead of its client area.
    let set_fullscreen = "IMFVideoDisplayControl::SetFullscreen";
    for (fullscreen, area) in [(1, (0, 0, 1024, 768)), (0, (10, 20, 400, 400))] {
        assert_eq!(method(&mut m, set_fullscreen, &[display, fullscreen]), S_OK);
        let clip = m
            .ext
            .get::<Vec<Option<VideoLayer>>>()
            .last()
            .unwrap()
            .as_ref()
            .unwrap()
            .clip;
        assert_eq!((clip.x, clip.y, clip.w, clip.h), area);
        assert_eq!(capture(&mut m), S_OK);
        let size = [4, 8].map(|at| m.cpu.read_u32(bih + at).unwrap());
        assert_eq!(size, [area.2, area.3]);
    }

    let statistics = query(&mut m, evr, vmr::IID_IQUALPROP);
    assert_eq!(
        method(&mut m, "IQualProp::FramesDrawn", &[statistics, DATA]),
        S_OK
    );
    assert_eq!(m.cpu.read_u32(DATA).unwrap(), 1);

    // A stopped renderer keeps no image.
    assert_eq!(method(&mut m, "IMediaControl::Stop", &[control]), S_OK);
    assert_eq!(capture(&mut m), MF_E_INVALIDREQUEST);
    assert_eq!(method(&mut m, "IMediaControl::Pause", &[control]), S_FALSE);
    assert_eq!(capture(&mut m), MF_E_INVALIDREQUEST);
}

// spec: MEDIA-VIDEO-17
#[test]
fn an_extreme_shape_is_letterboxed_exactly() {
    let area = Rect {
        left: 0,
        top: 0,
        width: 100_000_000,
        height: 1000,
    };
    let info = VideoInfo {
        codec: String::new(),
        width: 1920,
        height: 1080,
        frame_rate: (30, 1),
    };
    let display = Display::new(0);
    let (_, shown) = display.place(&info, (65535, 65534), area);
    assert_eq!((shown.width, shown.height), (1000, 1000));
    assert_eq!(shown.left, 49_999_500);
}

// spec: MEDIA-VIDEO-16
#[test]
fn services_outlive_the_filter_and_hold_none_of_it() {
    let mut m = test_machine();
    let evr = activate(&mut m, CLSID_ENHANCED_VIDEO_RENDERER, IID_IBASEFILTER);
    let service = query(&mut m, evr, IID_IMFGETSERVICE);
    let get = |m: &mut _, provider, service, iid| get_service_raw(m, provider, service, iid);
    let render = MR_VIDEO_RENDER_SERVICE;
    let (hr, display) = get(&mut m, service, render, IID_IMFVIDEODISPLAYCONTROL);
    assert_eq!(hr, S_OK);
    let mixing = MR_VIDEO_MIXER_SERVICE;
    let (hr, mixer) = get(&mut m, service, mixing, IID_IMFVIDEOMIXERCONTROL);
    assert_eq!(hr, S_OK);

    // Each has its own identity, and a display provides itself alone.
    let unknown = adv_os::com::IUNKNOWN;
    let identities = [evr, display, mixer].map(|object| query(&mut m, object, unknown));
    assert_ne!(identities[0], identities[1]);
    assert_ne!(identities[1], identities[2]);
    let own = query(&mut m, display, IID_IMFGETSERVICE);
    let again = get(&mut m, own, render, IID_IMFVIDEODISPLAYCONTROL);
    assert_eq!(again, (S_OK, display));
    let (hr, _) = get(&mut m, own, mixing, IID_IMFVIDEOMIXERCONTROL);
    assert_eq!(hr, MF_E_UNSUPPORTED_SERVICE);
    let refused = query_raw(&mut m, mixer, IID_IMFGETSERVICE);
    assert_eq!(refused, (E_NOINTERFACE, 0));

    let set_window = "IMFVideoDisplayControl::SetVideoWindow";
    assert_eq!(method(&mut m, set_window, &[display, 0x200]), S_OK);
    // The filter, its service interface and its IUnknown are all it counts.
    for left in [2, 1, 0] {
        assert_eq!(method(&mut m, "IBaseFilter::Release", &[evr]), left);
    }
    assert!(m.ext.get::<State>().filters.is_empty());
    let get_window = "IMFVideoDisplayControl::GetVideoWindow";
    assert_eq!(method(&mut m, get_window, &[display, DATA]), S_OK);
    assert_eq!(m.cpu.read_u32(DATA).unwrap(), 0x200);
    assert_eq!(
        method(&mut m, "IMFVideoDisplayControl::RepaintVideo", &[display]),
        S_OK
    );
    let mut release = |object| while method(&mut m, "IBaseFilter::Release", &[object]) != 0 {};
    release(display);
    release(mixer);
    assert!(payload(&crate::dshow::tests::env(&mut m), display).is_none());
}

// spec: MEDIA-VIDEO-16
#[test]
fn an_unused_stream_expects_no_completion() {
    let mut m = test_machine();
    let evr = activate(&mut m, CLSID_ENHANCED_VIDEO_RENDERER, IID_IBASEFILTER);
    let decoder = activate(&mut m, CLSID_MPEG_VIDEO_CODEC, IID_IBASEFILTER);
    let graph = activate(&mut m, CLSID_FILTERGRAPH, IID_IFILTERGRAPH2);
    let config = query(&mut m, evr, IID_IEVRFILTERCONFIG);
    let set_streams = "IEVRFilterConfigEx::SetNumberOfStreams";
    assert_eq!(method(&mut m, set_streams, &[config, 2]), S_OK);
    let add = "IFilterGraph2::AddFilter";
    assert_eq!(method(&mut m, add, &[graph, evr, 0]), S_OK);
    let id = m.ext.get::<State>().filters[&evr].graph;
    let output = m.ext.get::<State>().filters[&decoder].pins[1];
    // With nothing connected, the renderer itself reports the end.
    for (peer, count) in [(0, 1), (output, 0), (DATA + 512, 1)] {
        let state = m.ext.get_mut::<State>();
        let input = state.filters[&evr].pins[0];
        state.pins.get_mut(&input).unwrap().peer = peer;
        let env = crate::dshow::tests::env(&mut m);
        assert_eq!(vmr::renderers(&env, id), count);
    }
}

// spec: MEDIA-VIDEO-19
#[test]
fn only_the_reference_stream_accepts_a_type() {
    let mut m = test_machine();
    let evr = activate(&mut m, CLSID_ENHANCED_VIDEO_RENDERER, IID_IBASEFILTER);
    let config = query(&mut m, evr, IID_IEVRFILTERCONFIG);
    let set_streams = "IEVRFilterConfigEx::SetNumberOfStreams";
    assert_eq!(method(&mut m, set_streams, &[config, 2]), S_OK);
    let mt = MediaType::video_rgb(MEDIASUBTYPE_RGB32, 4, 2, 333_333);
    write_media_type(&mut m, &mt);
    for (name, hr) in [("EVR Input0", S_OK), ("EVR Input1", S_FALSE)] {
        let pin = find_pin(&mut m, evr, name);
        assert_eq!(
            method(&mut m, "IPin::QueryAccept", &[pin, MEDIA_TYPE]),
            hr,
            "{name}"
        );
    }
}
