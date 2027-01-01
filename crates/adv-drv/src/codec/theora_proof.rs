//! Recognizes statically linked libtheora by its tables and behavior (CODEC-PROOF-1).
//!
//! The functions are the public ones, whose arguments no version changed. What
//! their private structure keeps where is measured: each field is the one that
//! holds the native decoder's value after every packet of a test stream.
use super::recognition::Image;
use super::sandbox::{
    Code, FRESH, Fuel, Import, Place, Random, Read, Sandbox, Saved, find, imports,
};
use super::theora::{Trees, internal, pack, subtrees};
use adv_device::theora::{Decoder, Legacy, Setup, State};
use std::collections::BTreeMap;
use std::ops::Range;

/// The coefficient order of every decoder since 1.0, as 1.1 and later store it:
/// with a tail for runs past the block's end, which no other codec has.
fn zigzag() -> [u8; 128] {
    let mut order = [64; 128];
    let (mut x, mut y) = (0usize, 0usize);
    for slot in &mut order[..64] {
        *slot = (y * 8 + x) as u8;
        // Odd diagonals run down and left, even ones up and right.
        if (x + y) % 2 == 0 {
            match (x, y) {
                (7, _) => y += 1,
                (_, 0) => x += 1,
                _ => (x, y) = (x + 1, y - 1),
            }
        } else {
            match (x, y) {
                (_, 7) => x += 1,
                (0, _) => y += 1,
                _ => (x, y) = (x - 1, y + 1),
            }
        }
    }
    order
}

/// A function, its code and where it takes its arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Function {
    pub entry: u32,
    pub bytes: Vec<u8>,
    pub places: Vec<Place>,
}

/// Offsets in the decoder of what it shares with other public functions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Fields {
    /// Descriptors of a reference buffer, which hold the output.
    pub planes: u32,
    /// Descriptors of the current output.
    pub output: u32,
    /// The keyframe's number, then the current frame's, then the position.
    pub counters: u32,
}

/// Offsets of what only the control function changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Control {
    pub pp_level: u32,
    pub stripe: u32,
}

/// The function that creates a decoder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Creator {
    /// `th_decode_alloc`, which returns the decoder.
    Alloc(Function),
    /// `oc_dec_init` where the compiler put the allocation into the callers:
    /// its first argument is the decoder, and it returns zero.
    Init(Function),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Build {
    pub create: Creator,
    /// `th_decode_packetin`.
    pub packet: Function,
    /// `th_decode_free`, or `oc_dec_clear` if that is part of the callers.
    /// Without either, a decoder lives until the guest reuses its address.
    pub free: Option<Function>,
    /// Unknown if the image has no control function or no separate one.
    pub control: Option<Control>,
    pub trees: Trees,
    /// Positions count frames from one since bitstream 3.2.1, which 1.0 ignores.
    pub counts_from_one: bool,
    /// Without a first key frame, 1.0 predicts from other pixels than gray.
    pub starts_gray: bool,
    pub legacy: Legacy,
    /// Whether the native filters give the same pixels at every
    /// post-processing level. Those of 1.0 read past their tables.
    pub filters: bool,
    pub fields: Fields,
    /// How much of the decoder its creation fills.
    pub size: u32,
}

// The data a proof passes, relative to the sandbox's own memory.
const INFO: u32 = 0;
const SETUP: u32 = 0x100;
const OP: u32 = 0x400;
const POSITION: u32 = 0x440;
const CONTROL: u32 = 0x480;
const LEGACY: u32 = 0x500;
const WRONG: u32 = 0x600;
const QUANT: u32 = 0x800;
const PACKET: u32 = 0x2000;
const PACKETS: u32 = 0x1000;
const TREES: u32 = 0x4000;
const HEAP: u32 = 0x20_0000;
const DATA: u32 = 0x4_0000 + HEAP;

/// Enough to reject bad arguments.
const REFUSE: u32 = 2000;
const BUDGET: u32 = 1 << 24;
/// Enough to free a decoder.
const RELEASE: u32 = 1 << 16;
/// Twice what a build without compiler optimization needs.
const FUEL: u64 = 1 << 29;
/// How far a linker puts the library's functions from those using its tables.
const REACH: u32 = 0x2_0000;
/// Smaller and larger than the decoder's structure in every version.
const DECODER: Range<u32> = 0x8000..0x1_0000;
/// `TH_EFAULT`, `TH_EINVAL` and `TH_EBADPACKET`.
const FAULT: u32 = -1i32 as u32;
const INVALID: u32 = -10i32 as u32;
const BAD_PACKET: u32 = -24i32 as u32;

