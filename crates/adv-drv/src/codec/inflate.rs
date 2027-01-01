//! Recognizes statically linked zlib by its messages and behavior (CODEC-CALL-4).
use super::{
    recognition::{Body, Image, unchanged},
    retranslate,
    sandbox::{Code, Fuel, Place, Random, Sandbox, find},
};
use adv_cpu::body::{Input, Mem, Stop};
use adv_machine::Env;
use adv_nt::native::{
    InflateLayout, STATIC_INFLATE_FAST, TooFar, bind_static, static_inflate_fast,
};

/// What `inflate_fast` reports, in every version since 1.2.0.
const MESSAGES: [&[u8]; 3] = [
    b"invalid literal/length code\0",
    b"invalid distance code\0",
    b"invalid distance too far back\0",
];
/// Longer than any build of `inflate_fast`.
const REACH: u32 = 0x2000;
const BUDGET: u32 = 1 << 20;
/// Several times what the slowest image needs.
const FUEL: u64 = 1 << 24;
/// How many functions before a message may contain its use.
const NEAREST: usize = 32;

/// What a proof learned about one build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Build {
    places: [Place; 2],
    layout: InflateLayout,
    messages: [u32; 3],
}

/// An `inflate_fast` the native body can replace.
pub(super) struct Recognized {
    body: Body,
    build: Build,
}

// spec: CODEC-CALL-4
pub(super) fn bind(e: &mut Env<'_>, found: Vec<Recognized>) -> Result<(), String> {
    let mut result = Ok(());
    for Recognized { body, build } in found {
        // One copy that cannot be bound does not keep the others from it.
        result = result.and(bind_one(e, &body, &build));
    }
    result
}

fn bind_one(e: &mut Env<'_>, body: &Body, build: &Build) -> Result<(), String> {
    if !unchanged(e, body) {
        return Err("zlib changed before its recognition ended".into());
    }
    let (entry, size) = (body.0, body.1.len() as u32);
    let [packed, sane] = build.layout.pack();
    let [stream, start] = build.places.map(|place| {
        Some(match place {
            Place::Stack(n) => Input::Stack(n),
            Place::Eax => Input::Eax,
            Place::Ecx => Input::Ecx,
            Place::Edx => Input::Edx,
        })
    });
    let [a, b, c] = build.messages.map(|message| Some(Input::Const(message)));
    let inputs = [
        stream,
        start,
        a,
        b,
        c,
        Some(Input::Const(packed)),
        Some(Input::Const(sane)),
    ];
    bind_static(
        e.cpu,
        e.sys,
        e.ext,
        STATIC_INFLATE_FAST,
        entry,
        size,
        inputs,
    )?;
    retranslate(e.cpu, entry)
}

/// Every proven `inflate_fast` in the image.
pub(super) fn recognize(image: &Image) -> Vec<Recognized> {
    let mut read = |address, out: &mut [u8]| image.read(address, out);
    let (range, code) = (image.range.clone(), &image.code);
    let messages = find(range.clone(), &MESSAGES, &mut read);
    if messages.iter().any(Vec::is_empty) {
        return Vec::new();
    }
    let code = Code::read(code.iter().cloned(), &mut read);
    let places = code.references(&messages[2]);
    let fuel = Fuel::new(FUEL, &image.cancelled);
    let mut tried = std::collections::BTreeSet::new();
    let mut found = Vec::new();
    for (&place, entries) in places
        .iter()
        .zip(code.entries_before(&places, REACH, NEAREST))
    {
        let containing = entries.into_iter().filter_map(|entry| {
            let body = code.body(entry, REACH)?;
            (((place - entry) as usize) < body.len()).then_some((entry, body))
        });
        for (entry, body) in containing.take(4) {
            if !tried.insert(entry) {
                continue;
            }
            let Ok(mut sandbox) =
                Sandbox::new(range.clone(), DATA as u32, 0, &[], &fuel, &mut read)
            else {
                return found;
            };
            if let Some(build) = prove(&mut sandbox, entry) {
                found.push(Recognized {
                    body: (entry, body.to_vec()),
                    build,
                });
                break;
            }
        }
    }
    found
}

// The data a proof passes, relative to the sandbox's own memory.
const STREAM: usize = 0;
const LITERALS: usize = 0x100;
const DISTANCES: usize = 0xa00;
const STATE: usize = 0x1000;
const INPUT: usize = 0x4000;
const OUTPUT: usize = 0x5000;
const WINDOW: usize = 0x8000;
const DATA: usize = 0x1_0000;
const LITERAL_BITS: u32 = 9;
const DISTANCE_BITS: u32 = 6;
/// No version's mode.
const MODE: u32 = 0x7f;

