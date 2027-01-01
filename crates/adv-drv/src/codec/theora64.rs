//! Static Theora on AMD64. Guest code owns initialization, allocation,
//! controls and destruction. Keep the padded references in its buffers so
//! a subsequent callback or postprocessing request can resume guest decoding.
use super::{
    Mode,
    ogg::{self, Packet},
    run_ahead::{FileCounts, RunAhead},
    theora::{Control, Stage, decode_packet, run_ahead, word},
};
use adv_abi::{
    guest::ms_x64::{Invocation, ReturnValue},
    library_signature::{
        ogg64,
        theora64::{self, Entry, Layout},
    },
};
use adv_cpu::{GuestVa, amd64::Access};
use adv_device::theora::{Decoder, RUN_AHEAD_DEPTH, State};
use adv_machine::{
    Ext,
    amd64::{Machine64, RSP, SparseMemory},
};
use adv_nt::file::RecentReads;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    rc::Rc,
    sync::{Arc, atomic::Ordering},
    time::Instant,
};

struct Instance {
    decoder: RunAhead<Decoder>,
    info: ([u8; 64], u8),
    upload: Vec<u8>,
}

/// A packet that the guest decoder accepted from native code.
struct Decoded {
    result: i32,
    state: State,
    packetno: i64,
}

fn read(m: &SparseMemory, address: u64, len: usize) -> Option<Vec<u8>> {
    m.check(address, len, Access::Read).ok()?;
    let mut buf = vec![0; len];
    m.read(address, &mut buf).ok()?;
    Some(buf)
}

fn reader(m: &SparseMemory) -> impl Fn(u64, &mut [u8]) -> Option<()> + '_ {
    |at, bytes| {
        m.check(at, bytes.len(), Access::Read).ok()?;
        m.read(at, bytes).ok()
    }
}

/// Admitted decoders have no stripe callback, so only the state can differ.
fn control(state: State) -> Control {
    Control {
        state,
        stripe: [0; 8],
    }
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
    let mut stats = ext.try_get::<Stats>()?.borrow().clone();
    let files = ext.get::<Arc<FileCounts>>();
    stats.run_ahead.predicted += files.predicted.load(Ordering::Relaxed);
    stats.run_ahead.readahead_packets = files.readahead_packets.load(Ordering::Relaxed);
    Some(stats)
}

/// The stream that each packet structure was last passed to packet output with.
type Outputs = Rc<RefCell<BTreeMap<u64, u64>>>;

/// Observe the image's calls to packet output. The packet number of the stream
/// tells whether a call advanced it, so the return needs no observation.
fn observe_outputs(machine: &mut Machine64, base: GuestVa, bytes: &[u8]) -> Outputs {
    let outputs = Outputs::default();
    for (site, target) in ogg64::scan(bytes) {
        let (site, target) = (GuestVa(base.0 + site), GuestVa(base.0 + target));
        if machine.image_call(site, target).is_none() {
            continue;
        }
        let outputs = Rc::clone(&outputs);
        machine.register_image_call(site, target, 1, move |state, _| {
            let mut outputs = outputs.borrow_mut();
            // Decoded packets leave the map. Other codecs may pass many more.
            if outputs.len() >= 256 {
                outputs.clear();
            }
            outputs.insert(state.regs[2], state.regs[1]);
            state.rip = target.0;
            Ok(())
        });
    }
    outputs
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
    let files = Arc::clone(ext.get_or_default::<Arc<FileCounts>>());
    let reads = ext.get_or_default::<RecentReads>().clone();
    let outputs = observe_outputs(machine, base, bytes);
    let instances = Rc::new(RefCell::new(BTreeMap::<u64, Instance>::new()));
    for (site, target, kind) in sites {
        let stats = stats.clone();
        let verify = verify.clone();
        let instances = Rc::clone(&instances);
        let (files, reads, outputs) = (Arc::clone(&files), reads.clone(), Rc::clone(&outputs));
        let target = GuestVa(base.0 + target);
        machine.register_image_call(GuestVa(base.0 + site), target, 1, move |state, space| {
            let address = state.regs[2];
            let arg = state.regs[8];
            let last = state.regs[9];
            state.rip = target.0;
            let mut map = instances.borrow_mut();
            let mut stats = stats.borrow_mut();
            let remove = |map: &mut BTreeMap<u64, Instance>, stats: &mut super::theora::Stats| {
                if let Some(mut instance) = map.remove(&address) {
                    instance.decoder.invalidate(&mut stats.run_ahead);
                }
            };
            match kind {
                Entry::Init => {
                    remove(&mut map, &mut stats);
                    if let Ok(setup) = super::theora::read_setup(
                        arg,
                        last,
                        8,
                        None,
                        Default::default(),
                        |at, n| read(space, at, n).ok_or("unreadable Theora setup".into()),
                    ) && let Ok(decoder) = Decoder::with_run_ahead(&setup)
                    {
                        stats.initialized += 1;
                        map.insert(address, Instance::new(decoder));
                    }
                }
                Entry::Clear => remove(&mut map, &mut stats),
                Entry::Packet => {
                    let stream = outputs.borrow_mut().remove(&arg);
                    if let Some(instance) = map.get_mut(&address) {
                        let mut expected = Comparison::default();
                        if let Some(decoded) = instance.packet(
                            space,
                            layout,
                            address,
                            arg,
                            last,
                            verify.as_ref().map(|_| &mut expected),
                            &mut stats,
                        ) {
                            stats.frames += 1;
                            instance.predict(space, stream, &decoded, &reads, &files, &mut stats);
                            let result = decoded.result;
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
                            stats.native_frames += 1;
                            return Invocation { state, space }
                                .finish(Some(ReturnValue::Rax(result as u32 as u64)))
                                .map_err(|e| format!("Theora return: {e:?}"));
                        }
                        remove(&mut map, &mut stats);
                    }
                }
            }
            Ok(())
        });
    }
}