const CONVENTIONS: [[Place; 4]; 5] = {
    use Place::{Eax, Ecx, Edx, Stack};
    [
        [Stack(0), Stack(1), Stack(2), Stack(3)],
        [Ecx, Edx, Stack(0), Stack(1)],
        [Ecx, Stack(0), Stack(1), Stack(2)],
        [Eax, Edx, Ecx, Stack(0)],
        [Eax, Stack(0), Stack(1), Stack(2)],
    ]
};

impl Function {
    fn call(&self, sandbox: &mut Sandbox<'_>, arguments: &[u32], budget: u32) -> Option<u32> {
        let passed: Vec<_> = self
            .places
            .iter()
            .copied()
            .zip(arguments.iter().copied())
            .collect();
        sandbox.call(self.entry, &passed, budget)
    }
}

/// Where the image keeps the coefficient order.
fn tables(image: &Image, read: &mut Read<'_>) -> Vec<u32> {
    let bytes = zigzag();
    let words: Vec<u8> = bytes
        .iter()
        .flat_map(|&n| u32::from(n).to_le_bytes())
        .collect();
    find(image.range.clone(), &[&bytes, &words], read).concat()
}

/// Whether the image may contain a decoder, which takes one search to tell.
pub(super) fn likely(image: &Image) -> bool {
    !tables(image, &mut |address, out| image.read(address, out)).is_empty()
}

/// The decoder the image contains, if it behaves like the native one.
/// `candidate` learns of each function that creates a decoder before its proof.
pub(super) fn recognize(image: &Image, candidate: &mut dyn FnMut(&Creator)) -> Option<Build> {
    let read: &mut Read<'_> = &mut |address, out| image.read(address, out);
    let (code, exports) = (&image.code, &image.exports);
    let tables = tables(image, read);
    if tables.is_empty() {
        return None;
    }
    let code = Code::read(code.iter().cloned(), read);
    // A loop may address the table from its second entry on.
    let targets: Vec<_> = tables.iter().flat_map(|&at| [at, at + 1, at + 4]).collect();
    let users = code.references(&targets);
    let near = code.called_near(&users, exports, REACH);
    let imports = imports(image.range.clone(), read);
    let heap_handles = heap_handles(&code, &imports);
    let mut proof = Proof {
        image: image.range.clone(),
        imports: &imports,
        heap_handles,
        fuel: Fuel::new(FUEL, &image.cancelled),
        read,
    };
    proof.run(&code, &near.into_iter().collect::<Vec<_>>(), candidate)
}

/// Where the C runtime keeps the heap it created. An image that has not run
/// yet has none, and its allocator refuses to work.
fn heap_handles(code: &Code, imports: &[Import]) -> Vec<u32> {
    let creators: Vec<_> = imports
        .iter()
        .filter(|(_, name)| matches!(*name, "HeapCreate" | "GetProcessHeap"))
        .map(|&(slot, _)| slot)
        .collect();
    code.references(&creators)
        .into_iter()
        .filter_map(|at| {
            // MOV [handle], EAX soon after the call.
            let after = code.at(at + 4)?;
            let store = after[..after.len().min(16)]
                .iter()
                .position(|&b| b == 0xa3)?;
            Some(u32::from_le_bytes(
                after.get(store + 1..store + 5)?.try_into().unwrap(),
            ))
        })
        .collect()
}

struct Proof<'a, 'r> {
    image: Range<u32>,
    imports: &'a [Import],
    heap_handles: Vec<u32>,
    fuel: Fuel<'a>,
    read: &'a mut Read<'r>,
}

