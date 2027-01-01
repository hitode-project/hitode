use super::*;
use adv_machine::amd64::RW;
use std::fs::File;

const LAYOUT: Layout = Layout {
    refs: 128,
    indices: 104,
    keyframe: 576,
    pp_level: 608,
    output: 640,
    callback: 712,
};

// spec: CODEC-MAP-1, CODEC-CALL-2
#[test]
fn packet_preserves_guest_planes_and_granule_above_four_gib() {
    let d = 1u64 << 33;
    let l = LAYOUT;
    let mut m = SparseMemory::new(8);
    m.map_zeroed(d, 8 * 4096, RW).unwrap();
    let setup = d + 1024;
    let trees = d + 2304;
    let sizes = trees + 16;
    let matrices = sizes + 16;
    m.write(d, &[3, 2, 1]).unwrap();
    for (at, n) in [
        (4, 16u32),
        (8, 16),
        (12, 16),
        (16, 16),
        (28, 30),
        (32, 1),
        (60, 6),
    ] {
        m.write(d + at, &n.to_le_bytes()).unwrap();
    }
    for (j, n) in [1i16, -271, -312].into_iter().enumerate() {
        m.write(trees + j as u64 * 2, &n.to_le_bytes()).unwrap();
    }
    m.write(setup, &trees.to_le_bytes().repeat(80)).unwrap();
    m.write(setup + 640, &100u16.to_le_bytes().repeat(128))
        .unwrap();
    m.write(setup + 896, &[16; 64]).unwrap();
    m.write(sizes, &63i32.to_le_bytes()).unwrap();
    m.write(matrices, &[16; 128]).unwrap();
    for i in 0..6 {
        let offset = setup + 960 + i * 24;
        m.write(offset, &1u32.to_le_bytes()).unwrap();
        m.write(offset + 8, &sizes.to_le_bytes()).unwrap();
        m.write(offset + 16, &matrices.to_le_bytes()).unwrap();
    }
    let setup = super::super::theora::read_setup(d, setup, 8, None, Default::default(), |at, n| {
        Ok(read(&m, at, n).unwrap())
    })
    .unwrap();
    let decoder = Decoder::with_run_ahead(&setup).unwrap();
    let (info, bias) = decoder.initialized_info();
    m.write(d, &info).unwrap();
    m.write(d + l.keyframe + 25, &[bias]).unwrap();
    m.write(d + l.indices, &[255; 24]).unwrap();
    let mut at = d + 4096;
    for (i, w) in [16i32, 8, 8].into_iter().enumerate() {
        let desc = d + l.refs + i as u64 * 24;
        m.write(desc, &w.to_le_bytes().repeat(2)).unwrap();
        m.write(desc + 8, &(-3 * w).to_le_bytes()).unwrap();
        let data = at + ((2 * w - 1) * 3 * w + w) as u64;
        m.write(desc + 16, &data.to_le_bytes()).unwrap();
        at += (9 * w * w) as u64;
    }
    let op = d + 3000;
    m.write(op, &(op + 40).to_le_bytes()).unwrap();
    m.write(op + 8, &5i32.to_le_bytes()).unwrap();
    let mut instance = Instance::new(decoder);
    let mut stats = Default::default();
    let mut prediction = Comparison::default();
    let mut verifier = Instance::new(Decoder::with_run_ahead(&setup).unwrap());
    assert_eq!(
        verifier
            .packet(&mut m, l, d, op, op + 64, Some(&mut prediction), &mut stats)
            .unwrap()
            .result,
        0
    );
    assert_eq!(read(&m, op + 64, 8).unwrap(), [0; 8]);
    assert_eq!(read(&m, d + 4096, 48).unwrap(), [0; 48]);
    let mut packet = |m: &mut SparseMemory| instance.packet(m, l, d, op, op + 64, None, &mut stats);
    assert_eq!(packet(&mut m).unwrap().result, 0);
    for (addr, bytes) in prediction.writes {
        assert_eq!(read(&m, addr, bytes.len()).unwrap(), bytes);
    }
    assert_eq!(read(&m, op + 64, 8).unwrap(), 64u64.to_le_bytes());
    assert_eq!(read(&m, d + l.output, 72), read(&m, d + l.refs, 72));
    assert!(
        read(&m, d + 4096, (at - d - 4096) as usize)
            .unwrap()
            .iter()
            .all(|&p| p == 128)
    );
    m.write(d + l.callback + 8, &1u64.to_le_bytes()).unwrap();
    assert!(packet(&mut m).is_none());
}

