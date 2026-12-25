use adv_cpu::JitCpu;
use adv_cpu::backend::Guest;
use adv_device::media::{Packet, PacketStream};
use adv_machine::Machine;

use super::*;
use crate::dshow::tests::{DATA, STACK, env, handle, machine};

const AUDIO: u16 = 1;
const VIDEO: u16 = 2;
const MS: u64 = 10_000;

fn call(m: &mut Machine<JitCpu>, name: &str, args: &[u32]) -> u32 {
    handle(m, "wmvcore.dll", name, args)
}

fn packets(times_ms: &[u64], key: impl Fn(usize) -> bool, tag: u8) -> Vec<Packet> {
    times_ms
        .iter()
        .enumerate()
        .map(|(i, &time)| Packet {
            time_100ns: time * MS,
            duration_100ns: 100 * MS,
            key: key(i),
            data: vec![tag, i as u8, 0x5a].into(),
        })
        .collect()
}

/// Audio blocks every 250 ms and video frames every 400 ms, keyed every other frame.
fn media() -> Demuxed {
    Demuxed {
        container: "asf".to_owned(),
        duration_100ns: 1_600 * MS,
        streams: vec![
            PacketStream {
                number: AUDIO,
                format: CodecFormat::Audio {
                    format_tag: 0x161,
                    channels: 2,
                    rate: 44_100,
                    bytes_per_second: 16_000,
                    block_align: 2_973,
                    bits: 16,
                    extradata: vec![0; 10],
                },
                bit_rate: 128_000,
                max_packet: 3,
                packets: packets(&[0, 250, 500, 750, 1_000], |_| true, 0xa0),
            },
            PacketStream {
                number: VIDEO,
                format: CodecFormat::Video {
                    fourcc: u32::from_le_bytes(*b"WMV3"),
                    width: 640,
                    height: 480,
                    bit_count: 24,
                    frame_100ns: 400 * MS,
                    extradata: vec![0x4f, 0xd1, 0x1a, 0x01],
                },
                bit_rate: 1_000_000,
                max_packet: 3,
                packets: packets(&[0, 400, 800, 1_200], |i| i % 2 == 0, 0xb0),
            },
        ],
    }
}

fn reader_with(m: &mut Machine<JitCpu>, media: Option<Demuxed>) -> u32 {
    reader_mode(m, media, false)
}

fn reader_mode(m: &mut Machine<JitCpu>, media: Option<Demuxed>, can_decode: bool) -> u32 {
    let mut env = env(m);
    let scratch = dshow::alloc(&mut env, 8).unwrap();
    let mut reader = Reader {
        scratch,
        ..Reader::default()
    };
    if let Some(media) = media {
        reader.open(media, can_decode);
    }
    create(
        &mut env,
        &[
            Face::SyncReader,
            Face::Profile,
            Face::HeaderInfo,
            Face::ReaderAux,
        ],
        Obj::Reader(Box::new(reader)),
    )
    .unwrap()
}

#[derive(Debug, PartialEq)]
struct Sample {
    time_ms: u64,
    flags: u32,
    output: u32,
    number: u16,
    data: Vec<u8>,
}

fn next(m: &mut Machine<JitCpu>, reader: u32, number: u16) -> Result<Sample, u32> {
    let hr = call(
        m,
        "IWMSyncReader2::GetNextSample",
        &[
            reader,
            u32::from(number),
            DATA,
            DATA + 8,
            DATA + 16,
            DATA + 24,
            DATA + 28,
            DATA + 32,
        ],
    );
    if hr != S_OK {
        return Err(hr);
    }
    let buffer = m.cpu.read_u32(DATA).unwrap();
    assert_eq!(
        call(
            m,
            "INSSBuffer::GetBufferAndLength",
            &[buffer, DATA + 40, DATA + 44]
        ),
        S_OK
    );
    let mut data = vec![0; m.cpu.read_u32(DATA + 44).unwrap() as usize];
    m.cpu
        .read(m.cpu.read_u32(DATA + 40).unwrap(), &mut data)
        .unwrap();
    assert_eq!(call(m, "INSSBuffer::Release", &[buffer]), 0);
    let mut time = [0; 8];
    m.cpu.read(DATA + 8, &mut time).unwrap();
    Ok(Sample {
        time_ms: u64::from_le_bytes(time) / MS,
        flags: m.cpu.read_u32(DATA + 24).unwrap(),
        output: m.cpu.read_u32(DATA + 28).unwrap(),
        number: m.cpu.read_u16(DATA + 32).unwrap(),
        data,
    })
}