impl Proof<'_, '_> {
    /// The image as it was mapped, in a new sandbox.
    fn sandbox(&mut self) -> Option<Sandbox<'_>> {
        let image = self.image.clone();
        let mut sandbox =
            Sandbox::new(image, DATA, HEAP, self.imports, &self.fuel, &mut *self.read).ok()?;
        for &handle in &self.heap_handles {
            sandbox.replace(handle, &1u32.to_le_bytes());
        }
        Some(sandbox)
    }

    fn run(
        &mut self,
        code: &Code,
        near: &[u32],
        candidate: &mut dyn FnMut(&Creator),
    ) -> Option<Build> {
        let streams: Vec<_> = (0..3).map(|format| Stream::new(format, PLAIN)).collect();
        for create in self.creators(code, near, &streams[0]) {
            for trees in [Trees::Packed, Trees::Nodes, Trees::RawNodes] {
                if let Some(build) = self.prove(code, near, &create, trees, &streams, candidate) {
                    return Some(build);
                }
            }
        }
        None
    }

    /// Functions that treat bad arguments like one that creates a decoder.
    fn creators(&mut self, code: &Code, near: &[u32], stream: &Stream) -> Vec<Creator> {
        let Some(mut sandbox) = self.sandbox() else {
            return Vec::new();
        };
        let base = sandbox.data();
        // No size is odd.
        let Some((block, saved)) = stream
            .write(&mut sandbox, Trees::Packed)
            .and_then(|()| sandbox.write(base + WRONG, &[1; 64]))
            .ok()
            .and_then(|()| sandbox.allocate(DECODER.end, false))
            .and_then(|block| Some((block, sandbox.save().ok()?)))
        else {
            return Vec::new();
        };
        let (wrong, setup) = (base + WRONG, base + SETUP);
        let allocs = answering(
            &mut sandbox,
            &saved,
            code,
            near,
            &[
                (&[0, 0], Some(0)),
                (&[0, setup], Some(0)),
                (&[base + INFO, 0], Some(0)),
            ],
        );
        let inits = answering(
            &mut sandbox,
            &saved,
            code,
            near,
            &[
                (&[block, 0, setup], Some(FAULT)),
                (&[block, wrong, setup], Some(INVALID)),
            ],
        );
        allocs
            .into_iter()
            .map(Creator::Alloc)
            .chain(inits.into_iter().map(Creator::Init))
            .collect()
    }

    fn prove(
        &mut self,
        code: &Code,
        near: &[u32],
        create: &Creator,
        trees: Trees,
        streams: &[Stream],
        candidate: &mut dyn FnMut(&Creator),
    ) -> Option<Build> {
        let mut sandbox = self.sandbox()?;
        let base = sandbox.data();
        let (decoder, size) = create.call(&mut sandbox, trees, &streams[0])?;
        candidate(create);
        let saved = sandbox.save().ok()?;
        let control = control(&mut sandbox, &saved, code, near, decoder, size);
        // A packet of the wrong kind, whose first bit is set.
        let bad = base + PACKET + PACKETS;
        sandbox.write(bad, &[0x80; 16]).ok()?;
        sandbox.write(base + OP, &operation(bad, 16, 0)).ok()?;
        let packets = {
            let saved = sandbox.save().ok()?;
            let arguments = [decoder, base + OP, base + POSITION];
            answering(
                &mut sandbox,
                &saved,
                code,
                near,
                &[
                    (&[0, 0, 0], Some(FAULT)),
                    (&[decoder, 0, 0], Some(FAULT)),
                    (&arguments, Some(BAD_PACKET)),
                ],
            )
        };
        // Try what this kind of trees comes with first.
        let old = trees != Trees::Packed;
        let empties = [old, !old].map(|whole_empty| Legacy {
            whole_empty,
            ..Legacy::default()
        });
        let (packet, start, legacy, learned) = packets.into_iter().find_map(|packet| {
            create.starts().iter().find_map(|&start| {
                empties.iter().find_map(|&legacy| {
                    sandbox.restore(&saved).ok()?;
                    let guest = Guest {
                        decoder,
                        size,
                        packet: &packet,
                        control,
                        start,
                    };
                    let learned = play(&mut sandbox, &guest, legacy, &streams[0], 0)?;
                    Some((packet.clone(), start, legacy, learned))
                })
            })
        })?;
        let own = match create {
            Creator::Alloc(_) => None,
            Creator::Init(_) => Some(decoder),
        };
        let free = releases(&mut sandbox, &saved, code, near, decoder, own);
        // Streams of one format share their tables and so the new decoder.
        let mut replay = |script, legacy, from| {
            sandbox.restore(&saved).ok()?;
            let guest = Guest {
                decoder,
                size,
                packet: &packet,
                control,
                start,
            };
            let found = play(&mut sandbox, &guest, legacy, &Stream::new(0, script), from)?;
            (found == learned).then_some(())
        };
        let starts_gray = replay(UNKEYED, legacy, 0).is_some();
        if !starts_gray {
            // Nothing else may differ.
            replay(UNKEYED, legacy, UNKEYED_FRAMES)?;
        }
        // Without known options no stream turns the filters on.
        let filters = control.and_then(|_| {
            let old = trees == Trees::Nodes;
            [old, !old]
                .map(|sharpening| Legacy {
                    sharpening,
                    ..legacy
                })
                .into_iter()
                .find(|&legacy| replay(FILTERED, legacy, 0).is_some())
        });
        drop(sandbox);
        for stream in &streams[1..] {
            let mut sandbox = self.sandbox()?;
            let (decoder, size) = create.call(&mut sandbox, trees, stream)?;
            let guest = Guest {
                decoder,
                size,
                packet: &packet,
                control,
                start,
            };
            if play(&mut sandbox, &guest, legacy, stream, 0)? != learned {
                return None;
            }
        }
        let (fields, counts_from_one) = learned;
        Some(Build {
            create: create.clone(),
            packet,
            free,
            control,
            trees,
            counts_from_one,
            starts_gray,
            legacy: filters.unwrap_or(legacy),
            filters: filters.is_some(),
            fields,
            size: size as u32,
        })
    }
}