impl Instance {
    fn new(decoder: Decoder) -> Self {
        Self {
            info: decoder.initialized_info(),
            decoder: run_ahead(decoder),
            upload: Vec::new(),
        }
    }

    /// Stage the packets that the paired stream or its file already holds.
    fn predict(
        &mut self,
        m: &SparseMemory,
        stream: Option<u64>,
        decoded: &Decoded,
        reads: &RecentReads,
        files: &Arc<FileCounts>,
        stats: &mut super::theora::Stats,
    ) {
        let stats = &mut stats.run_ahead;
        let Some(stream) = stream else {
            self.decoder.invalidate(stats);
            stats.no_prediction += 1;
            return;
        };
        if self.decoder.refill_file(RUN_AHEAD_DEPTH) || self.decoder.has_predictions() {
            return;
        }
        let control = control(decoded.state);
        let next = decoded.packetno.wrapping_add(1);
        let (packets, file) = ogg::predict64(&reader(m), reads, stream, next, RUN_AHEAD_DEPTH);
        let predicted = if let Some(mut file) = file {
            let mut packets = packets.into_iter();
            self.decoder.predict_file(
                control,
                RUN_AHEAD_DEPTH,
                move || {
                    let buffered = packets.next().map(|packet| (packet, false));
                    buffered.or_else(|| file().map(|packet| (packet, true)))
                },
                Arc::clone(files),
                stats,
            )
        } else {
            self.decoder
                .predict(control, RUN_AHEAD_DEPTH, |_| packets, stats)
        };
        stats.no_prediction += u64::from(!predicted);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the guest call and its observers"
    )]
    fn packet(
        &mut self,
        m: &mut SparseMemory,
        l: Layout,
        d: u64,
        packet: u64,
        granule: u64,
        mut verify: Option<&mut Comparison>,
        stats: &mut super::theora::Stats,
    ) -> Option<Decoded> {
        let header = read(m, d, (l.callback + 16) as usize)?;
        let (info, bias) = self.info;
        let k = l.keyframe as usize;
        if header[..64] != info
            || header[k + 25] != bias
            || qword(&header, l.callback as usize + 8) != 0
            || word(&header, l.pp_level as usize) != 0
        {
            return None;
        }
        let packet = Packet::read(&reader(m), packet, 8).ok()?;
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
        if (gold >= 3 || prev >= 3) && packet.bytes.first().is_none_or(|b| b & 0x40 != 0) {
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
        let started = Instant::now();
        let ahead = &mut stats.run_ahead;
        if self.decoder.try_commit(&packet, &control(state), ahead) {
            state = self.decoder.committed().state;
        } else {
            let decoder = self.decoder.decoder(ahead);
            let result = decode_packet(decoder, &packet, false, &mut state);
            let frame = decoder.snapshot();
            self.decoder.publish(Stage {
                result,
                state,
                frame,
            });
        }
        stats.decode_ns += started.elapsed().as_nanos() as u64;
        let committed = self.decoder.committed();
        let result = committed.result;
        let decoded = Decoded {
            result,
            state,
            packetno: packet.packetno,
        };
        if result < 0 {
            return Some(decoded);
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
            let output = committed.frame.output()?;
            for (i, (address, pitch, x, y)) in dest.into_iter().enumerate() {
                let h = word(planes, i * 24 + 4) as usize;
                let buf = &mut self.upload;
                buf.resize((h + 2 * y) * pitch, 0);
                output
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
        Some(decoded)
    }
}

#[cfg(test)]
#[path = "../../tests/codec/theora64.rs"]
mod tests;
