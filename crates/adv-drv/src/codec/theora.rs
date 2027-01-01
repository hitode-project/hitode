//! Whole-packet execution for statically linked Theora decoders.
use super::{
    Entry, Mode,
    ogg::{self, Packet, Source},
    recognition::{Body, Image, unchanged},
    run_ahead::{self, RunAhead, Staging},
    sandbox::Place,
    theora_proof::{self, Build, Control as ControlFields, Creator, Fields, Function},
};
use adv_abi::{code_signature::ExecutableRange, library_signature::Family};
use adv_cpu::backend::{Guest, GuestExt, Reg};
use adv_device::theora::{Decoder, Frame, Legacy, Output, RUN_AHEAD_DEPTH, Setup, State};
use adv_machine::{Conv, Env, Ext, HostFn, Outcome};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, atomic::Ordering};
use std::time::Instant;

/// A build reviewed before recognition compared behavior.
const FAMILY: &str = include_str!("../../../../data/codec/theora-msvc-x86.txt");
const MODULE: &str = "adv-theora";
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub installed: u64,
    pub initialized: u64,
    pub frames: u64,
    pub native_frames: u64,
    pub compared_bytes: u64,
    pub different_bytes: u64,
    pub state_mismatches: u64,
    pub decode_ns: u64,
    pub run_ahead: run_ahead::Stats,
    pub reason: Option<String>,
}
/// How a library version stores its Huffman trees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Trees {
    /// 16-bit words, since 1.2.
    Packed,
    /// Linked nodes, since 1.1.
    Nodes,
    /// Linked nodes with the bitstream's own tokens, in 1.0.
    RawNodes,
}

/// The first internal token of each token in the bitstream, and how many of
/// its extra bits select among the tokens that follow.
const TOKENS: [(u8, u8); 32] = [
    (15, 0),
    (16, 0),
    (17, 0),
    (88, 2),
    (80, 3),
    (1, 0),
    (0, 0),
    (48, 3),
    (14, 0),
    (56, 0),
    (57, 0),
    (58, 0),
    (59, 0),
    (60, 1),
    (62, 1),
    (64, 1),
    (66, 1),
    (68, 2),
    (72, 3),
    (2, 1),
    (4, 1),
    (6, 1),
    (8, 2),
    (18, 1),
    (20, 1),
    (22, 1),
    (24, 1),
    (26, 1),
    (32, 3),
    (12, 1),
    (28, 2),
    (40, 3),
];

/// Bitstream tokens and their code lengths, in code order, as internal ones.
pub(super) fn internal(codes: &[(u8, u8)]) -> Vec<(u8, u8)> {
    codes
        .iter()
        .flat_map(|&(token, len)| {
            let (first, extra) = TOKENS[usize::from(token)];
            (0..1 << extra).map(move |n| (first + n, len + extra))
        })
        .collect()
}

/// `tokens`, whose codes share their first `depth` bits, by the next `bits`.
/// A token with a shorter code would fill several; there must be none.
pub(super) fn subtrees(
    tokens: &[(u8, u8)],
    depth: u8,
    bits: u8,
) -> impl Iterator<Item = &[(u8, u8)]> {
    let level = depth + bits;
    tokens.chunk_by({
        // How much of the current subtree its tokens have filled, of 2^32.
        let mut filled = 0u64;
        move |&(_, len), _| {
            filled += 1 << (32 - (len - level));
            if filled == 1 << 32 {
                filled = 0;
            }
            filled != 0
        }
    })
}

/// Tokens and their code lengths, in code order, as a packed tree.
pub(super) fn pack(tokens: &[(u8, u8)]) -> Vec<i16> {
    fn node(tokens: &[(u8, u8)], depth: u8, out: &mut Vec<i16>) -> i16 {
        let at = out.len();
        let bits = tokens.iter().map(|&(_, len)| len).min().unwrap() - depth;
        out.push(i16::from(bits));
        out.resize(at + 1 + (1 << bits), 0);
        for (slot, children) in subtrees(tokens, depth, bits).enumerate() {
            out[at + 1 + slot] = match *children {
                [(token, _)] => -(i16::from(bits) << 8 | i16::from(token)),
                _ => node(children, depth + bits, out),
            };
        }
        at as i16
    }
    let mut out = Vec::new();
    if let [(token, 0)] = *tokens {
        // Every code is this token, and takes no bits.
        return vec![1, -i16::from(token), -i16::from(token)];
    }
    node(tokens, 0, &mut out);
    out
}

struct Binding {
    build: Build,
    live: bool,
    create: Entry,
    packet: Entry,
    free: Option<Entry>,
    /// The code whose change ends native decoding.
    snapshots: Vec<Body>,
}
struct Instance {
    binding: usize,
    decoder: RunAhead<Decoder>,
    verify: Option<Decoder>,
    source: Option<Source>,
    next_packetno: Option<i64>,
    uploads: [Vec<u8>; 3],
    published: bool,
    /// Whether the native decoder has taken a packet.
    started: bool,
    /// The guest's decoder after its creation, if an unknown control function
    /// may change it.
    shared: Option<Vec<u8>>,
    /// Why the guest's decoder takes over at the next key frame.
    leaving: Option<&'static str>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Control {
    pub state: State,
    pub stripe: [u8; 8],
}

pub(super) struct Stage {
    pub result: i32,
    pub state: State,
    pub frame: Frame,
}