impl Creator {
    pub(super) fn function(&self) -> &Function {
        match self {
            Self::Alloc(function) | Self::Init(function) => function,
        }
    }

    /// What the current frame's number may be then. `th_decode_alloc` sets it
    /// after `oc_dec_init`, which most versions leave it at -1.
    fn starts(&self) -> &'static [i64] {
        match self {
            Self::Alloc(_) => &[0],
            Self::Init(_) => &[-1, 0],
        }
    }

    /// Creates a decoder for `stream`: its address and how much of it is filled.
    fn call(
        &self,
        sandbox: &mut Sandbox<'_>,
        trees: Trees,
        stream: &Stream,
    ) -> Option<(u32, usize)> {
        let base = sandbox.data();
        stream.write(sandbox, trees).ok()?;
        let (decoder, size) = match self {
            Self::Alloc(function) => {
                let decoder = function.call(sandbox, &[base + INFO, base + SETUP], BUDGET)?;
                // An aligned allocation starts inside its block.
                let (&start, &len) = sandbox.blocks().range(..=decoder).next_back()?;
                (decoder, len.checked_sub(decoder - start)?)
            }
            Self::Init(function) => {
                let decoder = sandbox.allocate(DECODER.end, false)?;
                let arguments = [decoder, base + INFO, base + SETUP];
                if function.call(sandbox, &arguments, BUDGET)? != 0 {
                    return None;
                }
                let filled = sandbox.bytes(decoder, DECODER.end as usize).ok()?;
                let last = filled.iter().rposition(|&byte| byte != FRESH)?;
                (decoder, (last as u32 + 1).next_multiple_of(4))
            }
        };
        (DECODER.contains(&size)).then_some((decoder, size as usize))
    }
}

/// Functions in `near` that answer every one of `questions`.
fn answering(
    sandbox: &mut Sandbox<'_>,
    saved: &Saved,
    code: &Code,
    near: &[u32],
    questions: &[(&[u32], Option<u32>)],
) -> Vec<Function> {
    let mut found = Vec::new();
    for &entry in near {
        for places in &CONVENTIONS {
            let mut function = Function {
                entry,
                bytes: Vec::new(),
                places: places[..questions[0].0.len()].to_vec(),
            };
            let answers = questions
                .iter()
                .enumerate()
                .all(|(n, &(arguments, expected))| {
                    // Wrong candidates may have changed anything; few get past
                    // the first question.
                    if n > 0 && sandbox.restore(saved).is_err() {
                        return false;
                    }
                    let answer = function.call(sandbox, arguments, REFUSE);
                    answer.is_some() && (expected.is_none() || answer == expected)
                });
            if answers && let Some(bytes) = code.body(entry, 0x4000) {
                function.bytes = bytes.to_vec();
                found.push(function);
                break;
            }
        }
    }
    if sandbox.restore(saved).is_err() {
        found.clear();
    }
    found
}