fn read_compressed(m: &mut Machine<JitCpu>, reader: u32) {
    for number in [AUDIO, VIDEO] {
        assert_eq!(
            call(
                m,
                "IWMSyncReader2::SetReadStreamSamples",
                &[reader, u32::from(number), 1]
            ),
            S_OK
        );
    }
}

fn set_range(m: &mut Machine<JitCpu>, reader: u32, start_ms: u64, duration_ms: u64) {
    let (start, duration) = (start_ms * MS, duration_ms * MS);
    assert_eq!(
        call(
            m,
            "IWMSyncReader2::SetRange",
            &[
                reader,
                start as u32,
                (start >> 32) as u32,
                duration as u32,
                (duration >> 32) as u32
            ]
        ),
        S_OK
    );
}

#[test]
fn unopened_reader_refuses_stream_requests() {
    let mut m = machine();
    let reader = reader_with(&mut m, None);
    assert_eq!(next(&mut m, reader, 0), Err(NS_E_INVALID_REQUEST));
    assert_eq!(
        call(&mut m, "IWMProfile::GetStreamCount", &[reader, DATA + 48]),
        NS_E_INVALID_REQUEST
    );
    assert_eq!(
        call(&mut m, "IWMSyncReader2::Close", &[reader]),
        NS_E_INVALID_REQUEST
    );
}

#[test]
// spec: MEDIA-WMV-1
fn stream_samples_arrive_in_time_order_with_clean_point_flags() {
    let mut m = machine();
    let reader = reader_with(&mut m, Some(media()));
    // Decompressed outputs are refused rather than delivered as compressed data.
    assert_eq!(next(&mut m, reader, 0), Err(E_NOTIMPL));
    read_compressed(&mut m, reader);
    let mut order = Vec::new();
    loop {
        match next(&mut m, reader, 0) {
            Ok(sample) => {
                if sample.number == VIDEO {
                    assert_eq!(m.cpu.read_u32(DATA + 16).unwrap(), 10_000);
                }
                let index = usize::from(sample.number - 1);
                assert_eq!(sample.output, index as u32);
                assert_eq!(sample.data[0], [0xa0, 0xb0][index]);
                order.push((sample.number, sample.time_ms, sample.flags));
            }
            Err(hr) => {
                assert_eq!(hr, NS_E_NO_MORE_SAMPLES);
                break;
            }
        }
    }
    let (clean, start) = (WM_SF_CLEANPOINT, WM_SF_CLEANPOINT | WM_SF_DISCONTINUITY);
    assert_eq!(
        order,
        [
            (AUDIO, 0, start),
            (VIDEO, 0, start),
            (AUDIO, 250, clean),
            (VIDEO, 400, 0),
            (AUDIO, 500, clean),
            (AUDIO, 750, clean),
            (VIDEO, 800, clean),
            (AUDIO, 1_000, clean),
            (VIDEO, 1_200, 0),
        ]
    );
}

#[test]
fn ranges_restart_at_clean_points_and_deselected_streams_stay_silent() {
    let mut m = machine();
    let reader = reader_with(&mut m, Some(media()));
    read_compressed(&mut m, reader);
    m.cpu.write(DATA + 48, &u16::to_le_bytes(AUDIO)).unwrap();
    m.cpu.write_u32(DATA + 52, 0).unwrap();
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::SetStreamsSelected",
            &[reader, 1, DATA + 48, DATA + 52]
        ),
        S_OK
    );
    assert_eq!(
        next(&mut m, reader, AUDIO),
        Err(NS_E_INVALID_REQUEST),
        "a deselected stream has no samples"
    );
    assert_eq!(next(&mut m, reader, 0).unwrap().time_ms, 0);

    // 1000 ms falls on a delta frame: delivery restarts at the clean point before it.
    set_range(&mut m, reader, 1_000, 0);
    let first = next(&mut m, reader, VIDEO).unwrap();
    assert_eq!(
        (first.time_ms, first.flags),
        (800, WM_SF_CLEANPOINT | WM_SF_DISCONTINUITY)
    );
    assert_eq!(next(&mut m, reader, VIDEO).unwrap().time_ms, 1_200);
    assert_eq!(next(&mut m, reader, VIDEO), Err(NS_E_NO_MORE_SAMPLES));

    // A bounded range ends before the first sample at or past its end.
    set_range(&mut m, reader, 0, 500);
    let times: Vec<u64> = std::iter::from_fn(|| next(&mut m, reader, 0).ok())
        .map(|s| s.time_ms)
        .collect();
    assert_eq!(times, [0, 400]);
}