const D: u64 = 1 << 33;
const OP: u64 = D + 1024;
const STREAM: u64 = D + 1280;
const BODY: u64 = D + (1 << 16);
const SERIAL: u32 = 77;

fn put(m: &mut SparseMemory, at: u64, words: &[u32]) {
    let bytes: Vec<_> = words.iter().flat_map(|n| n.to_le_bytes()).collect();
    m.write(at, &bytes).unwrap();
}

/// A guest decoder header with three frame buffers, before its first packet.
fn guest_decoder(m: &mut SparseMemory, instance: &Instance) {
    let (info, bias) = instance.info;
    m.write(D, &info).unwrap();
    m.write(D + LAYOUT.keyframe + 24, &[255, bias]).unwrap();
    m.write(D + LAYOUT.indices, &[255; 24]).unwrap();
    let format = word(&info, 48);
    let mut at = D + (1 << 20);
    for frame in 0..3 {
        for plane in 0..3 {
            let x = u32::from(plane > 0 && format & 1 == 0);
            let y = u32::from(plane > 0 && format & 2 == 0);
            let (w, h) = (word(&info, 4) >> x, word(&info, 8) >> y);
            let pitch = w + (32 >> x);
            let desc = D + LAYOUT.refs + frame * 72 + plane * 24;
            put(m, desc, &[w, h, pitch.wrapping_neg()]);
            let top = at + u64::from(((16 >> y) + h - 1) * pitch + (16 >> x));
            m.write(desc + 16, &top.to_le_bytes()).unwrap();
            at += u64::from(pitch * (h + (32 >> y)));
        }
    }
    assert!(at < D + (4 << 20));
}

/// The guest's packet structure, with its data at the end of the body.
fn output_packet(m: &mut SparseMemory, packet: &Packet) {
    let data = BODY + (1 << 18);
    m.write(data, &packet.bytes).unwrap();
    m.write(OP, &data.to_le_bytes()).unwrap();
    put(
        m,
        OP + 8,
        &[packet.bytes.len() as u32, packet.bos, packet.eos],
    );
    m.write(OP + 24, &packet.granulepos.to_le_bytes()).unwrap();
    m.write(OP + 32, &packet.packetno.to_le_bytes()).unwrap();
}

/// A stream that holds complete `packets` and accepted `page` last.
fn stream_state(m: &mut SparseMemory, packets: &[Packet], next: i64, page: u32) {
    let (laces, granules) = (BODY - 8192, BODY - 4096);
    let mut body = Vec::new();
    let mut count = 0;
    for packet in packets {
        body.extend(&packet.bytes);
        let mut size = packet.bytes.len();
        loop {
            put(m, laces + 4 * count, &[size.min(255) as u32]);
            m.write(granules + 8 * count, &packet.granulepos.to_le_bytes())
                .unwrap();
            count += 1;
            if size < 255 {
                break;
            }
            size -= 255;
        }
    }
    m.write(BODY, &body).unwrap();
    m.write(STREAM, &BODY.to_le_bytes()).unwrap();
    put(m, STREAM + 12, &[body.len() as u32, 0]);
    m.write(STREAM + 24, &laces.to_le_bytes()).unwrap();
    m.write(STREAM + 32, &granules.to_le_bytes()).unwrap();
    put(m, STREAM + 48, &[count as u32, 0]);
    put(m, STREAM + 352, &[SERIAL, page + 1]);
    m.write(STREAM + 360, &next.to_le_bytes()).unwrap();
}

/// The planes that the guest header publishes, without their padding.
fn published(m: &SparseMemory) -> Vec<Vec<u8>> {
    let planes = read(m, D + LAYOUT.output, 72).unwrap();
    let plane = |desc: &[u8; 24]| {
        let row = |y| {
            let stride = i64::from(word(desc, 8) as i32);
            let at = qword(desc, 16).wrapping_add_signed(i64::from(y) * stride);
            read(m, at, word(desc, 0) as usize).unwrap()
        };
        (0..word(desc, 4)).flat_map(row).collect()
    };
    planes.as_chunks().0.iter().map(plane).collect()
}