/// Offsets that the image's control function for `decoder` changes.
fn control(
    sandbox: &mut Sandbox<'_>,
    saved: &Saved,
    code: &Code,
    near: &[u32],
    decoder: u32,
    size: usize,
) -> Option<Control> {
    let base = sandbox.data();
    let argument = base + CONTROL;
    let before = sandbox.bytes(decoder, size).ok()?.to_vec();
    // `theora_control` finds the decoder through its own state, whose first
    // word points to the info that holds the wrapper at 60, and that at 8.
    let legacy = base + LEGACY;
    let mut state = [0; 0x80];
    for (at, value) in [
        (0, legacy + 0x10),
        (0x10 + 60, legacy + 0x60),
        (0x60 + 8, decoder),
    ] {
        state[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    for first in [decoder, legacy] {
        // TH_DECCTL_GET_PPLEVEL_MAX without a buffer, then with one.
        let functions = answering(sandbox, saved, code, near, &[(&[0, 1, 0, 4], Some(FAULT))]);
        for function in functions {
            sandbox.restore(saved).ok()?;
            sandbox.write(legacy, &state).ok()?;
            sandbox.write(argument, &[0xff; 8]).ok()?;
            if function.call(sandbox, &[first, 1, argument, 4], REFUSE) != Some(0)
                || sandbox.bytes(argument, 4).ok()? != 7u32.to_le_bytes()
                || sandbox.bytes(decoder, size).ok()? != before
            {
                continue;
            }
            // TH_DECCTL_SET_PPLEVEL and TH_DECCTL_SET_STRIPE_CB change one field each.
            let mut field = |request: u32, value: &[u8]| {
                sandbox.write(decoder, &before).ok()?;
                sandbox.write(argument, value).ok()?;
                let arguments = [first, request, argument, value.len() as u32];
                if function.call(sandbox, &arguments, REFUSE) != Some(0) {
                    return None;
                }
                let after = sandbox.bytes(decoder, size).ok()?;
                let at = after.iter().zip(&before).position(|(a, b)| a != b)? & !3;
                let mut expected = before.clone();
                expected
                    .get_mut(at..at + value.len())?
                    .copy_from_slice(value);
                (after == expected).then_some(at as u32)
            };
            if let (Some(pp_level), Some(stripe)) = (
                field(3, &5u32.to_le_bytes()),
                field(7, &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]),
            ) {
                sandbox.restore(saved).ok()?;
                return Some(Control { pp_level, stripe });
            }
        }
    }
    sandbox.restore(saved).ok()?;
    None
}

/// The function that releases everything `decoder` owns, and the decoder
/// itself unless it is the caller's `own`.
fn releases(
    sandbox: &mut Sandbox<'_>,
    saved: &Saved,
    code: &Code,
    near: &[u32],
    decoder: u32,
    own: Option<u32>,
) -> Option<Function> {
    // Only the public function checks for null.
    let questions: [(&[u32], _); 1] = [(&[0], None)];
    let candidates = match own {
        None => answering(sandbox, saved, code, near, &questions),
        Some(_) => near
            .iter()
            .flat_map(|&entry| {
                [Place::Stack(0), Place::Ecx, Place::Eax].map(|place| Function {
                    entry,
                    bytes: Vec::new(),
                    places: vec![place],
                })
            })
            .collect(),
    };
    for mut function in candidates {
        sandbox.restore(saved).ok()?;
        if function.call(sandbox, &[decoder], RELEASE).is_some()
            && sandbox.blocks().keys().all(|&block| Some(block) == own)
        {
            function.bytes = code.body(function.entry, 0x4000)?.to_vec();
            return Some(function);
        }
    }
    None
}

/// An `ogg_packet`.
fn operation(data: u32, len: u32, number: i64) -> [u8; 32] {
    let mut op = [0; 32];
    op[..4].copy_from_slice(&data.to_le_bytes());
    op[4..8].copy_from_slice(&len.to_le_bytes());
    op[16..24].copy_from_slice(&(-1i64).to_le_bytes());
    op[24..].copy_from_slice(&number.to_le_bytes());
    op
}

/// The image's decoder in a sandbox.
struct Guest<'a> {
    decoder: u32,
    size: usize,
    packet: &'a Function,
    control: Option<Control>,
    /// The first frame's number.
    start: i64,
}