fn attribute_of(m: &mut Machine<JitCpu>, reader: u32, name: &str, capacity: u16) -> u32 {
    let wide: Vec<u8> = name
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    m.cpu.write(DATA + 64, &wide).unwrap();
    m.cpu.write(DATA + 48, &u16::to_le_bytes(0)).unwrap();
    m.cpu
        .write(DATA + 216, &u16::to_le_bytes(capacity))
        .unwrap();
    call(
        m,
        "IWMHeaderInfo::GetAttributeByName",
        &[
            reader,
            DATA + 48,
            DATA + 64,
            DATA + 200,
            DATA + 208,
            DATA + 216,
        ],
    )
}

#[test]
fn header_and_profile_describe_the_opened_streams() {
    let mut m = machine();
    let reader = reader_with(&mut m, Some(media()));
    m.cpu.write(DATA + 128, &IID_IWMHEADERINFO).unwrap();
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::QueryInterface",
            &[reader, DATA + 128, DATA + 120]
        ),
        S_OK
    );
    let header = m.cpu.read_u32(DATA + 120).unwrap();

    assert_eq!(attribute_of(&mut m, header, "Duration", 8), S_OK);
    assert_eq!(m.cpu.read_u32(DATA + 200).unwrap(), WMT_TYPE_QWORD);
    let mut value = [0; 8];
    m.cpu.read(DATA + 208, &mut value).unwrap();
    assert_eq!(u64::from_le_bytes(value), 1_600 * MS);
    assert_eq!(
        attribute_of(&mut m, header, "Duration", 4),
        ASF_E_BUFFERTOOSMALL
    );
    assert_eq!(m.cpu.read_u16(DATA + 216).unwrap(), 8);
    for (name, expected) in [("WM/VideoWidth", 640), ("WM/VideoHeight", 480)] {
        assert_eq!(attribute_of(&mut m, header, name, 4), S_OK, "{name}");
        assert_eq!(m.cpu.read_u32(DATA + 200).unwrap(), WMT_TYPE_DWORD);
        assert_eq!(m.cpu.read_u32(DATA + 208).unwrap(), expected, "{name}");
    }
    assert_eq!(
        attribute_of(&mut m, header, "WM/VideoFrameRate", 4),
        ASF_E_NOTFOUND
    );
    assert_eq!(attribute_of(&mut m, header, "NumberOfFrames", 8), S_OK);
    assert_eq!(m.cpu.read_u32(DATA + 208).unwrap(), 4);
    assert_eq!(attribute_of(&mut m, header, "Title", 64), ASF_E_NOTFOUND);
    assert_eq!(call(&mut m, "IWMHeaderInfo::Release", &[header]), 1);

    assert_eq!(
        call(&mut m, "IWMProfile::GetStreamCount", &[reader, DATA + 48]),
        S_OK
    );
    assert_eq!(m.cpu.read_u32(DATA + 48).unwrap(), 2);
    assert_eq!(
        call(
            &mut m,
            "IWMProfile::GetStreamByNumber",
            &[reader, u32::from(VIDEO), DATA + 48]
        ),
        S_OK
    );
    let config = m.cpu.read_u32(DATA + 48).unwrap();
    assert_eq!(
        call(&mut m, "IWMStreamConfig::GetBitrate", &[config, DATA + 52]),
        S_OK
    );
    assert_eq!(m.cpu.read_u32(DATA + 52).unwrap(), 1_000_000);
    m.cpu.write(DATA + 128, &IID_IWMMEDIAPROPS).unwrap();
    assert_eq!(
        call(
            &mut m,
            "IWMStreamConfig::QueryInterface",
            &[config, DATA + 128, DATA + 120]
        ),
        S_OK
    );
    let props = m.cpu.read_u32(DATA + 120).unwrap();
    assert_eq!(
        call(
            &mut m,
            "IWMMediaProps::GetMediaType",
            &[props, 0, DATA + 56]
        ),
        S_OK
    );
    let size = m.cpu.read_u32(DATA + 56).unwrap();
    let block = 0x700000;
    m.cpu.map(block, 4096, Prot::RW).unwrap();
    assert_eq!(
        call(
            &mut m,
            "IWMMediaProps::GetMediaType",
            &[props, block, DATA + 56]
        ),
        S_OK
    );
    let format = m.cpu.read_u32(block + 68).unwrap();
    assert_eq!(m.cpu.read_u32(block + 64).unwrap() + MEDIA_TYPE_SIZE, size);
    // VIDEOINFOHEADER.bmiHeader.biCompression
    assert_eq!(
        m.cpu.read_u32(format + 64).unwrap(),
        u32::from_le_bytes(*b"WMV3")
    );
    assert_eq!(
        call(
            &mut m,
            "IWMMediaProps::GetMediaType",
            &[props, block, DATA + 60]
        ),
        ASF_E_BUFFERTOOSMALL
    );
    assert_eq!(
        call(
            &mut m,
            "IWMProfile::GetStreamByNumber",
            &[reader, 9, DATA + 48]
        ),
        NS_E_NO_STREAM
    );
}