impl Staging for Decoder {
    type Input = Packet;
    type Control = Control;
    type Stage = Stage;

    fn stage(&mut self, input: &Packet, control: &mut Control) -> Stage {
        let result = decode_packet(self, input, false, &mut control.state);
        Stage {
            result,
            state: control.state,
            frame: self.snapshot(),
        }
    }

    fn restore(&mut self, committed: &Stage) {
        self.restore(&committed.frame);
    }
}

/// Stage packets ahead of a decoder that has not decoded any.
pub(super) fn run_ahead(decoder: Decoder) -> RunAhead<Decoder> {
    let initial = Stage {
        result: 0,
        state: State::default(),
        frame: decoder.snapshot(),
    };
    RunAhead::new(decoder, initial)
}

impl Instance {
    fn new(binding: usize, decoder: Decoder, verify: Option<Decoder>) -> Self {
        Self {
            binding,
            decoder: run_ahead(decoder),
            verify,
            source: None,
            next_packetno: None,
            uploads: std::array::from_fn(|_| Vec::new()),
            published: false,
            started: false,
            shared: None,
            leaving: None,
        }
    }
}
struct Provider {
    mode: Mode,
    bindings: Vec<Binding>,
    decoders: BTreeMap<u32, Instance>,
    stats: Stats,
    file_counts: Arc<run_ahead::FileCounts>,
}

pub(super) fn stats(ext: &Ext) -> Stats {
    if let Some(stats) = super::theora64::stats(ext) {
        return stats;
    }
    ext.try_get::<Provider>().map_or_else(Stats::default, |p| {
        let mut stats = p.stats.clone();
        stats.run_ahead.predicted += p.file_counts.predicted.load(Ordering::Relaxed);
        stats.run_ahead.readahead_packets = p.file_counts.readahead_packets.load(Ordering::Relaxed);
        stats
    })
}

pub(super) fn run_ahead_stats(ext: &mut Ext) -> &mut run_ahead::Stats {
    &mut ext.get_mut::<Provider>().stats.run_ahead
}

pub(super) fn install(ext: &mut Ext, mode: Mode) {
    ext.insert(Provider {
        mode,
        bindings: Vec::new(),
        decoders: BTreeMap::new(),
        stats: Stats::default(),
        file_counts: Arc::default(),
    });
}

pub(super) fn host_fn(module: &str, name: &str) -> Option<HostFn> {
    if module != MODULE {
        return None;
    }
    let (name, index) = name.split_once('_')?;
    // The handlers read their arguments where the build passes them.
    let (handler, argc) = match name {
        "create" => (create as adv_machine::Handler, 0),
        "packet" => (packet as adv_machine::Handler, 0),
        "free" => (free as adv_machine::Handler, 0),
        _ => return None,
    };
    Some(HostFn {
        conv: Conv::Cdecl { argc },
        handler,
        data: index.parse().ok()?,
        leaf: None,
        trace: false,
        guest: None,
    })
}

/// A decoder library the native one can replace, and its code.
pub(super) struct Recognized {
    build: Build,
    snapshots: Vec<Body>,
}

/// `creator` learns of each function that creates a decoder before its proof.
// spec: CODEC-MAP-1, CODEC-PROOF-1
pub(super) fn recognize(
    image: &Image,
    creator: &mut dyn FnMut(Body),
) -> Result<Option<Recognized>, String> {
    let body = |function: &Function| (function.entry, function.bytes.clone());
    let found = theora_proof::recognize(image, &mut |found| creator(body(found.function())));
    if let Some(build) = found {
        let functions = [
            Some(build.create.function()),
            Some(&build.packet),
            build.free.as_ref(),
        ];
        let snapshots = functions.into_iter().flatten().map(body).collect();
        return Ok(Some(Recognized { build, snapshots }));
    }
    let ranges: Vec<_> = image
        .code
        .iter()
        .map(|range| ExecutableRange {
            start: range.start,
            len: range.end - range.start,
        })
        .collect();
    recognize_family(&ranges, &Family::parse(FAMILY)?, &mut |address, len| {
        let mut bytes = vec![0; len];
        image.read(address, &mut bytes).then_some(bytes)
    })
}

fn recognize_family(
    ranges: &[ExecutableRange],
    family: &Family,
    read: &mut dyn FnMut(u32, usize) -> Option<Vec<u8>>,
) -> Result<Option<Recognized>, String> {
    let Some(library) = family.scan(ranges, &mut |address, len| read(address, len)) else {
        return Ok(None);
    };
    let field = |name: &str| {
        let missing = || format!("missing Theora layout field {name}");
        library.layout.get(name).copied().ok_or_else(missing)
    };
    let function = |name: &str, places: &[Place]| {
        let entry = library.hooks[name].0;
        let (_, bytes) = library
            .snapshots
            .iter()
            .find(|(address, _)| *address == entry)
            .expect("verified hook body");
        Function {
            entry,
            bytes: bytes.clone(),
            places: places.to_vec(),
        }
    };
    let build = Build {
        create: Creator::Init(function("init", &[Place::Ecx, Place::Edx, Place::Stack(0)])),
        packet: function("packet", &[Place::Ecx, Place::Edx, Place::Stack(0)]),
        free: Some(function("clear", &[Place::Ecx])),
        control: Some(ControlFields {
            pp_level: field("pp_level")?,
            stripe: field("stripe")?,
        }),
        trees: Trees::Packed,
        counts_from_one: true,
        starts_gray: true,
        legacy: Legacy::default(),
        filters: true,
        fields: Fields {
            planes: field("ref_planes")?,
            output: field("output")?,
            counters: field("keyframe")?,
        },
        size: field("init_bytes")?,
    };
    Ok(Some(Recognized {
        build,
        snapshots: library.snapshots,
    }))
}

