//! Static Theora on AMD64. Guest code owns initialization, allocation,
//! controls and destruction. Keep the padded references in its buffers so
//! a subsequent callback or postprocessing request can resume guest decoding.
use super::{Mode, theora::word};
use adv_abi::{
    guest::ms_x64::{Invocation, ReturnValue},
    library_signature::theora64::{self, Entry, Layout},
};
use adv_cpu::{GuestVa, amd64::Access};
use adv_device::theora::{Decoder, State};
use adv_machine::{
    Ext,
    amd64::{Machine64, RSP, SparseMemory},
};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

struct Instance {
    decoder: Decoder,
    upload: Vec<u8>,
}

fn read(m: &SparseMemory, address: u64, len: usize) -> Option<Vec<u8>> {
    m.check(address, len, Access::Read).ok()?;
    let mut buf = vec![0; len];
    m.read(address, &mut buf).ok()?;
    Some(buf)
}

fn qword(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

#[derive(Default)]
struct Comparison {
    resume: u64,
    result: i32,
    writes: Vec<(u64, Vec<u8>)>,
}

type Verifier = (GuestVa, Rc<RefCell<BTreeMap<u64, Comparison>>>);
type Stats = Rc<RefCell<super::theora::Stats>>;

pub(super) fn stats(ext: &Ext) -> Option<super::theora::Stats> {
    Some(ext.try_get::<Stats>()?.borrow().clone())
}

// The guest runs the original packet function in verify mode. Match each
// return by its caller's stack pointer, including across thread switches.
fn verifier(machine: &mut Machine64, ext: &mut Ext, stats: Stats) -> Option<Verifier> {
    if let Some(v) = ext.try_get::<Verifier>() {
        return Some(v.clone());
    }
    let pending = Rc::new(RefCell::new(BTreeMap::<u64, Comparison>::new()));
    let calls = Rc::clone(&pending);
    let entry = machine
        .register_host_thunk(1, move |state, m| {
            let expected = calls
                .borrow_mut()
                .remove(&state.regs[RSP])
                .ok_or("missing Theora verification call")?;
            state.rip = expected.resume;
            let mut stats = stats.borrow_mut();
            stats.state_mismatches += u64::from(state.regs[0] as i32 != expected.result);
            for (at, bytes) in expected.writes {
                if let Some(actual) = read(m, at, bytes.len()) {
                    super::theora::compare_bytes(&mut stats, &actual, &bytes);
                } else {
                    stats.state_mismatches += 1;
                }
            }
            Ok(())
        })
        .ok()?;
    ext.insert((entry, Rc::clone(&pending)));
    Some((entry, pending))
}

pub fn bind(machine: &mut Machine64, base: GuestVa, bytes: &[u8], ext: &mut Ext) {
    let mode = super::mode(ext);
    if mode == Mode::Guest {
        return;
    }
    let Some((layout, sites)) = theora64::scan(bytes) else {
        return;
    };
    if sites.iter().any(|&(site, target, _)| {
        machine
            .image_call(GuestVa(base.0 + site), GuestVa(base.0 + target))
            .is_none()
    }) {
        return;
    }
    let stats = ext.get_or_default::<Stats>().clone();
    let verify = if mode == Mode::Verify {
        let Some(v) = verifier(machine, ext, stats.clone()) else {
            return;
        };
        Some(v)
    } else {
        None
    };
    stats.borrow_mut().installed += 1;
    let instances = Rc::new(RefCell::new(BTreeMap::<u64, Instance>::new()));
    for (site, target, kind) in sites {
        let stats = stats.clone();
        let verify = verify.clone();
        let instances = Rc::clone(&instances);
        let target = GuestVa(base.0 + target);
        machine.register_image_call(GuestVa(base.0 + site), target, 1, move |state, space| {
            let address = state.regs[2];
            let arg = state.regs[8];
            let last = state.regs[9];
            state.rip = target.0;
            let mut map = instances.borrow_mut();
            match kind {
                Entry::Init => {
                    map.remove(&address);
                    if let Ok(setup) = super::theora::read_setup(arg, last, 8, |at, n| {
                        read(space, at, n).ok_or("unreadable Theora setup".into())
                    }) && let Ok(decoder) = Decoder::new(&setup)
                    {
                        stats.borrow_mut().initialized += 1;
                        map.insert(
                            address,
                            Instance {
                                decoder,
                                upload: Vec::new(),
                            },
                        );
                    }
                }
                Entry::Clear => {
                    map.remove(&address);
                }
                Entry::Packet => {
                    if let Some(instance) = map.get_mut(&address) {
                        let mut expected = Comparison::default();
                        if let Some(result) = instance.packet(
                            space,
                            layout,
                            address,
                            arg,
                            last,
                            verify.as_ref().map(|_| &mut expected),
                        ) {
                            stats.borrow_mut().frames += 1;
                            if let Some((entry, calls)) = &verify {
                                let sp = state.regs[RSP];
                                expected.resume = base.0 + site + 5;
                                expected.result = result;
                                space
                                    .write(sp, &entry.0.to_le_bytes())
                                    .map_err(|e| format!("Theora return slot: {e:?}"))?;
                                calls.borrow_mut().insert(sp + 8, expected);
                                return Ok(());
                            }
                            stats.borrow_mut().native_frames += 1;
                            return Invocation { state, space }
                                .finish(Some(ReturnValue::Rax(result as u32 as u64)))
                                .map_err(|e| format!("Theora return: {e:?}"));
                        }
                        map.remove(&address);
                    }
                }
            }
            Ok(())
        });
    }
}

impl Instance {
    fn packet(
        &mut self,
        m: &mut SparseMemory,
        l: Layout,
        d: u64,
        packet: u64,
        granule: u64,
        mut verify: Option<&mut Comparison>,
    ) -> Option<i32> {
        let header = read(m, d, (l.callback + 16) as usize)?;
        let (info, bias) = self.decoder.initialized_info();
        let k = l.keyframe as usize;
        if header[..64] != info
            || header[k + 25] != bias
            || qword(&header, l.callback as usize + 8) != 0
            || word(&header, l.pp_level as usize) != 0
        {
            return None;
        }
        let op = read(m, packet, 40)?;
        let bytes = read(m, qword(&op, 0), word(&op, 8) as usize)?;
        let mut state = State {
            keyframe_num: qword(&header, k) as i64,
            curframe_num: qword(&header, k + 8) as i64,
            granpos: qword(&header, k + 16) as i64,
            pp_level: 0,
            frame_type: header[k + 24],
        };
        let indices = l.indices as usize;
        let gold = word(&header, indices);
        let prev = word(&header, indices + 4);
        // A first dropped frame needs a dummy reference in guest storage.
        if (gold >= 3 || prev >= 3) && bytes.first().is_none_or(|b| b & 0x40 != 0) {
            return None;
        }
        let slot = (0..3u32).find(|&i| i != gold && i != prev)?;
        let start = l.refs as usize + slot as usize * 72;
        let planes = &header[start..start + 72];
        let format = word(&info, 48);
        let mut dest = [(0, 0, 0, 0); 3];
        for (i, desc) in planes.as_chunks::<24>().0.iter().enumerate() {
            let w = word(&info, 4) >> u32::from(i > 0 && format & 1 == 0);
            let h = word(&info, 8) >> u32::from(i > 0 && format & 2 == 0);
            let x = if i > 0 && format & 1 == 0 { 8 } else { 16 };
            let y = if i > 0 && format & 2 == 0 { 8 } else { 16 };
            let pitch = w + 2 * x;
            if word(desc, 0) != w || word(desc, 4) != h || word(desc, 8) as i32 != -(pitch as i32) {
                return None;
            }
            let address = qword(desc, 16)
                .checked_sub(u64::from(h + y - 1) * u64::from(pitch) + u64::from(x))?;
            let len = pitch as usize * (h + 2 * y) as usize;
            m.check(address, len, Access::Write).ok()?;
            dest[i] = (address, pitch as usize, x as usize, y as usize);
        }
        m.check(d, header.len(), Access::Write).ok()?;
        if granule != 0 {
            m.check(granule, 8, Access::Write).ok()?;
        }
        let result = self.decoder.decode(
            &bytes,
            qword(&op, 32) as i64,
            qword(&op, 24) as i64,
            word(&op, 16) != 0,
            false,
            &mut state,
        );
        if result < 0 {
            return Some(result);
        }
        let mut put = |at: u64, data: &[u8]| {
            if let Some(v) = &mut verify {
                v.writes.push((at, data.to_vec()));
                Some(())
            } else {
                m.write(at, data).ok()
            }
        };
        if result == 0 {
            for (i, (address, pitch, x, y)) in dest.into_iter().enumerate() {
                let h = word(planes, i * 24 + 4) as usize;
                let buf = &mut self.upload;
                buf.resize((h + 2 * y) * pitch, 0);
                self.decoder
                    .copy_plane(i, &mut buf[y * pitch + x..], -(pitch as i32))
                    .ok()?;
                for row in buf[y * pitch..(y + h) * pitch].chunks_exact_mut(pitch) {
                    let left = row[x];
                    let right = row[pitch - x - 1];
                    row[..x].fill(left);
                    row[pitch - x..].fill(right);
                }
                let last = (y + h - 1) * pitch;
                for j in 0..y {
                    buf.copy_within(y * pitch..(y + 1) * pitch, j * pitch);
                    buf.copy_within(last..last + pitch, last + (j + 1) * pitch);
                }
                put(address, buf)?;
            }
            put(d + l.output, planes)?;
            if state.frame_type == 0 {
                put(d + l.indices, &slot.to_le_bytes())?;
            }
            put(d + l.indices + 4, &slot.to_le_bytes().repeat(2))?;
        }
        put(d + l.keyframe, &state.keyframe_num.to_le_bytes())?;
        put(d + l.keyframe + 8, &state.curframe_num.to_le_bytes())?;
        put(d + l.keyframe + 16, &state.granpos.to_le_bytes())?;
        put(d + l.keyframe + 24, &[state.frame_type])?;
        if granule != 0 {
            put(granule, &state.granpos.to_le_bytes())?;
        }
        Some(result)
    }
}

// spec: CODEC-MAP-1, CODEC-CALL-2
#[cfg(test)]
#[test]
fn packet_preserves_guest_planes_and_granule_above_four_gib() {
    use adv_machine::amd64::RW;
    let d = 1u64 << 33;
    let l = Layout {
        refs: 128,
        indices: 104,
        keyframe: 576,
        pp_level: 608,
        output: 640,
        callback: 712,
    };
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
    let setup =
        super::theora::read_setup(d, setup, 8, |at, n| Ok(read(&m, at, n).unwrap())).unwrap();
    let decoder = Decoder::new(&setup).unwrap();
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
    let mut instance = Instance {
        decoder,
        upload: vec![],
    };
    let mut prediction = Comparison::default();
    let mut verifier = Instance {
        decoder: Decoder::new(&setup).unwrap(),
        upload: Vec::new(),
    };
    assert_eq!(
        verifier.packet(&mut m, l, d, op, op + 64, Some(&mut prediction)),
        Some(0)
    );
    assert_eq!(read(&m, op + 64, 8).unwrap(), [0; 8]);
    assert_eq!(read(&m, d + 4096, 48).unwrap(), [0; 48]);
    assert_eq!(instance.packet(&mut m, l, d, op, op + 64, None), Some(0));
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
    assert_eq!(instance.packet(&mut m, l, d, op, op + 64, None), None);
}