#[test]
fn native_reader_avoids_decoding_streams_read_as_compressed_samples() {
    let mut m = machine();
    // Synthetic compressed packets carry arbitrary bytes; opening a native-capable
    // reader must leave decoders unopened so compressed stream reading succeeds.
    let reader = reader_mode(&mut m, Some(media()), true);
    {
        let mut e = env(&mut m);
        let state = super::reader(&mut e, reader).unwrap();
        assert!(state.streams.iter().all(|s| s.decoded.is_none()));
    }
    read_compressed(&mut m, reader);
    let first = next(&mut m, reader, VIDEO).unwrap();
    assert_eq!((first.time_ms, first.data), (0, vec![0xb0, 0, 0x5a]));
    let mut e = env(&mut m);
    let state = super::reader(&mut e, reader).unwrap();
    assert!(state.streams.iter().all(|s| s.decoded.is_none()));
}

#[cfg(feature = "media")]
#[test]
fn native_reader_decodes_uncompressed_streams_on_demand_and_drops_on_mode_switch() {
    use adv_cpu::backend::Reg;
    use adv_machine::Resume;

    fn call_blocking(m: &mut Machine<JitCpu>, name: &str, args: &[u32]) -> u32 {
        m.resolve_import("wmvcore.dll", name).unwrap();
        let thunk = m
            .sys
            .thunks
            .iter()
            .find(|(_, t)| t.module == "wmvcore.dll" && t.name == name)
            .unwrap()
            .0;
        let handler = m.sys.thunks.get(thunk).f.handler;
        m.cpu.set_reg(Reg::Esp, crate::dshow::tests::STACK);
        for (i, &arg) in args.iter().enumerate() {
            m.cpu
                .write_u32(crate::dshow::tests::STACK + 4 + i as u32 * 4, arg)
                .unwrap();
        }
        let mut outcome = handler(&mut Env {
            context: m.sys.current,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk,
        });
        loop {
            match outcome {
                Outcome::Return(hr) => return hr,
                Outcome::Block { then, .. } => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    outcome = then(
                        &mut Env {
                            context: m.sys.current,
                            cpu: &mut m.cpu,
                            sys: &mut m.sys,
                            ext: &mut m.ext,
                            thunk,
                        },
                        Resume::Woke(adv_machine::WakeReason::Timeout),
                    );
                }
                _ => panic!("unexpected outcome"),
            }
        }
    }

    let pcm = Demuxed {
        container: "asf".to_owned(),
        duration_100ns: 400 * MS,
        streams: vec![PacketStream {
            number: AUDIO,
            format: CodecFormat::Audio {
                format_tag: 1,
                channels: 1,
                rate: 8_000,
                bytes_per_second: 16_000,
                block_align: 2,
                bits: 16,
                extradata: Vec::new(),
            },
            bit_rate: 128_000,
            max_packet: 16,
            packets: vec![
                Packet {
                    time_100ns: 0,
                    duration_100ns: MS,
                    key: true,
                    data: vec![0x00, 0x10, 0x00, 0x20].into(),
                },
                Packet {
                    time_100ns: 100 * MS,
                    duration_100ns: MS,
                    key: true,
                    data: vec![0x00, 0x30, 0x00, 0x40].into(),
                },
            ],
        }],
    };
    let mut m = machine();
    let reader = reader_mode(&mut m, Some(pcm), true);
    let hr = call_blocking(
        &mut m,
        "IWMSyncReader2::GetNextSample",
        &[
            reader,
            u32::from(AUDIO),
            DATA,
            DATA + 8,
            DATA + 16,
            DATA + 24,
            DATA + 28,
            DATA + 32,
        ],
    );
    assert_eq!(hr, S_OK);
    let buffer = m.cpu.read_u32(DATA).unwrap();
    assert_eq!(call(&mut m, "INSSBuffer::Release", &[buffer]), 0);
    {
        let mut e = env(&mut m);
        assert!(
            super::reader(&mut e, reader).unwrap().streams[0]
                .decoded
                .is_some()
        );
    }
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::SetReadStreamSamples",
            &[reader, u32::from(AUDIO), 1]
        ),
        S_OK
    );
    let mut e = env(&mut m);
    assert!(
        super::reader(&mut e, reader).unwrap().streams[0]
            .decoded
            .is_none()
    );
    let samples = m.ext.get::<NativeSamples>();
    assert_eq!(samples.next_sample_calls, 1);
    assert!(
        samples
            .reader_events
            .iter()
            .any(|event| event[1..] == [ReaderEvent::CompressedMode as u64, u64::from(AUDIO), 1])
    );
}