pub(super) fn bind(e: &mut Env<'_>, found: Recognized) -> Result<(), String> {
    let Recognized { build, snapshots } = found;
    if !snapshots.iter().all(|body| unchanged(e, body)) {
        return Err("Theora changed before its recognition ended".into());
    }
    let index = e.ext.get::<Provider>().bindings.len();
    let functions = [
        ("create", Some(build.create.function())),
        ("packet", Some(&build.packet)),
        ("free", build.free.as_ref()),
    ];
    let mut hooks = Vec::new();
    for (name, function) in functions {
        let Some(function) = function else { continue };
        let name = format!("{name}_{index}");
        let (entry, bytes) = (function.entry, &function.bytes);
        let prefix = movable_prefix(bytes).ok_or("Theora function starts with a branch")?;
        let hook = super::entry(e.cpu, e.sys, MODULE, &name, entry, prefix, bytes)?;
        hooks.push((hook, bytes));
    }
    // Publish the redirects together, after every trampoline exists.
    for (hook, bytes) in &hooks {
        super::redirect(e.sys, hook, bytes);
        super::retranslate(e.cpu, hook.entry)?;
    }
    let mut hooks = hooks.into_iter().map(|(hook, _)| hook);
    let (create, packet, free) = (hooks.next().unwrap(), hooks.next().unwrap(), hooks.next());
    let provider = e.ext.get_mut::<Provider>();
    provider.bindings.push(Binding {
        build,
        live: true,
        create,
        packet,
        free,
        snapshots,
    });
    provider.stats.installed += 1;
    Ok(())
}

/// The length of the first instruction, if it runs the same anywhere.
fn movable_prefix(code: &[u8]) -> Option<usize> {
    let first = iced_x86::Decoder::new(32, code, iced_x86::DecoderOptions::NONE).decode();
    (first.flow_control() == iced_x86::FlowControl::Next).then(|| first.len())
}

pub(super) fn forget(ext: &mut Ext, base: u32, size: u32) {
    let provider = ext.get_mut::<Provider>();
    for binding in &mut provider.bindings {
        if binding.create.entry >= base
            && u64::from(binding.create.entry) < u64::from(base) + u64::from(size)
        {
            binding.live = false;
        }
    }
    provider.decoders.retain(|_, instance| {
        let live = provider.bindings[instance.binding].live;
        if !live {
            instance.decoder.invalidate(&mut provider.stats.run_ahead);
        }
        live
    });
}

pub(super) fn invalidate_sources(ext: &mut Ext, invalid: impl Fn(Source) -> bool) {
    let provider = ext.get_mut::<Provider>();
    for instance in provider.decoders.values_mut() {
        if instance.source.is_some_and(&invalid) {
            instance.decoder.invalidate(&mut provider.stats.run_ahead);
            instance.source = None;
        }
    }
}

fn original(e: &mut Env<'_>, target: u32) -> Outcome {
    match e.checkpoint() {
        Ok(mut cp) => {
            cp.state.eip = target;
            Outcome::ResumeExecution(cp)
        }
        Err(error) => Outcome::Fail(error.to_string()),
    }
}
fn index(e: &Env<'_>) -> usize {
    e.sys.thunks.get(e.thunk).f.data as usize
}
/// The values of `function`'s arguments at its entry.
fn arguments<const N: usize>(e: &Env<'_>, function: &Function) -> Result<[u32; N], String> {
    let mut values = [0; N];
    for (value, &place) in values.iter_mut().zip(&function.places) {
        *value = match place {
            Place::Stack(n) => e.cpu.arg(n.into()).map_err(|e| e.to_string())?,
            Place::Eax => e.cpu.reg(Reg::Eax),
            Place::Ecx => e.cpu.reg(Reg::Ecx),
            Place::Edx => e.cpu.reg(Reg::Edx),
        };
    }
    Ok(values)
}

/// The stack arguments of a call that keeps the caller's registers.
fn stack_words(function: &Function, arguments: &[u32]) -> Vec<u32> {
    let mut words: Vec<_> = function
        .places
        .iter()
        .zip(arguments)
        .filter_map(|(place, &value)| match place {
            Place::Stack(n) => Some((*n, value)),
            Place::Eax | Place::Ecx | Place::Edx => None,
        })
        .collect();
    words.sort_unstable();
    words.into_iter().map(|(_, value)| value).collect()
}

fn free(e: &mut Env<'_>) -> Outcome {
    let index = index(e);
    let binding = &e.ext.get::<Provider>().bindings[index];
    if !binding.live {
        return Outcome::Fail("Theora binding image was retired".into());
    }
    let (Some(function), Some(hook)) = (&binding.build.free, &binding.free) else {
        return Outcome::Fail("no Theora release function".into());
    };
    let target = hook.original;
    let Ok([address]) = arguments(e, function) else {
        return Outcome::Fail("unreadable Theora release".into());
    };
    remove_decoder(e.ext.get_mut::<Provider>(), address);
    original(e, target)
}

fn remove_decoder(provider: &mut Provider, address: u32) {
    if let Some(mut instance) = provider.decoders.remove(&address) {
        instance.decoder.invalidate(&mut provider.stats.run_ahead);
    }
}