/// One batch: the sandbox's data before the call and the `start` argument.
struct Case {
    bytes: Vec<u8>,
    start: u32,
    /// The batch may end for want of input.
    short: bool,
}

/// What a batch decodes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    EndOfBlock,
    BadLiteral,
    BadDistance,
    TooFar,
    /// Random tables, input, history and window.
    Random,
}

fn put(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}
fn get(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// zlib's table entry: operation, code length and value.
fn entry(operation: u32, bits: u32, value: u32) -> u32 {
    operation | bits << 8 | value << 16
}

/// Fills a table whose entries are all valid for some code, though together
/// they belong to none: `leaf` makes the entry for a code of a given length.
fn table(
    random: &mut Random,
    root: u32,
    entries: u32,
    linked: bool,
    leaf: &mut dyn FnMut(&mut Random, u32) -> u32,
) -> Vec<u32> {
    let mut table = Vec::with_capacity(entries as usize);
    for _ in 0..1 << root {
        let bits = (15 - root).min(random.between(1, 6));
        let room = entries - (1 << root);
        table.push(if linked && random.below(4) == 0 {
            entry(
                bits,
                root,
                (1 << root) + random.below(room - (1 << bits) + 1),
            )
        } else {
            let length = random.between(1, root);
            leaf(random, length)
        });
    }
    if linked {
        while table.len() < entries as usize {
            let length = random.between(1, 15 - root);
            table.push(leaf(random, length));
        }
    }
    table
}

fn case(kind: Kind, index: u32, layout: InflateLayout, base: u32) -> Case {
    let mut random = Random(0x9e37_79b9 ^ (index + 1).wrapping_mul(0x0101_6b55));
    let mut bytes: Vec<u8> = (0..DATA / 4)
        .flat_map(|_| random.next().to_le_bytes())
        .collect();
    let plain = kind != Kind::Random;
    let address = |at: usize| base + at as u32;
    let wsize = if plain { 0 } else { 1 << random.between(9, 15) };
    // A window fills before its write position wraps.
    let (have, next) = match index % 4 {
        0 => (wsize, random.below(wsize.max(1))),
        1 => (wsize, 0),
        _ => {
            let have = random.below(wsize.max(1));
            (have, have)
        }
    };
    // The assembly version repeats a stale byte when its first match has a
    // distance of 1 into the window. The body decodes that one correctly.
    let prefix = if plain { 0 } else { random.between(1, 0x700) };
    let sane = plain || index & 4 == 0;
    if !plain && index & 8 == 0 {
        // Any other word of the state must not matter, whether zero or not.
        // While modes are learned, `sane` may lie at another offset, not zero.
        bytes[STATE..INPUT].fill(0);
    }
    // Without the check a copy may start anywhere in the window, not before it.
    let furthest = if sane { 32768 } else { wsize };
    let short = !plain && index % 5 == 4;
    let avail_out = if plain {
        0x400
    } else {
        random.between(258, 0x1000)
    };
    let avail_in = if short {
        random.between(6, 300)
    } else {
        0x1000
    };
    let bits = random.below(8);
    let linked = !plain && index & 1 == 0;

    let rare = if index.is_multiple_of(3) { 64 } else { 4096 };
    let near = index & 8 != 0;
    let literals = table(
        &mut random,
        LITERAL_BITS,
        if linked {
            layout.literals()
        } else {
            1 << LITERAL_BITS
        },
        linked,
        &mut |random, bits| match kind {
            Kind::EndOfBlock => entry(96, bits, 0),
            Kind::BadLiteral => entry(64, bits, 0),
            Kind::BadDistance | Kind::TooFar => entry(16, bits, 3),
            Kind::Random => match random.below(rare) {
                0 => entry(96, bits, 0),
                1 => entry(64, bits, 0),
                n if n & 1 == 0 => {
                    let extra = random.below(6);
                    entry(16 | extra, bits, random.between(3, 259 - (1 << extra)))
                }
                _ => entry(0, bits, random.below(256)),
            },
        },
    );
    let distances = table(
        &mut random,
        DISTANCE_BITS,
        if linked { 592 } else { 1 << DISTANCE_BITS },
        linked,
        &mut |random, bits| match kind {
            Kind::BadDistance => entry(64, bits, 0),
            Kind::Random if random.below(rare) == 0 => entry(64, bits, 0),
            Kind::Random => {
                let limit = if near { furthest.min(64) } else { furthest };
                // DEFLATE's codes with extra bits start at a distance of 5.
                let extra = random.below(14).min(limit.ilog2() - 1);
                let least = if extra == 0 { 1 } else { 5 };
                entry(
                    16 | extra,
                    bits,
                    random.between(least, limit + 1 - (1 << extra)),
                )
            }
            _ => entry(16, bits, 0x4000),
        },
    );

    let codes = STATE + layout.codes() as usize;
    let (lcode, dcode) = if linked {
        (codes, codes + 4 * literals.len())
    } else {
        (LITERALS, DISTANCES)
    };
    for (at, table) in [(lcode, literals), (dcode, distances)] {
        for (n, value) in table.into_iter().enumerate() {
            put(&mut bytes, at + 4 * n, value);
        }
    }
    let field = |offset: u32| STATE + (offset - layout.shift) as usize;
    let hold = random.next() & ((1 << bits) - 1);
    for (at, value) in [
        (STREAM, address(INPUT)),
        (STREAM + 4, avail_in),
        (STREAM + 12, address(OUTPUT) + prefix),
        (STREAM + 16, avail_out),
        (STREAM + 28, address(STATE)),
        (STATE + layout.mode() as usize, MODE),
        // The stream's longest distance, which only strict builds check.
        (field(24), if index & 16 == 0 { 32768 } else { 512 }),
        (field(44), wsize),
        (field(48), have),
        (field(52), next),
        (field(56), address(WINDOW)),
        (field(60), hold),
        (field(64), bits),
        (field(80), address(lcode)),
        (field(84), address(dcode)),
        (field(88), LITERAL_BITS),
        (field(92), DISTANCE_BITS),
    ] {
        put(&mut bytes, at, value);
    }
    if let TooFar::Sane(at) = layout.too_far {
        put(&mut bytes, STATE + at as usize, sane.into());
    }
    Case {
        bytes,
        start: avail_out + prefix,
        short,
    }
}

/// The native body's memory: a copy of the sandbox's data.
struct Flat {
    base: u32,
    bytes: Vec<u8>,
}
impl Flat {
    fn pointer(&mut self, at: u32, len: u32, write: bool) -> Result<*mut u8, Stop> {
        let offset = at.wrapping_sub(self.base) as usize;
        if len != 0 && offset.saturating_add(len as usize) > self.bytes.len() {
            return Err(Stop::Fault { address: at, write });
        }
        Ok(self.bytes.as_mut_ptr().wrapping_add(offset))
    }
}
impl Mem for Flat {
    fn input(&mut self, at: u32, len: u32) -> Result<*const u8, Stop> {
        self.pointer(at, len, false).map(<*mut u8>::cast_const)
    }
    fn output(&mut self, at: u32, len: u32) -> Result<*mut u8, Stop> {
        self.pointer(at, len, true)
    }
    fn terminated(&mut self, _: u32, _: u32, _: u32) -> Result<u32, Stop> {
        Err(Stop::Guest)
    }
    fn commit(&mut self) -> Result<(), Stop> {
        Ok(())
    }
}

fn guest(
    sandbox: &mut Sandbox<'_>,
    entry: u32,
    places: [Place; 2],
    case: &Case,
) -> Option<Vec<u8>> {
    let base = sandbox.data();
    sandbox.write(base, &case.bytes).ok()?;
    let arguments = [(places[0], base + STREAM as u32), (places[1], case.start)];
    sandbox
        .call(entry, &arguments, BUDGET)
        .and_then(|_| sandbox.bytes(base, DATA).map(<[u8]>::to_vec).ok())
}

fn native(base: u32, case: &Case, build: &Build) -> Option<Vec<u8>> {
    let mut memory = Flat {
        base,
        bytes: case.bytes.clone(),
    };
    let [packed, sane] = build.layout.pack();
    let [a, b, c] = build.messages;
    static_inflate_fast(
        &mut memory,
        [base + STREAM as u32, case.start, a, b, c, packed, sane],
    )
    .ok()?;
    Some(memory.bytes)
}

/// Whether two batches that ran short of input stopped at two boundaries of
/// the same stream, changing nothing else.
fn same_stream(before: &[u8], a: &[u8], b: &[u8], layout: InflateLayout) -> bool {
    let mode = STATE + layout.mode() as usize;
    let hold = STATE + (60 - layout.shift) as usize;
    let written =
        |bytes: &[u8]| get(bytes, STREAM + 12).wrapping_sub(get(before, STREAM + 12)) as usize;
    let consumed = |bytes: &[u8]| {
        get(bytes, STREAM)
            .wrapping_sub(get(before, STREAM))
            .wrapping_mul(8)
            .wrapping_sub(get(bytes, hold + 4))
    };
    let (shorter, longer) = if written(a) <= written(b) {
        (a, b)
    } else {
        (b, a)
    };
    let (least, most) = (written(shorter), written(longer));
    if most > get(before, STREAM + 16) as usize
        || least == most && (consumed(a) != consumed(b) || get(a, mode) != get(b, mode))
        || least < most && get(shorter, mode) != MODE
        || [a, b].iter().any(|bytes| {
            get(bytes, STREAM + 4).wrapping_add(get(bytes, STREAM))
                != get(before, STREAM + 4).wrapping_add(get(before, STREAM))
                || get(bytes, STREAM + 16) as usize + written(bytes)
                    != get(before, STREAM + 16) as usize
        })
    {
        return false;
    }
    let start = (get(before, STREAM + 12) - get(before, STREAM)) as usize + INPUT;
    let mut longer = longer.to_vec();
    longer[start + least..start + most].copy_from_slice(&before[start + least..start + most]);
    for range in [0..20, 24..28, mode..mode + 4, hold..hold + 8] {
        longer[range.clone()].copy_from_slice(&shorter[range]);
    }
    longer == shorter
}

fn prove(sandbox: &mut Sandbox<'_>, function: u32) -> Option<Build> {
    use Place::{Eax, Ecx, Edx, Stack};
    const PLACES: [[Place; 2]; 9] = [
        [Stack(0), Stack(1)],
        [Ecx, Edx],
        [Ecx, Stack(0)],
        [Eax, Edx],
        [Edx, Stack(0)],
        [Eax, Stack(0)],
        [Edx, Ecx],
        [Stack(0), Ecx],
        [Stack(0), Edx],
    ];
    let base = sandbox.data();
    for shift in [0, 4, 8, 12] {
        for places in PLACES {
            let mut build = Build {
                places,
                layout: InflateLayout {
                    shift,
                    end_of_block: 0,
                    bad_data: 0,
                    too_far: TooFar::Sane(7108 - shift),
                },
                messages: [0; 3],
            };
            let mode = STATE + build.layout.mode() as usize;
            if let Some(build) = learn(sandbox, function, &mut build, mode) {
                for too_far in [
                    TooFar::Sane(7108 - shift),
                    TooFar::Have,
                    TooFar::Window,
                    // Chromium's larger literal tables.
                    TooFar::Sane(9028 - shift),
                    // The first versions with the field had 2048 entries.
                    TooFar::Sane(9524 - shift),
                ] {
                    let mut build = build;
                    build.layout.too_far = too_far;
                    if (0..CASES).all(|index| {
                        let case = case(Kind::Random, index, build.layout, base);
                        agree(sandbox, function, &build, &case)
                    }) {
                        return Some(build);
                    }
                }
                return None;
            }
        }
    }
    None
}

const CASES: u32 = 60;

fn agree(sandbox: &mut Sandbox<'_>, function: u32, build: &Build, case: &Case) -> bool {
    let base = sandbox.data();
    let (Some(mut guest), Some(mut native)) = (
        guest(sandbox, function, build.places, case),
        native(base, case, build),
    ) else {
        return false;
    };
    // Copies may run past the output's end into the room left there.
    for bytes in [&mut guest, &mut native] {
        let end = get(bytes, STREAM + 12).wrapping_sub(base) as usize;
        let room = end..end.saturating_add(get(bytes, STREAM + 16) as usize);
        let (Some(after), Some(before)) = (bytes.get_mut(room.clone()), case.bytes.get(room))
        else {
            return false;
        };
        after.copy_from_slice(before);
    }
    guest == native || case.short && same_stream(&case.bytes, &guest, &native, build.layout)
}

/// Runs one batch for each way a block ends and takes the modes and messages
/// from what the function stores.
fn learn(
    sandbox: &mut Sandbox<'_>,
    function: u32,
    build: &mut Build,
    mode: usize,
) -> Option<Build> {
    let base = sandbox.data();
    for (index, kind) in [
        Kind::EndOfBlock,
        Kind::BadLiteral,
        Kind::BadDistance,
        Kind::TooFar,
    ]
    .into_iter()
    .enumerate()
    {
        let case = case(kind, index as u32, build.layout, base);
        let after = guest(sandbox, function, build.places, &case)?;
        let reached = get(&after, mode);
        if reached == MODE || reached >= 1 << 14 {
            return None;
        }
        if let Some(message) = index.checked_sub(1) {
            let (text, at) = (MESSAGES[message], get(&after, STREAM + 24));
            if sandbox.image(at, text.len())? != text {
                return None;
            }
            build.messages[message] = at;
            build.layout.bad_data = reached;
        } else {
            build.layout.end_of_block = reached;
        }
        if !agree(sandbox, function, build, &case) {
            return None;
        }
    }
    Some(*build)
}

#[cfg(test)]
#[path = "../../tests/codec/inflate.rs"]
mod tests;