#[test]
// spec: MEDIA-WMV-3
fn enumerated_rgb32_can_be_selected_for_video() {
    let mut m = machine();
    let reader = reader_with(&mut m, Some(media()));
    for (output, count) in [(0, 1), (1, 2)] {
        assert_eq!(
            call(
                &mut m,
                "IWMSyncReader2::GetOutputFormatCount",
                &[reader, output, DATA]
            ),
            S_OK
        );
        assert_eq!(m.cpu.read_u32(DATA).unwrap(), count);
        assert_eq!(
            call(
                &mut m,
                "IWMSyncReader2::GetOutputFormat",
                &[reader, output, count, DATA]
            ),
            NS_E_INVALID_OUTPUT_FORMAT
        );
    }
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::GetOutputFormat",
            &[reader, 1, 1, DATA]
        ),
        S_OK
    );
    let props = m.cpu.read_u32(DATA).unwrap();
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::SetOutputProps",
            &[reader, 1, props]
        ),
        S_OK
    );
    assert_eq!(call(&mut m, "IWMOutputMediaProps::Release", &[props]), 0);
    assert_eq!(
        call(&mut m, "IWMSyncReader2::GetOutputProps", &[reader, 1, DATA]),
        S_OK
    );
    let selected = m.cpu.read_u32(DATA).unwrap();
    m.cpu.write_u32(DATA + 4, MEDIA_TYPE_SIZE + 88).unwrap();
    assert_eq!(
        call(
            &mut m,
            "IWMOutputMediaProps::GetMediaType",
            &[selected, DATA + 128, DATA + 4]
        ),
        S_OK
    );
    let mt = MediaType::read(&env(&mut m), DATA + 128).unwrap();
    assert_eq!(mt.sub, dshow::MEDIASUBTYPE_RGB32);
    assert_eq!(mt.video_geometry(), Some((640, 480, 32)));
    assert_eq!(mt.sample_size, 640 * 480 * 4);
    assert_eq!(call(&mut m, "IWMOutputMediaProps::Release", &[selected]), 0);
}

#[test]
// spec: MEDIA-WMV-3
fn output_properties_are_independent_snapshots_in_audio_first_order() {
    let mut m = machine();
    let mut input = media();
    input.streams.reverse();
    let reader = reader_with(&mut m, Some(input));
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::GetOutputNumberForStream",
            &[reader, u32::from(VIDEO), DATA]
        ),
        S_OK
    );
    assert_eq!(m.cpu.read_u32(DATA).unwrap(), 1);
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::GetOutputFormat",
            &[reader, 1, 0, DATA]
        ),
        S_OK
    );
    let format = m.cpu.read_u32(DATA).unwrap();
    let format_event = m
        .ext
        .get::<NativeSamples>()
        .reader_events
        .iter()
        .find(|event| event[1] == ReaderEvent::OutputFormat as u64)
        .copied()
        .unwrap();
    assert_eq!(format_event[2], u64::from(VIDEO));
    assert_eq!(format_event[3], (640u64 << 32) | 480);
    assert_eq!(call(&mut m, "IWMOutputMediaProps::Release", &[format]), 0);
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::GetStreamNumberForOutput",
            &[reader, 0, DATA]
        ),
        S_OK
    );
    assert_eq!(m.cpu.read_u16(DATA).unwrap(), AUDIO);
    let mut snapshots = Vec::new();
    for _ in 0..2 {
        assert_eq!(
            call(&mut m, "IWMSyncReader2::GetOutputProps", &[reader, 1, DATA]),
            S_OK
        );
        snapshots.push(m.cpu.read_u32(DATA).unwrap());
    }
    assert_ne!(snapshots[0], snapshots[1]);
    let props = snapshots[0];
    m.cpu.write_u32(DATA + 4, 2000).unwrap();
    assert_eq!(
        call(
            &mut m,
            "IWMOutputMediaProps::GetMediaType",
            &[props, DATA + 128, DATA + 4]
        ),
        S_OK
    );
    assert_eq!(m.cpu.read_u32(DATA + 4).unwrap(), MEDIA_TYPE_SIZE + 88);
    let mut mt = MediaType::read(&env(&mut m), DATA + 128).unwrap();
    assert_eq!(mt.sub, dshow::MEDIASUBTYPE_RGB24);
    assert_eq!(u32::from_le_bytes(mt.format[0..4].try_into().unwrap()), 0);
    assert_eq!(u32::from_le_bytes(mt.format[4..8].try_into().unwrap()), 0);
    assert_eq!(
        u32::from_le_bytes(mt.format[8..12].try_into().unwrap()),
        640
    );
    assert_eq!(
        u32::from_le_bytes(mt.format[12..16].try_into().unwrap()),
        480
    );
    assert_eq!(u32::from_le_bytes(mt.format[16..20].try_into().unwrap()), 0);
    assert_eq!(u32::from_le_bytes(mt.format[20..24].try_into().unwrap()), 0);
    assert_eq!(
        u32::from_le_bytes(mt.format[24..28].try_into().unwrap()),
        640
    );
    assert_eq!(
        u32::from_le_bytes(mt.format[28..32].try_into().unwrap()),
        480
    );
    assert_eq!(u32::from_le_bytes(mt.format[32..36].try_into().unwrap()), 0);
    mt.sub = dshow::MEDIASUBTYPE_RGB32;
    mt.format[62..64].copy_from_slice(&32u16.to_le_bytes());
    write_media_type(&mut env(&mut m), DATA + 128, &mt).unwrap();
    assert_eq!(
        call(
            &mut m,
            "IWMOutputMediaProps::SetMediaType",
            &[props, DATA + 128]
        ),
        S_OK
    );
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::SetOutputProps",
            &[reader, 1, props]
        ),
        S_OK
    );
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::SetOutputProps",
            &[reader, 0, props]
        ),
        ASF_E_BADMEDIATYPE
    );
    assert_eq!(
        call(
            &mut m,
            "IWMOutputMediaProps::GetMediaType",
            &[snapshots[1], DATA + 128, DATA + 4]
        ),
        S_OK
    );
    assert_eq!(
        MediaType::read(&env(&mut m), DATA + 128).unwrap().sub,
        dshow::MEDIASUBTYPE_RGB24
    );
    m.cpu.write_u32(DATA, 0xdeadbeef).unwrap();
    assert_eq!(
        call(&mut m, "IWMSyncReader2::GetOutputProps", &[reader, 2, DATA]),
        E_INVALIDARG
    );
    assert_eq!(m.cpu.read_u32(DATA).unwrap(), 0xdeadbeef);
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::GetOutputFormat",
            &[reader, 1, 2, DATA]
        ),
        NS_E_INVALID_OUTPUT_FORMAT
    );
    for props in snapshots {
        assert_eq!(call(&mut m, "IWMOutputMediaProps::Release", &[props]), 0);
    }
}