/// Decodes `stream` in `guest` and learns where that keeps its state, or finds
/// a difference from the native decoder. Frames before `from` may differ.
fn play(
    sandbox: &mut Sandbox<'_>,
    guest: &Guest<'_>,
    legacy: Legacy,
    stream: &Stream,
    from: usize,
) -> Option<(Fields, bool)> {
    let &Guest {
        decoder,
        size,
        packet,
        control,
        start,
    } = guest;
    let offsets = || (0..size as u32).step_by(4);
    let planes = {
        let header = sandbox.bytes(decoder, size).ok()?;
        offsets().find(|&at| {
            descriptors(header, at, &stream.dimensions, sandbox.blocks()).is_some_and(|blocks| {
                // A reference buffer is one allocation.
                blocks[1..] == [blocks[0]; 2]
            })
        })?
    };
    let mut native = Decoder::new(&Setup {
        legacy,
        ..stream.setup.clone()
    })
    .ok()?;
    let mut state = State {
        curframe_num: start,
        ..State::default()
    };
    let mut outputs: Vec<u32> = offsets().collect();
    // Offsets of the counters for positions counted from one and from zero.
    let mut counters: [Vec<u32>; 2] = std::array::from_fn(|_| offsets().collect());
    let base = sandbox.data();
    for (index, step) in stream.steps.iter().enumerate() {
        if let Some(control) = control {
            let level = u32::to_le_bytes(step.pp_level);
            sandbox.write(decoder + control.pp_level, &level).ok()?;
            state.pp_level = step.pp_level as i32;
        }
        let number = index as i64 + 3;
        let result = native.decode(&step.bytes, number, -1, false, false, &mut state);

        let op = operation(base + PACKET, step.bytes.len() as u32, number);
        sandbox.write(base + OP, &op).ok()?;
        sandbox.write(base + PACKET, &step.bytes).ok()?;
        let arguments = [decoder, base + OP, base + POSITION];
        let answer = packet.call(sandbox, &arguments, BUDGET)?;
        if index < from {
            continue;
        }
        if answer != result as u32 {
            return None;
        }
        let header = sandbox.bytes(decoder, size).ok()?;
        let shift = 1i64 << KEYFRAME_SHIFT;
        for (offsets, position) in counters
            .iter_mut()
            .zip([state.granpos, state.granpos - shift])
        {
            let mut expected = [0; 24];
            for (bytes, value) in expected.as_chunks_mut::<8>().0.iter_mut().zip([
                state.keyframe_num,
                state.curframe_num,
                position,
            ]) {
                *bytes = value.to_le_bytes();
            }
            let reported = *sandbox.bytes(base + POSITION, 8).ok()? == expected[16..];
            offsets.retain(|&at| {
                (result < 0 || reported)
                    && header.get(at as usize..at as usize + 24) == Some(&expected)
            });
        }
        if result >= 0 {
            let expected = native.planes()?;
            outputs.retain(|&at| {
                // Filtered planes lie apart from the others.
                descriptors(header, at, &stream.dimensions, sandbox.blocks()).is_some()
                    && (0..3).all(|plane| {
                        let word = |n| word(header, at as usize + plane * 16 + n);
                        let (stride, data) = (word(8), word(12));
                        let expected = &expected[plane];
                        expected
                            .data
                            .chunks(expected.width)
                            .enumerate()
                            .all(|(y, row)| {
                                let at = data.wrapping_add(stride.wrapping_mul(y as u32));
                                sandbox.bytes(at, row.len()).is_ok_and(|bytes| bytes == row)
                            })
                    })
            });
        }
        if outputs.is_empty() || counters.iter().all(Vec::is_empty) {
            return None;
        }
    }
    let (counters, counts_from_one) = match &counters {
        [one, none] if one.len() == 1 && none.is_empty() => (one[0], true),
        [none, zero] if zero.len() == 1 && none.is_empty() => (zero[0], false),
        _ => return None,
    };
    let &[output] = outputs.as_slice() else {
        return None;
    };
    (output != planes).then_some((
        Fields {
            planes,
            output,
            counters,
        },
        counts_from_one,
    ))
}
fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// The allocations that hold the three planes of a picture `header` describes
/// at `at`.
fn descriptors(
    header: &[u8],
    at: u32,
    dimensions: &[(u32, u32); 3],
    blocks: &BTreeMap<u32, u32>,
) -> Option<[u32; 3]> {
    let raw = header.get(at as usize..at as usize + 48)?;
    let mut found = [0; 3];
    for (plane, &(width, height)) in dimensions.iter().enumerate() {
        let word = |n| word(raw, plane * 16 + n);
        let (stride, data) = (word(8), word(12));
        if word(0) != width || word(4) != height || (stride as i32).unsigned_abs() < width {
            return None;
        }
        let last = data.wrapping_add(stride.wrapping_mul(height - 1));
        let inside = |row: u32| {
            let (&start, &len) = blocks.range(..=row).next_back()?;
            (row - start + width <= len).then_some(start)
        };
        found[plane] = inside(data).filter(|&start| inside(last) == Some(start))?;
    }
    Some(found)
}

const KEYFRAME_SHIFT: u32 = 6;

/// A packet of a test stream.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Key,
    Inter,
    /// No bytes: a dropped frame.
    Empty,
    /// A frame that codes no block.
    Uncoded,
}

/// Packets and the post-processing levels set before them. Filters start at a
/// key frame, so these levels must not matter.
const PLAIN: &[(Kind, u32)] = &[
    (Kind::Key, 0),
    (Kind::Inter, 0),
    (Kind::Inter, 7),
    (Kind::Inter, 5),
    (Kind::Empty, 2),
    (Kind::Key, 0),
    (Kind::Uncoded, 4),
    (Kind::Inter, 1),
];
/// How many frames of [`UNKEYED`] come before its key frame.
const UNKEYED_FRAMES: usize = 3;
const UNKEYED: &[(Kind, u32)] = &[
    (Kind::Inter, 0),
    (Kind::Inter, 0),
    (Kind::Empty, 0),
    (Kind::Key, 0),
    (Kind::Inter, 0),
    (Kind::Uncoded, 0),
    (Kind::Inter, 0),
];
/// Every level, and changes between levels that filter other planes.
const FILTERED: &[(Kind, u32)] = &[
    (Kind::Key, 7),
    (Kind::Inter, 7),
    (Kind::Inter, 4),
    (Kind::Inter, 3),
    (Kind::Inter, 1),
    (Kind::Key, 5),
    (Kind::Uncoded, 6),
    (Kind::Inter, 2),
    (Kind::Inter, 7),
    (Kind::Empty, 3),
    (Kind::Inter, 6),
];