fn read(cpu: &dyn Guest, address: u32, len: usize) -> Result<Vec<u8>, String> {
    let mut bytes = vec![0; len];
    cpu.read(address, &mut bytes).map_err(|e| e.to_string())?;
    Ok(bytes)
}
pub(super) fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}
/// The most DCT tokens, internal ones, that a tree can hold.
const INTERNAL_TOKENS: u8 = 92;

/// A tree of linked nodes as a packed one.
fn linked_tree(cpu: &dyn Guest, root: u32, trees: Trees) -> Result<Vec<i16>, String> {
    fn walk(
        cpu: &dyn Guest,
        node: u32,
        depth: u8,
        limit: u8,
        out: &mut Vec<(u8, u8)>,
    ) -> Result<(), String> {
        let header = read(cpu, node, 4)?;
        let (bits, token) = (header[0], header[1]);
        if bits == 0 {
            if token >= limit {
                return Err("invalid Huffman token".into());
            }
            out.push((token, depth));
            return Ok(());
        }
        // A complete code for the tokens has no longer word, nor more leaves.
        if bits > 7 || depth + bits > 32 {
            return Err("invalid Huffman tree width".into());
        }
        let children = read(cpu, node + 4, 4 << bits)?;
        let mut slot = 0;
        while slot < 1usize << bits {
            let child = word(&children, slot * 4);
            let [inner, _, used, _] = read(cpu, child, 4)?[..] else {
                unreachable!("four bytes")
            };
            // A short code fills every slot that starts with it.
            if used == 0 || used > bits || inner != 0 && used != bits {
                return Err("invalid Huffman tree".into());
            }
            let span = 1 << (bits - used);
            let filled =
                (slot..slot + span).all(|n| n < 1 << bits && word(&children, n * 4) == child);
            if !slot.is_multiple_of(span) || !filled || out.len() >= usize::from(limit) {
                return Err("invalid Huffman tree".into());
            }
            walk(cpu, child, depth + used, limit, out)?;
            slot += span;
        }
        Ok(())
    }
    let mut tokens = Vec::new();
    if trees == Trees::RawNodes {
        walk(cpu, root, 0, TOKENS.len() as u8, &mut tokens)?;
        tokens = internal(&tokens);
        if tokens.iter().any(|&(_, len)| len > 32) {
            return Err("Huffman code too long".into());
        }
    } else {
        walk(cpu, root, 0, INTERNAL_TOKENS, &mut tokens)?;
    }
    Ok(pack(&tokens))
}

fn setup(
    cpu: &dyn Guest,
    info: u32,
    address: u32,
    trees: Trees,
    legacy: Legacy,
) -> Result<Setup, String> {
    read_setup(
        u64::from(info),
        u64::from(address),
        4,
        (trees != Trees::Packed).then_some((cpu, trees)),
        legacy,
        |at, len| {
            read(
                cpu,
                at.try_into().map_err(|_| "Theora address overflow")?,
                len,
            )
        },
    )
}