#[test]
fn close_records_the_guest_call_site() {
    let mut m = machine();
    let reader = reader_with(&mut m, Some(media()));
    read_compressed(&mut m, reader);
    for _ in 0..600 {
        let _ = next(&mut m, reader, VIDEO);
    }
    assert_eq!(m.ext.get::<NativeSamples>().next_sample_calls, 600);
    let caller = 0x1234_5678;
    m.cpu.write_u32(STACK, caller).unwrap();
    assert_eq!(call(&mut m, "IWMSyncReader2::Close", &[reader]), S_OK);
    let close_event = m
        .ext
        .get::<NativeSamples>()
        .reader_events
        .iter()
        .find(|event| event[1] == ReaderEvent::CloseCaller as u64)
        .copied()
        .unwrap();
    assert_eq!(close_event[2], u64::from(caller));
    assert_eq!(close_event[3], u64::from(m.sys.current));
}

#[test]
// spec: MEDIA-WMV-4, MEDIA-WMV-5
fn reader_errors_preserve_outputs_and_header_size_reports_keep_the_type() {
    let mut m = machine();
    let reader = reader_with(&mut m, Some(media()));
    m.cpu.write_u32(DATA, 0xdeadbeef).unwrap();
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::GetStreamSelected",
            &[reader, 0, DATA]
        ),
        E_INVALIDARG
    );
    assert_eq!(m.cpu.read_u32(DATA).unwrap(), 0xdeadbeef);
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::SetReadStreamSamples",
            &[reader, 0, 1]
        ),
        E_INVALIDARG
    );
    assert_eq!(
        call(&mut m, "IWMProfile::GetStreamCount", &[reader, 0]),
        E_INVALIDARG
    );
    assert_eq!(
        call(&mut m, "IWMProfile::GetStreamByNumber", &[reader, 0, DATA]),
        NS_E_NO_STREAM
    );
    m.cpu.write_u32(DATA + 200, 0xdeadbeef).unwrap();
    assert_eq!(attribute_of(&mut m, reader, "Duration", 7), 0xc00d_07d1);
    assert_eq!(m.cpu.read_u32(DATA + 200).unwrap(), 0xdeadbeef);
    assert_eq!(m.cpu.read_u16(DATA + 216).unwrap(), 8);
    assert_eq!(
        attribute_of(&mut m, reader, "WM/VideoFrameRate", 4),
        ASF_E_NOTFOUND
    );
}