/// A short made-up video. Its packets have real frame headers and random
/// contents, which any decoder turns into some picture.
struct Stream {
    setup: Setup,
    /// Each tree's tokens and code lengths, in the order of their codes.
    trees: Vec<Vec<(u8, u8)>>,
    dimensions: [(u32, u32); 3],
    steps: Vec<Step>,
}

struct Step {
    bytes: Vec<u8>,
    pp_level: u32,
}

impl Stream {
    /// In one of the pixel formats 4:2:0, 4:2:2 and 4:4:4.
    fn new(index: u32, script: &[(Kind, u32)]) -> Self {
        let mut random = Random(0x6c07_8965 ^ (index + 1).wrapping_mul(0x0101_6b55));
        let (format, width, height, chroma) = [
            (0, 64, 48, (32, 24)),
            (2, 48, 80, (24, 80)),
            (3, 80, 32, (80, 32)),
        ][index as usize];
        let mut info = [0; 64];
        info[..3].copy_from_slice(&[3, 2, 1]);
        for (at, value) in [
            (4, width),
            (8, height),
            (12, width),
            (16, height),
            (28, 30),
            (32, 1),
            (48, format),
            (60, KEYFRAME_SHIFT),
        ] {
            info[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        let trees: Vec<_> = (0..80).map(|_| codes(&mut random)).collect();
        let setup = Setup {
            info,
            huffman: std::array::from_fn(|n| pack(&internal(&trees[n]))),
            dc_scale: std::array::from_fn(|n| 220 - 3 * n as u16),
            ac_scale: std::array::from_fn(|n| 500 - 7 * n as u16),
            loop_filter_limits: std::array::from_fn(|n| 30 - n as u8 / 3),
            ranges: std::array::from_fn(|_| {
                let first = random.between(1, 62) as i32;
                let matrices = (0..3 * 64).map(|_| random.between(8, 60) as u8).collect();
                (vec![first, 63 - first], matrices)
            }),
            legacy: Legacy::default(),
        };
        let dimensions = [(width, height), chroma, chroma];
        let steps = script
            .iter()
            .map(|&(kind, pp_level)| Step {
                bytes: match kind {
                    Kind::Key | Kind::Inter => packet(&mut random, kind == Kind::Key),
                    Kind::Empty => Vec::new(),
                    Kind::Uncoded => uncoded(
                        dimensions
                            .iter()
                            .map(|(width, height)| width.div_ceil(32) * height.div_ceil(32))
                            .sum(),
                    ),
                },
                pp_level,
            })
            .collect();
        Self {
            setup,
            trees,
            dimensions,
            steps,
        }
    }

    fn write(&self, sandbox: &mut Sandbox<'_>, trees: Trees) -> Result<(), String> {
        for (address, bytes) in self.tables(sandbox.data(), trees) {
            sandbox.write(address, &bytes)?;
        }
        Ok(())
    }

    /// The public structures `th_decode_alloc` reads, for memory at `base`.
    fn tables(&self, base: u32, trees: Trees) -> Vec<(u32, Vec<u8>)> {
        let mut raw = Vec::new();
        let mut storage = Vec::new();
        for codes in &self.trees {
            let root = match trees {
                Trees::Packed => {
                    let root = storage.len();
                    let tree = pack(&internal(codes));
                    storage.extend(tree.iter().flat_map(|word| word.to_le_bytes()));
                    storage.resize(storage.len().next_multiple_of(4), 0);
                    root
                }
                Trees::Nodes => nodes(&internal(codes), 0, base + TREES, &mut storage),
                Trees::RawNodes => nodes(codes, 0, base + TREES, &mut storage),
            };
            raw.extend_from_slice(&(base + TREES + root as u32).to_le_bytes());
        }
        let mut written = vec![
            (base + INFO, self.setup.info.to_vec()),
            (base + TREES, storage),
        ];
        for scale in [&self.setup.dc_scale, &self.setup.ac_scale] {
            raw.extend(scale.iter().flat_map(|value| value.to_le_bytes()));
        }
        raw.extend_from_slice(&self.setup.loop_filter_limits);
        let mut at = base + QUANT;
        for (sizes, matrices) in &self.setup.ranges {
            let mut bytes: Vec<_> = sizes.iter().flat_map(|size| size.to_le_bytes()).collect();
            let tables = at + bytes.len() as u32;
            for value in [sizes.len() as u32, at, tables] {
                raw.extend_from_slice(&value.to_le_bytes());
            }
            bytes.extend_from_slice(matrices);
            let next = at + bytes.len() as u32;
            written.push((at, bytes));
            at = next;
        }
        written.push((base + SETUP, raw));
        written
    }
}

/// A frame: its header, then random bits.
fn packet(random: &mut Random, key: bool) -> Vec<u8> {
    let (mut bits, mut count) = (0u32, 0);
    let mut put = |value: u32, width: u32| {
        bits = bits << width | value;
        count += width;
    };
    // A data packet and its frame type.
    put(u32::from(!key), 2);
    let qualities = random.between(1, 3);
    for n in 1..=qualities {
        put(random.below(64), 6);
        if n < 3 {
            put(u32::from(n < qualities), 1);
        }
    }
    if key {
        put(0, 3);
    }
    // Random bits fill the header's last byte.
    let spare = 32 - count;
    bits = bits << spare | random.next() & ((1 << spare) - 1);
    let mut bytes = bits.to_be_bytes().to_vec();
    let len = random.between(100, 900);
    bytes.extend((0..len).map(|_| random.next() as u8));
    bytes
}

/// An inter frame of `superblocks`, none of which has a coded block.
fn uncoded(superblocks: u32) -> Vec<u8> {
    // A run of up to 17 superblocks: its code's prefix and the extra bits.
    let (prefix, width, extra) = match superblocks {
        6..=9 => (0b1110, 4, 2),
        10..=17 => (0b1_1110, 5, 3),
        _ => unreachable!("a test stream's size"),
    };
    let first = if extra == 2 { 6 } else { 10 };
    let mut bits = 0u32;
    let mut count = 0;
    let mut put = |value: u32, width: u32| {
        bits = bits << width | value;
        count += width;
    };
    // An inter frame with one quality.
    put(1, 2);
    put(20, 6);
    put(0, 1);
    // No superblock is partly coded, and none fully.
    for _ in 0..2 {
        put(0, 1);
        put(prefix, width);
        put(superblocks - first, extra);
    }
    (bits << (32 - count)).to_be_bytes().to_vec()
}

/// A random prefix code over the DCT tokens that real streams could use:
/// large values are rare, and blocks end.
fn codes(random: &mut Random) -> Vec<(u8, u8)> {
    fn walk(node: &Node, depth: u8, out: &mut Vec<(u8, u8)>) {
        match node {
            Node::Leaf(token) => out.push((*token, depth)),
            Node::Branch(children) => children
                .iter()
                .for_each(|child| walk(child, depth + 1, out)),
        }
    }
    enum Node {
        Leaf(u8),
        Branch(Box<[Node; 2]>),
    }
    let mut nodes: Vec<(u32, Node)> = (0..32)
        .map(|token| {
            let weight = match token {
                // Ends of blocks, zero runs and small values.
                0..=5 | 7..=18 | 23..=31 => 200,
                6 | 19 | 20 => 20,
                _ => 1,
            };
            (weight * random.between(4, 12), Node::Leaf(token))
        })
        .collect();
    while nodes.len() > 1 {
        nodes.sort_by_key(|(weight, _)| std::cmp::Reverse(*weight));
        let (a, b) = (nodes.pop().unwrap(), nodes.pop().unwrap());
        nodes.push((a.0 + b.0, Node::Branch(Box::new([a.1, b.1]))));
    }
    let mut codes = Vec::new();
    walk(&nodes[0].1, 0, &mut codes);
    codes
}

/// `tokens`, whose codes share their first `depth` bits, as pointers to nodes
/// of the older libraries. Returns the offset of the root in `storage`, which
/// will be at `base`.
fn nodes(tokens: &[(u8, u8)], depth: u8, base: u32, storage: &mut Vec<u8>) -> usize {
    let at = storage.len();
    let bits = tokens.iter().map(|&(_, len)| len).min().unwrap() - depth;
    if let &[(token, _)] = tokens {
        storage.extend_from_slice(&[0, token, 0, 0]);
        return at;
    }
    storage.extend_from_slice(&[bits, 0, 0, 0]);
    storage.resize(at + 4 + (4 << bits), 0);
    for (slot, children) in subtrees(tokens, depth, bits).enumerate() {
        let child = nodes(children, depth + bits, base, storage);
        storage[child + 2] = bits;
        let pointer = base + child as u32;
        storage[at + 4 + slot * 4..][..4].copy_from_slice(&pointer.to_le_bytes());
    }
    at
}

#[cfg(test)]
#[path = "../../tests/codec/theora_proof.rs"]
mod tests;