pub(super) fn read_setup(
    info: u64,
    address: u64,
    width: usize,
    linked: Option<(&dyn Guest, Trees)>,
    legacy: Legacy,
    read: impl Fn(u64, usize) -> Result<Vec<u8>, String>,
) -> Result<Setup, String> {
    // The 80 tree pointers precede the fixed-width quantization tables.
    // Each range has a count, pointer alignment, and two pointers.
    let quant = 80 * width;
    let raw = read(address, quant + 320 + 6 * 3 * width)?;
    let pointer = |at: usize| match width {
        4 => u64::from(word(&raw, at)),
        _ => u64::from_le_bytes(raw[at..at + 8].try_into().unwrap()),
    };
    let huffman = (0..80)
        .map(|i| {
            let address = pointer(i * width);
            if let Some((cpu, trees)) = linked {
                return linked_tree(cpu, address as u32, trees);
            }
            let node = |at: usize| {
                address
                    .checked_add(at as u64 * 2)
                    .ok_or("Theora address overflow")
            };
            let mut pending = vec![0usize];
            let mut visited = BTreeSet::new();
            let mut length = 0;
            while let Some(at) = pending.pop() {
                if !visited.insert(at) {
                    return Err("cyclic Huffman tree".into());
                }
                let bits = i16::from_le_bytes(read(node(at)?, 2)?.try_into().unwrap());
                if !(0..=15).contains(&bits) {
                    return Err("invalid Huffman tree width".into());
                }
                let count = 1usize << bits;
                let end = at + 1 + count;
                if end > 32768 {
                    return Err("Huffman tree exceeds 16-bit indices".into());
                }
                length = length.max(end);
                let children = read(node(at + 1)?, count * 2)?;
                let mut i = 0;
                while i < count {
                    let child = i16::from_le_bytes(children[i * 2..i * 2 + 2].try_into().unwrap());
                    if child > 0 {
                        pending.push(child as usize);
                        i += 1;
                    } else {
                        let used = -(i32::from(child)) >> 8;
                        if used > i32::from(bits) {
                            return Err("invalid Huffman leaf".into());
                        }
                        i += 1usize << (i32::from(bits) - used);
                    }
                }
            }
            Ok(read(address, length * 2)?
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes(*b))
                .collect::<Vec<_>>())
        })
        .collect::<Result<Vec<_>, String>>()?;
    let ranges = (0..6)
        .map(|i| {
            let at = quant + 320 + i * 3 * width;
            let count = word(&raw, at) as usize;
            if !(1..=63).contains(&count) {
                return Err("invalid quantization ranges".into());
            }
            let sizes = read(pointer(at + width), count * 4)?
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| i32::from_le_bytes(*b))
                .collect::<Vec<_>>();
            if sizes.iter().any(|&n| n <= 0)
                || sizes.iter().map(|&n| i64::from(n)).sum::<i64>() != 63
            {
                return Err("invalid quantization sizes".into());
            }
            Ok((sizes, read(pointer(at + 2 * width), (count + 1) * 64)?))
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(Setup {
        info: read(info, 64)?
            .try_into()
            .map_err(|_| "unsupported Theora info size")?,
        huffman: huffman.try_into().ok().unwrap(),
        dc_scale: std::array::from_fn(|i| {
            u16::from_le_bytes(raw[quant + i * 2..quant + 2 + i * 2].try_into().unwrap())
        }),
        ac_scale: std::array::from_fn(|i| {
            u16::from_le_bytes(
                raw[quant + 128 + i * 2..quant + 130 + i * 2]
                    .try_into()
                    .unwrap(),
            )
        }),
        loop_filter_limits: raw[quant + 256..quant + 320].try_into().unwrap(),
        ranges: ranges.try_into().ok().unwrap(),
        legacy,
    })
}
// spec: CODEC-CALL-2
fn create(e: &mut Env<'_>) -> Outcome {
    let index = index(e);
    let provider = e.ext.get::<Provider>();
    let binding = &provider.bindings[index];
    if !binding.live {
        return Outcome::Fail("Theora binding image was retired".into());
    }
    let mode = provider.mode;
    let target = binding.create.original;
    let build = &binding.build;
    let (trees, legacy, counts_from_one) = (build.trees, build.legacy, build.counts_from_one);
    let read = match &build.create {
        Creator::Alloc(function) => arguments(e, function).map(|[info, tables]| {
            let words = stack_words(function, &[info, tables]);
            (None, info, tables, words)
        }),
        Creator::Init(function) => arguments(e, function).map(|[decoder, info, tables]| {
            let words = stack_words(function, &[decoder, info, tables]);
            (Some(decoder), info, tables, words)
        }),
    };
    let Ok((given, info, tables, words)) = read else {
        return Outcome::Fail("unreadable Theora initialization".into());
    };
    let native = setup(e.cpu, info, tables, trees, legacy).and_then(|mut setup| {
        if !counts_from_one {
            // Only the revision decides how the native decoder counts.
            setup.info[2] = 0;
        }
        let decoder = Decoder::with_run_ahead(&setup)?;
        let verify = (mode == Mode::Verify)
            .then(|| Decoder::new(&setup))
            .transpose()?;
        Ok((decoder, verify))
    });
    // The guest's decoder keeps what other public functions read, its output
    // storage included; its tables and references stay unused.
    Outcome::call(target, words, move |e, result| {
        let result = result.value();
        let address = given.unwrap_or(result);
        let created = if given.is_some() {
            result == 0
        } else {
            result != 0
        };
        let provider = e.ext.get_mut::<Provider>();
        remove_decoder(provider, address);
        if !created {
            return Outcome::Return(result);
        }
        match native {
            Ok((native, verify)) => {
                let build = &provider.bindings[index].build;
                let mut instance = Instance::new(index, native, verify);
                if build.control.is_none() {
                    match shared_state(e.cpu, address, build) {
                        Ok(bytes) => instance.shared = Some(bytes),
                        Err(error) => return Outcome::Fail(error),
                    }
                }
                provider.decoders.insert(address, instance);
                provider.stats.initialized += 1;
            }
            Err(reason) => provider.stats.reason = Some(reason),
        }
        Outcome::Return(result)
    })
}

/// The decoder without what its creation may set late or a packet sets.
fn shared_state(cpu: &dyn Guest, address: u32, build: &Build) -> Result<Vec<u8>, String> {
    let mut bytes = read(cpu, address, build.size as usize)?;
    let counters = build.fields.counters as usize;
    bytes[counters..counters + 24].fill(0);
    let output = build.fields.output as usize;
    bytes[output..output + 48].fill(0);
    Ok(bytes)
}