#[test]
// spec: MEDIA-WMV-2
fn allocator_slots_are_separate_and_freeze_after_use() {
    let mut m = machine();
    let reader = reader_with(&mut m, Some(media()));
    {
        let mut e = env(&mut m);
        let stream = &mut super::reader(&mut e, reader).unwrap().streams[0];
        stream.allocator = 0x1234;
        stream.allocator_used = true;
    }
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::GetAllocateForOutput",
            &[reader, 0, DATA]
        ),
        S_OK
    );
    assert_eq!(m.cpu.read_u32(DATA).unwrap(), 0);
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::SetAllocateForOutput",
            &[reader, 0, 0]
        ),
        NS_E_INVALID_REQUEST
    );
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::SetAllocateForStream",
            &[reader, 1, 0]
        ),
        NS_E_INVALID_REQUEST
    );
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::GetAllocateForStream",
            &[reader, 1, 0]
        ),
        E_INVALIDARG
    );
}

#[test]
// spec: MEDIA-WMV-6
fn output_settings_use_the_output_kind_and_retain_values() {
    let mut m = machine();
    let reader = reader_with(&mut m, None);
    let wide: Vec<_> = "SoftwareScaling"
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    m.cpu.write(DATA + 64, &wide).unwrap();
    m.cpu.write(DATA + 4, &4u16.to_le_bytes()).unwrap();
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::GetOutputSetting",
            &[reader, 1, DATA + 64, DATA, DATA + 8, DATA + 4]
        ),
        E_UNEXPECTED
    );
    super::reader(&mut env(&mut m), reader)
        .unwrap()
        .open(media(), false);
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::GetOutputSetting",
            &[reader, 0, DATA + 64, DATA, DATA + 8, DATA + 4]
        ),
        E_INVALIDARG
    );
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::GetOutputSetting",
            &[reader, 1, DATA + 64, DATA, DATA + 8, DATA + 4]
        ),
        S_OK
    );
    assert_eq!(m.cpu.read_u32(DATA + 8).unwrap(), 1);
    m.cpu.write_u32(DATA + 8, 0).unwrap();
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::SetOutputSetting",
            &[reader, 1, DATA + 64, WMT_TYPE_BOOL, DATA + 8, 4]
        ),
        S_OK
    );
    m.cpu.write_u32(DATA + 8, 1).unwrap();
    assert_eq!(
        call(
            &mut m,
            "IWMSyncReader2::GetOutputSetting",
            &[reader, 1, DATA + 64, DATA, DATA + 8, DATA + 4]
        ),
        S_OK
    );
    assert_eq!(m.cpu.read_u32(DATA + 8).unwrap(), 0);
}

#[cfg(feature = "media")]
#[test]
// spec: MEDIA-WMV-5
fn asf_header_duration_excludes_preroll_and_packet_tail() {
    let media =
        demux(include_bytes!("../../../adv-device/tests/fixtures/asf_movie.wmv").to_vec()).unwrap();
    assert_eq!(media.duration_100ns, 10_460_000);
}

#[test]
// spec: MEDIA-WMV-6
fn reader_interface_aliases_share_identity_and_references() {
    let mut m = machine();
    let reader = reader_with(&mut m, None);
    for face in [Face::Profile, Face::HeaderInfo, Face::ReaderAux] {
        for iid in face.iids() {
            m.cpu.write(DATA + 128, iid).unwrap();
            assert_eq!(
                call(
                    &mut m,
                    "IWMSyncReader2::QueryInterface",
                    &[reader, DATA + 128, DATA]
                ),
                S_OK
            );
            let pointer = m.cpu.read_u32(DATA).unwrap();
            m.cpu.write(DATA + 128, &adv_os::com::IUNKNOWN).unwrap();
            assert_eq!(
                call(
                    &mut m,
                    "IWMSyncReader2::QueryInterface",
                    &[pointer, DATA + 128, DATA]
                ),
                S_OK
            );
            assert_eq!(m.cpu.read_u32(DATA).unwrap(), reader);
            assert_eq!(call(&mut m, "IWMSyncReader2::Release", &[reader]), 2);
            assert_eq!(call(&mut m, "IWMSyncReader2::Release", &[pointer]), 1);
        }
    }
    assert_eq!(call(&mut m, "IWMSyncReader2::Release", &[reader]), 0);
}

#[cfg(feature = "media")]
#[test]
// spec: MEDIA-WMV-1, MEDIA-WMV-3, WINE-MEDIA-2, WINE-MEDIA-9
fn native_reader_signals_wake_event_and_converts_video_on_worker() {
    check_video_frame(3);
    check_video_frame(4);
}