// spec: CODEC-CALL-2, CODEC-CALL-3
#[test]
fn packets_from_the_stream_and_its_file_commit_the_synchronous_result() {
    use super::super::theora::tests::{generated_stream, packet_file, packet_page_of};
    let (setup, mut packets) = generated_stream();
    for packet in &mut packets {
        packet.bos = 0;
        packet.eos = 0;
    }
    let pages: Vec<_> = packets
        .iter()
        .enumerate()
        .map(|(i, packet)| packet_page_of(SERIAL, i as u32, packet))
        .collect();
    let file: Arc<File> = Arc::new(packet_file("amd64", &pages.concat()));
    let reads = RecentReads::default();
    let observed: usize = pages[..3].iter().map(Vec::len).sum();
    reads.record(file, 5 << 32, 0, observed as u32);

    let mut m = SparseMemory::new(1024);
    m.map_zeroed(D, 4 << 20, RW).unwrap();
    let mut instance = Instance::new(Decoder::with_run_ahead(&setup).unwrap());
    guest_decoder(&mut m, &instance);
    let mut sync = Decoder::new(&setup).unwrap();
    let mut state = State {
        frame_type: 255,
        ..State::default()
    };
    let mut stats = super::super::theora::Stats::default();
    let files = Arc::new(FileCounts::default());
    let changed = packets.len() - 2;
    for (i, packet) in packets.iter().enumerate() {
        if i == changed {
            // The application moved the stream position through a control.
            state.granpos += 64;
            m.write(D + LAYOUT.keyframe + 16, &state.granpos.to_le_bytes())
                .unwrap();
        }
        output_packet(&mut m, packet);
        let decoded = instance
            .packet(&mut m, LAYOUT, D, OP, OP + 64, None, &mut stats)
            .unwrap();
        let result = decode_packet(&mut sync, packet, false, &mut state);
        assert_eq!(decoded.result, result);
        assert!(decoded.state == state);
        assert_eq!(read(&m, OP + 64, 8).unwrap(), state.granpos.to_le_bytes());
        let expected: Vec<_> = sync.planes().unwrap().iter().map(|p| &p.data).collect();
        assert_eq!(published(&m).iter().collect::<Vec<_>>(), expected, "{i}");
        // Page 2 is the last accepted page while its packets are queued.
        let queued = packets.get(i + 1..3).unwrap_or_default();
        let page = i.max(2) as u32;
        stream_state(&mut m, queued, packet.packetno + 1, page);
        instance.predict(&m, Some(STREAM), &decoded, &reads, &files, &mut stats);
    }
    let ahead = &stats.run_ahead;
    assert_eq!(ahead.committed, changed as u64 - 1);
    assert_eq!(ahead.mismatched_controls, 1);
    assert_eq!(
        files.readahead_packets.load(Ordering::Relaxed),
        packets.len() as u64 - 3
    );

    m.write(D + LAYOUT.pp_level, &1u32.to_le_bytes()).unwrap();
    assert!(
        instance
            .packet(&mut m, LAYOUT, D, OP, OP + 64, None, &mut stats)
            .is_none()
    );
}

// spec: CODEC-CALL-3
#[test]
fn a_peeked_or_unpaired_packet_starts_no_prediction() {
    use super::super::theora::tests::generated_stream;
    let (setup, packets) = generated_stream();
    let mut m = SparseMemory::new(1024);
    m.map_zeroed(D, 4 << 20, RW).unwrap();
    let mut instance = Instance::new(Decoder::with_run_ahead(&setup).unwrap());
    guest_decoder(&mut m, &instance);
    output_packet(&mut m, &packets[0]);
    let mut stats = super::super::theora::Stats::default();
    let decoded = instance
        .packet(&mut m, LAYOUT, D, OP, OP + 64, None, &mut stats)
        .unwrap();
    // A peek leaves the packet number of the stream at the decoded packet.
    stream_state(&mut m, &packets[..2], packets[0].packetno, 0);
    let reads = RecentReads::default();
    for stream in [Some(STREAM), None, Some(D + (8 << 20))] {
        instance.predict(&m, stream, &decoded, &reads, &Arc::default(), &mut stats);
        assert!(!instance.decoder.has_predictions());
    }
    assert_eq!(stats.run_ahead.no_prediction, 3);
    stream_state(&mut m, &packets[1..2], packets[0].packetno + 1, 1);
    instance.predict(
        &m,
        Some(STREAM),
        &decoded,
        &reads,
        &Arc::default(),
        &mut stats,
    );
    assert!(instance.decoder.has_predictions());
}