/// What the guest may change between packets, and the last frame's type.
fn control(
    cpu: &dyn Guest,
    address: u32,
    build: &Build,
    frame_type: u8,
) -> Result<Control, String> {
    let counters = read(cpu, address + build.fields.counters, 24)?;
    let counter = |n: usize| i64::from_le_bytes(counters[n * 8..n * 8 + 8].try_into().unwrap());
    let (pp_level, stripe) = match build.control {
        Some(fields) => (
            cpu.read_u32(address + fields.pp_level)
                .map_err(|e| e.to_string())? as i32,
            read(cpu, address + fields.stripe, 8)?.try_into().unwrap(),
        ),
        None => (0, [0; 8]),
    };
    Ok(Control {
        state: State {
            keyframe_num: counter(0),
            curframe_num: counter(1),
            granpos: counter(2),
            frame_type,
            pp_level,
        },
        stripe,
    })
}
fn packet(e: &mut Env<'_>) -> Outcome {
    let index = index(e);
    if !e.ext.get::<Provider>().bindings[index].live {
        return Outcome::Fail("Theora binding image was retired".into());
    }
    let binding = &e.ext.get::<Provider>().bindings[index];
    let target = binding.packet.original;
    let Ok([address, op, granpos_out]) = arguments(e, &binding.build.packet) else {
        return Outcome::Fail("unreadable Theora packet call".into());
    };
    if op == 0 {
        let provider = e.ext.get_mut::<Provider>();
        if let Some(instance) = provider.decoders.get_mut(&address) {
            instance.decoder.invalidate(&mut provider.stats.run_ahead);
        }
        return Outcome::Return((-1i32) as u32);
    }
    let provider = e.ext.get_mut::<Provider>();
    let Some(instance) = provider.decoders.get_mut(&address) else {
        return original(e, target);
    };
    let build = &provider.bindings[index].build;
    if let Some(reason) = leaves(e.cpu, build, provider.mode, address, op, instance) {
        remove_decoder(provider, address);
        provider.stats.reason = Some(reason.into());
        return original(e, target);
    }
    match decode(e, index, [address, op, granpos_out], target, None) {
        Ok(outcome) => outcome,
        Err(error) => Outcome::Fail(format!("Theora: {error}")),
    }
}
/// Why the guest's own decoder takes over from the packet `op` on. It has
/// decoded nothing, so it can do so at the first packet or at a key frame,
/// which depends on no other. Until that, what it cannot leave to the native
/// decoder has no effect: filters turned on wait for a key frame as well.
fn leaves(
    cpu: &dyn Guest,
    build: &Build,
    mode: Mode,
    address: u32,
    op: u32,
    instance: &mut Instance,
) -> Option<&'static str> {
    let first = !std::mem::replace(&mut instance.started, true);
    // In verify mode the guest's decoder changes its own state.
    if (first || mode == Mode::Native)
        && let Some(before) = &instance.shared
        && shared_state(cpu, address, build).as_ref() != Ok(before)
    {
        instance.leaving = Some("unknown Theora control");
    }
    let filtered = !build.filters
        && build.control.is_some_and(|control| {
            let level = cpu.read_u32(address + control.pp_level);
            level.is_ok_and(|level| level != 0)
        });
    let reason = match instance.leaving {
        None if filtered => Some("Theora filters of an old release"),
        reason => reason,
    };
    if !first && reason.is_none() {
        return None;
    }
    let key = starts_with_key(cpu, op);
    if first && !key && !build.starts_gray {
        return Some("Theora stream without a first key frame");
    }
    reason.filter(|_| first || key)
}
/// Whether the packet `op` describes is a key frame: its first two bits are clear.
fn starts_with_key(cpu: &dyn Guest, op: u32) -> bool {
    ogg::packet32(cpu, op).is_ok_and(|packet| packet.bytes.first().is_some_and(|&b| b & 0xc0 == 0))
}
pub(super) fn decode_packet(
    decoder: &mut Decoder,
    packet: &Packet,
    striped: bool,
    state: &mut State,
) -> i32 {
    decoder.decode(
        &packet.bytes,
        packet.packetno,
        packet.granulepos,
        packet.eos != 0,
        striped,
        state,
    )
}

pub(super) fn paired(ext: &Ext, source: Source) -> Vec<u32> {
    ext.get::<Provider>()
        .decoders
        .iter()
        .filter_map(|(&address, instance)| (instance.source == Some(source)).then_some(address))
        .collect()
}

pub(super) fn page_buffered(e: &mut Env<'_>, address: u32, source: Source) {
    if e.ext
        .get::<Provider>()
        .decoders
        .get(&address)
        .is_some_and(|instance| instance.source == Some(source))
    {
        predict(e, address, false);
    }
}

fn packet_finished(e: &mut Env<'_>, address: u32, packetno: i64) {
    e.ext
        .get_mut::<Provider>()
        .decoders
        .get_mut(&address)
        .unwrap()
        .next_packetno = Some(packetno.wrapping_add(1));
    predict(e, address, true);
}

fn predict(e: &mut Env<'_>, address: u32, count_miss: bool) {
    if e.ext
        .get_mut::<Provider>()
        .decoders
        .get_mut(&address)
        .unwrap()
        .decoder
        .refill_file(RUN_AHEAD_DEPTH)
    {
        return;
    }
    let provider = e.ext.get::<Provider>();
    let instance = &provider.decoders[&address];
    if instance.decoder.has_predictions() {
        return;
    }
    let build = &provider.bindings[instance.binding].build;
    let frame_type = instance.decoder.committed().state.frame_type;
    let control = control(e.cpu, address, build, frame_type);
    let callback = control
        .as_ref()
        .is_ok_and(|control| word(&control.stripe, 4) != 0);
    let (packets, tail) = instance
        .source
        .zip(instance.next_packetno)
        .filter(|_| !callback && control.is_ok())
        .map_or_else(Default::default, |(source, next)| {
            ogg::predict(e.cpu, e.ext, source, next, RUN_AHEAD_DEPTH)
        });
    let provider = e.ext.get_mut::<Provider>();
    let stats = &mut provider.stats.run_ahead;
    let predicted = control.is_ok_and(|control| {
        let decoder = &mut provider.decoders.get_mut(&address).unwrap().decoder;
        if let Some(mut tail) = tail {
            let mut packets = packets.into_iter();
            decoder.predict_file(
                control,
                RUN_AHEAD_DEPTH,
                move || {
                    packets
                        .next()
                        .map(|p| (p, false))
                        .or_else(|| tail.next().map(|p| (p, true)))
                },
                Arc::clone(&provider.file_counts),
                stats,
            )
        } else {
            decoder.predict(control, RUN_AHEAD_DEPTH, |_| packets, stats)
        }
    });
    if count_miss && !predicted {
        stats.no_prediction += 1;
        stats.no_prediction_callback += u64::from(callback);
    }
}