#[cfg(feature = "media")]
fn check_video_frame(bytes_per_pixel: u32) {
    use adv_cpu::backend::Reg;
    use adv_machine::{Resume, Wait};

    let demuxed =
        demux(include_bytes!("../../../adv-device/src/media/packets/ramp.wmv").to_vec()).unwrap();
    let video_number = demuxed
        .streams
        .iter()
        .find(|s| matches!(s.format, CodecFormat::Video { .. }))
        .unwrap()
        .number;
    let mut m = machine();
    let wake = adv_sync::WakeEvent::new().unwrap();
    m.sys.poll_wake = Some(wake.clone());
    let reader = reader_mode(&mut m, Some(demuxed), true);
    if bytes_per_pixel == 4 {
        assert_eq!(
            call(
                &mut m,
                "IWMSyncReader2::GetOutputFormat",
                &[reader, 1, 1, DATA]
            ),
            S_OK
        );
        let props = m.cpu.read_u32(DATA).unwrap();
        assert_eq!(
            call(
                &mut m,
                "IWMSyncReader2::SetOutputProps",
                &[reader, 1, props]
            ),
            S_OK
        );
        assert_eq!(call(&mut m, "IWMOutputMediaProps::Release", &[props]), 0);
    }

    m.resolve_import("wmvcore.dll", "IWMSyncReader2::GetNextSample")
        .unwrap();
    let thunk = m
        .sys
        .thunks
        .iter()
        .find(|(_, t)| t.module == "wmvcore.dll" && t.name == "IWMSyncReader2::GetNextSample")
        .unwrap()
        .0;
    let handler = m.sys.thunks.get(thunk).f.handler;
    let args = [
        reader,
        u32::from(video_number),
        DATA,
        DATA + 8,
        DATA + 16,
        DATA + 24,
        DATA + 28,
        DATA + 32,
    ];
    m.cpu.set_reg(Reg::Esp, crate::dshow::tests::STACK);
    for (i, &arg) in args.iter().enumerate() {
        m.cpu
            .write_u32(crate::dshow::tests::STACK + 4 + i as u32 * 4, arg)
            .unwrap();
    }
    let mut outcome = handler(&mut Env {
        context: m.sys.current,
        cpu: &mut m.cpu,
        sys: &mut m.sys,
        ext: &mut m.ext,
        thunk,
    });
    loop {
        match outcome {
            Outcome::Return(hr) => {
                assert_eq!(hr, S_OK);
                break;
            }
            Outcome::Block {
                wait: Wait::Object { handle, deadline },
                then,
                ..
            } => {
                assert!(
                    deadline.is_none(),
                    "with poll_wake attached, GetNextSample must wait on WakeEvent without timer polling"
                );
                assert!(wake.wait(Some(std::time::Duration::from_secs(5))).unwrap());
                pump(&mut m);
                assert!(matches!(
                    m.sys.objects.get(handle),
                    Some(adv_machine::Object::Event { signaled: true, .. })
                ));
                outcome = then(
                    &mut Env {
                        context: m.sys.current,
                        cpu: &mut m.cpu,
                        sys: &mut m.sys,
                        ext: &mut m.ext,
                        thunk,
                    },
                    Resume::Woke(adv_machine::WakeReason::Signaled),
                );
            }
            _ => panic!("unexpected outcome"),
        }
    }
    let buffer = m.cpu.read_u32(DATA).unwrap();
    assert_eq!(
        call(
            &mut m,
            "INSSBuffer::GetBufferAndLength",
            &[buffer, DATA + 40, DATA + 44]
        ),
        S_OK
    );
    let size = 64 * bytes_per_pixel * 48;
    assert_eq!(m.cpu.read_u32(DATA + 44).unwrap(), size);
    let mut pixels = vec![0; size as usize];
    m.cpu
        .read(m.cpu.read_u32(DATA + 40).unwrap(), &mut pixels)
        .unwrap();
    // The first frame of the authored ramp has limited-range luma 40 and neutral chroma.
    for pixel in pixels.chunks_exact(bytes_per_pixel as usize) {
        assert!(
            pixel[..3].iter().all(|value| (25..=31).contains(value)),
            "{pixel:?}"
        );
    }
    assert_eq!(call(&mut m, "INSSBuffer::Release", &[buffer]), 0);
    assert_eq!(call(&mut m, "IWMSyncReader2::Release", &[reader]), 0);
    let stats = m.ext.get::<NativeSamples>();
    assert_eq!(stats.samples, 1);
    assert_eq!(stats.decoded_samples, 1);
    assert_eq!(stats.sample_bytes, u64::from(size));
    let stats = &stats.decode_stats;
    assert!(stats.decoded_frames.load(Ordering::Relaxed) > 0);
    assert!(stats.decoded_video_frames.load(Ordering::Relaxed) > 0);
    assert_eq!(stats.decode_errors.load(Ordering::Relaxed), 0);
}