fn decode(
    e: &mut Env<'_>,
    index: usize,
    arguments: [u32; 3],
    target: u32,
    saved: Option<Packet>,
) -> Result<Outcome, String> {
    let [address, op, granpos_out] = arguments;
    e.cpu.quiesce_memory();
    let binding = &e.ext.get::<Provider>().bindings[index];
    if !binding.snapshots.iter().all(|(a, b)| {
        if let Some(current) = e.cpu.shared_bytes(*a, b.len()) {
            current == b
        } else {
            read(e.cpu, *a, b.len()).is_ok_and(|current| current == *b)
        }
    }) {
        return Err("admitted library changed during decoding".into());
    }
    let fields = binding.build.fields;
    let observation = saved.is_none().then(|| ogg::take(e.ext, op)).flatten();
    if let Some((source, true)) = observation {
        ogg::locate_page(e.ext, source);
    }
    let packet = match saved {
        Some(packet) => packet,
        None => ogg::packet32(e.cpu, op)?,
    };
    let provider = e.ext.get::<Provider>();
    let frame_type = provider.decoders[&address]
        .decoder
        .committed()
        .state
        .frame_type;
    let control = control(e.cpu, address, &provider.bindings[index].build, frame_type)?;
    let Control { mut state, stripe } = control;
    let callback = word(&stripe, 4) != 0;
    let started = Instant::now();
    let provider = e.ext.get_mut::<Provider>();
    let instance = provider.decoders.get_mut(&address).unwrap();
    let mode = provider.mode;
    let stats = &mut provider.stats;
    if let Some((source, advanced)) = observation {
        let source = advanced.then_some(source);
        if instance.source.is_some() && instance.source != source {
            instance.decoder.invalidate(&mut stats.run_ahead);
        }
        instance.source = source;
    }
    let hit = instance
        .decoder
        .try_commit(&packet, &control, &mut stats.run_ahead);
    let (result, rows) = if hit {
        let committed = instance.decoder.committed();
        state = committed.state;
        (committed.result, None)
    } else {
        let decoder = instance.decoder.decoder(&mut stats.run_ahead);
        let result = decode_packet(
            decoder,
            &packet,
            mode == Mode::Native && callback,
            &mut state,
        );
        if result == 2 {
            (result, Some(decoder.stripe()))
        } else {
            let frame = decoder.snapshot();
            instance.decoder.publish(Stage {
                result,
                state,
                frame,
            });
            (result, None)
        }
    };
    stats.decode_ns += started.elapsed().as_nanos() as u64;
    stats.frames += u64::from(result != 2);
    if mode == Mode::Verify {
        let frame = &instance.decoder.committed().frame;
        let planes = if result >= 0 {
            frame.output().as_ref().map(tight_planes).transpose()?
        } else {
            None
        };
        if let Some(sync) = &mut instance.verify {
            let mut sync_state = control.state;
            let sync_result = decode_packet(sync, &packet, false, &mut sync_state);
            if hit {
                stats.state_mismatches += u64::from(
                    sync_result != result || sync_state != state || !frame.references_match(sync),
                );
                if result >= 0 {
                    match (planes.as_ref(), sync.planes()) {
                        (Some(planes), Some(expected)) => {
                            for ((width, height, bytes), expected) in planes.iter().zip(expected) {
                                stats.state_mismatches += u64::from(
                                    (*width, *height) != (expected.width, expected.height),
                                );
                                compare_bytes(stats, bytes, &expected.data);
                            }
                        }
                        (None, None) => {}
                        _ => stats.state_mismatches += 1,
                    }
                }
            }
        }
        let words = stack_words(&provider.bindings[index].build.packet, &arguments);
        return Ok(Outcome::call(target, words, move |e, resume| {
            let comparison = (|| -> Result<(), String> {
                let build = &e.ext.get::<Provider>().bindings[index].build;
                // Where the guest keeps the frame type is unknown.
                let actual = self::control(e.cpu, address, build, state.frame_type)?.state;
                let actual_granpos = if result >= 0 && granpos_out != 0 {
                    let mut bytes = [0; 8];
                    e.cpu
                        .read(granpos_out, &mut bytes)
                        .map_err(|err| err.to_string())?;
                    i64::from_le_bytes(bytes)
                } else {
                    state.granpos
                };
                let provider = e.ext.get_mut::<Provider>();
                provider.stats.state_mismatches += u64::from(
                    resume.value() != result as u32
                        || actual_granpos != state.granpos
                        || actual != state,
                );
                if let Some(planes) = planes {
                    let descriptors = read(e.cpu, address + fields.output, 48)?;
                    for (i, (width, height, bytes)) in planes.into_iter().enumerate() {
                        let stride = word(&descriptors, i * 16 + 8) as i32;
                        let pointer = word(&descriptors, i * 16 + 12);
                        if word(&descriptors, i * 16) as usize != width
                            || word(&descriptors, i * 16 + 4) as usize != height
                        {
                            return Err("verification plane dimensions differ".into());
                        }
                        for y in 0..height {
                            let actual = read(
                                e.cpu,
                                pointer.wrapping_add((y as i32 * stride) as u32),
                                width,
                            )?;
                            let s = &mut e.ext.get_mut::<Provider>().stats;
                            compare_bytes(s, &actual, &bytes[y * width..(y + 1) * width]);
                        }
                    }
                }
                Ok(())
            })();
            if let Err(error) = comparison {
                let stats = &mut e.ext.get_mut::<Provider>().stats;
                stats.state_mismatches += 1;
                stats.reason = Some(error);
            }
            packet_finished(e, address, packet.packetno);
            Outcome::Return(resume.value())
        }));
    }
    if result >= 0 && (result != 1 || !instance.published) {
        let descriptors = read(e.cpu, address + fields.planes, 48)?;
        let output = if rows.is_some() {
            instance.decoder.decoder(&mut stats.run_ahead).output()
        } else {
            instance.decoder.committed().frame.output()
        };
        let planes = output.ok_or("native frame unavailable")?;
        for (i, (width, height)) in planes.dimensions().into_iter().enumerate() {
            let stride = word(&descriptors, i * 16 + 8) as i32;
            let pointer = word(&descriptors, i * 16 + 12);
            if word(&descriptors, i * 16) as usize != width
                || word(&descriptors, i * 16 + 4) as usize != height
            {
                return Err("native plane dimensions differ".into());
            }
            let pitch = stride.unsigned_abs() as usize;
            let size = pitch
                .checked_mul(height - 1)
                .and_then(|n| n.checked_add(width))
                .ok_or("output plane size overflow")?;
            let start = if stride < 0 {
                pointer
                    .checked_sub(
                        ((height - 1) * pitch)
                            .try_into()
                            .map_err(|_| "output plane wraps")?,
                    )
                    .ok_or("output plane wraps")?
            } else {
                pointer
            };
            let length = u32::try_from(size).map_err(|_| "output plane wraps")?;
            if pitch < width
                || !e
                    .cpu
                    .accessible(start, length, adv_cpu::backend::Prot::WRITE)
            {
                return Err("output plane inaccessible".into());
            }
            let output = &mut instance.uploads[i];
            output.resize(size, 0);
            let valid = planes
                .copy_plane(i, output, stride)
                .map_err(str::to_owned)?;
            if !valid.is_empty() {
                let first = valid.start * pitch;
                let end = (valid.end - 1) * pitch + width;
                e.cpu
                    .write(start + first as u32, &output[first..end])
                    .map_err(|e| e.to_string())?;
            }
        }
        e.cpu
            .write(address + fields.output, &descriptors)
            .map_err(|e| e.to_string())?;
        instance.published = true;
    }
    let counters = [state.keyframe_num, state.curframe_num, state.granpos]
        .map(i64::to_le_bytes)
        .concat();
    e.cpu
        .write(address + fields.counters, &counters)
        .map_err(|e| e.to_string())?;
    if result >= 0 && granpos_out != 0 {
        e.cpu
            .write(granpos_out, &state.granpos.to_le_bytes())
            .map_err(|e| e.to_string())?;
    }
    if let Some((first, end)) = rows {
        let mut descriptors = read(e.cpu, address + fields.output, 48)?;
        for i in 0..3 {
            let stride = word(&descriptors, i * 16 + 8) as i32;
            let height = word(&descriptors, i * 16 + 4) as i32;
            let data = word(&descriptors, i * 16 + 12).wrapping_add(((height - 1) * stride) as u32);
            descriptors[i * 16 + 8..i * 16 + 12].copy_from_slice(&(-stride).to_le_bytes());
            descriptors[i * 16 + 12..i * 16 + 16].copy_from_slice(&data.to_le_bytes());
        }
        let scratch = e
            .cpu
            .reg(Reg::Esp)
            .checked_sub(48)
            .ok_or("callback stack wraps")?
            & !15;
        e.cpu
            .write(scratch, &descriptors)
            .map_err(|e| e.to_string())?;
        return Ok(Outcome::call_on_stack(
            word(&stripe, 4),
            vec![word(&stripe, 0), scratch, first as u32, end as u32],
            scratch,
            move |e, _| match decode(e, index, arguments, target, Some(packet)) {
                Ok(outcome) => outcome,
                Err(error) => Outcome::Fail(format!("Theora continuation: {error}")),
            },
        ));
    }
    e.ext.get_mut::<Provider>().stats.native_frames += 1;
    packet_finished(e, address, packet.packetno);
    Ok(Outcome::Return(result as u32))
}

type TightPlanes = [(usize, usize, Vec<u8>); 3];

fn tight_planes(output: &Output<'_>) -> Result<TightPlanes, String> {
    let mut planes = output.dimensions().map(|(w, h)| (w, h, vec![0; w * h]));
    for (i, (width, _, bytes)) in planes.iter_mut().enumerate() {
        output
            .copy_plane(i, bytes, *width as i32)
            .map_err(str::to_owned)?;
    }
    Ok(planes)
}

pub(super) fn compare_bytes(stats: &mut Stats, actual: &[u8], expected: &[u8]) {
    stats.compared_bytes += expected.len() as u64;
    stats.different_bytes += actual.len().abs_diff(expected.len()) as u64
        + actual.iter().zip(expected).filter(|(a, b)| a != b).count() as u64;
}

#[cfg(test)]
#[path = "../../tests/codec/theora.rs"]
pub(super) mod tests;
