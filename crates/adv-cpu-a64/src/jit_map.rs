//! Opt-in native address maps and resident execution diagnostics for samplers.
//!
//! `ADV_JIT_MAP_DIR` writes `jit-{pid}.tsv` rows for an external sampler,
//! with mode `a64`, or `a64-opt` for a computation's optimized form;
//! `insn-{pid}.tsv` rows with the guest instruction and [`Part`] of every
//! stretch of a unit; and `code-{pid}.bin`, the units' code as placed (before
//! links are patched), concatenated in `jit-{pid}.tsv` row order.
//! Rows are buffered, so writing them costs the translating thread no
//! system call per unit; each run report flushes them.
//! `opt-{pid}.tsv` follows each hot loop from its promotion to the stage
//! that refused it or to its installed optimized form, and records resident
//! cold exits at powers of two and probation demotions. Resident forms count
//! admitted entries for the run report. [`enable_memory`] keeps address maps for an
//! in-process sampler, with the names of the shared stubs. A cleared cache
//! reuses addresses, so attribution takes the newest unit placed before the
//! sample.
// The translator needs these types on every host; native execution records units.
#![cfg_attr(not(native), allow(dead_code))]

use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

static MEMORY: AtomicBool = AtomicBool::new(false);

/// What a stretch of a unit's code does for its guest instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    /// The instruction's inline code.
    Body,
    /// REP string element execution.
    Rep,
    /// Its out-of-line paths: exits, misses, helper calls.
    Cold,
    /// The checks that open an x87 run (A64F-FP-7).
    X87Entry,
    /// An x87 run writing its state back to `CpuState`.
    X87Publish,
    /// x87 arithmetic on 64-bit significands in integers, for precision 64
    /// or operands that are not exact doubles.
    X87Wide,
    /// An SSE operation from clearing FPSR to reading its exceptions back.
    FpStatus,
    /// Dirty MMX and XMM registers written back to `CpuState` (A64-REG-5).
    SimdPublish,
    /// Registers an arrival loads for its merge's entry (A64-REG-5).
    SimdLoad,
    /// The x87 and MXCSR checks before MMX and SSE instructions (A64F-FP-4,
    /// A64F-FP-5).
    SimdGuard,
}

/// Where a stretch starts: byte offset in the unit, guest instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mark {
    pub offset: u32,
    pub eip: u32,
    pub part: Part,
}

/// Where a host address is in translated code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Location {
    /// Guest start of the unit.
    pub unit: u32,
    /// The guest instruction and part, when the unit recorded marks.
    pub eip: Option<u32>,
    pub part: Part,
}

/// Units in placement order. The cache appends at rising addresses until it
/// is cleared, so each generation is sorted by base.
#[derive(Default)]
struct Generations(Vec<Generation>);

struct Generation {
    since_ns: u128,
    units: Vec<Unit>,
    /// Sorted `(cold_base, cold_end, unit_index)` ranges for split units.
    cold_index: Vec<(usize, usize, usize)>,
}

struct Unit {
    base: usize,
    end: usize,
    /// Optional separate cold slice `(cold_base, cold_end)` for split units.
    cold: Option<(usize, usize)>,
    eip: u32,
    /// By rising offset relative to `base`.
    marks: Box<[Mark]>,
}

static UNITS: Mutex<Generations> = Mutex::new(Generations(Vec::new()));

/// Shared stubs: (base, end, name).
static STUBS: Mutex<Vec<(usize, usize, &'static str)>> = Mutex::new(Vec::new());

/// Starts keeping units in process for [`lookup`]. Units placed earlier stay unknown.
pub fn enable_memory() {
    MEMORY.store(true, Ordering::Release);
}

/// The guest start of the unit that held host `pc` at Unix time `at_ns`.
pub fn lookup(pc: usize, at_ns: u128) -> Option<u32> {
    locate(pc, at_ns).map(|location| location.unit)
}

/// Where host `pc` was in translated code at Unix time `at_ns`.
pub fn locate(pc: usize, at_ns: u128) -> Option<Location> {
    let units = UNITS.lock().unwrap_or_else(|poison| poison.into_inner());
    // Newer generations overwrite older ones from the bottom of the cache.
    for generation in units.0.iter().rev() {
        if generation.since_ns > at_ns {
            continue;
        }
        let at = generation.units.partition_point(|unit| unit.base <= pc);
        if let Some(unit) = at.checked_sub(1).map(|at| &generation.units[at])
            && pc < unit.end
        {
            let offset = (pc - unit.base) as u32;
            let mark = unit.marks.partition_point(|mark| mark.offset <= offset);
            let mark = mark.checked_sub(1).map(|at| unit.marks[at]);
            return Some(Location {
                unit: unit.eip,
                eip: mark.map(|mark| mark.eip),
                part: mark.map_or(Part::Body, |mark| mark.part),
            });
        }
        let cold_at = generation
            .cold_index
            .partition_point(|&(start, ..)| start <= pc);
        if let Some(&(start, end, unit_idx)) =
            cold_at.checked_sub(1).map(|at| &generation.cold_index[at])
            && (start..end).contains(&pc)
        {
            let unit = &generation.units[unit_idx];
            let offset = (pc - unit.base) as u32;
            let mark = unit.marks.partition_point(|mark| mark.offset <= offset);
            let mark = mark.checked_sub(1).map(|at| unit.marks[at]);
            return Some(Location {
                unit: unit.eip,
                eip: mark.map(|mark| mark.eip),
                part: mark.map_or(Part::Cold, |mark| mark.part),
            });
        }
    }
    None
}

/// Host code bytes by part for the guest instruction at `eip`, in the
/// newest unit that holds it: what one pass through it may run.
pub fn code_of(eip: u32) -> Vec<(Part, usize)> {
    let units = UNITS.lock().unwrap_or_else(|poison| poison.into_inner());
    for generation in units.0.iter().rev() {
        for unit in generation.units.iter().rev() {
            if !unit.marks.iter().any(|mark| mark.eip == eip) {
                continue;
            }
            let mut sizes: Vec<(Part, usize)> = Vec::new();
            let hot_end = unit.end - unit.base;
            let cold_start = unit.cold.map_or(hot_end, |(start, _)| start - unit.base);
            let total_end = unit.cold.map_or(hot_end, |(_, end)| end - unit.base);
            for (n, mark) in unit.marks.iter().enumerate() {
                if mark.eip != eip {
                    continue;
                }
                let start = mark.offset as usize;
                let end = unit.marks.get(n + 1).map_or(total_end, |next| {
                    let next_off = next.offset as usize;
                    if start < hot_end && next_off >= cold_start {
                        hot_end
                    } else {
                        next_off
                    }
                });
                let bytes = end - start;
                match sizes.iter_mut().find(|(part, _)| *part == mark.part) {
                    Some((_, total)) => *total += bytes,
                    None => sizes.push((mark.part, bytes)),
                }
            }
            return sizes;
        }
    }
    Vec::new()
}

/// The shared stub holding host `pc`.
pub fn stub(pc: usize) -> Option<&'static str> {
    let stubs = STUBS.lock().unwrap_or_else(|poison| poison.into_inner());
    stubs
        .iter()
        .find(|&&(base, end, _)| (base..end).contains(&pc))
        .map(|&(.., name)| name)
}

/// Records the shared stubs at `base`, each running to the next or `end`.
pub(crate) fn record_stubs(base: usize, end: usize, offsets: &[(usize, &'static str)]) {
    if !MEMORY.load(Ordering::Acquire) {
        return;
    }
    let mut sorted = offsets.to_vec();
    sorted.sort_unstable_by_key(|&(offset, _)| offset);
    let mut stubs = STUBS.lock().unwrap_or_else(|poison| poison.into_inner());
    for (n, &(offset, name)) in sorted.iter().enumerate() {
        let next = sorted.get(n + 1).map_or(end, |&(next, _)| base + next);
        stubs.push((base + offset, next, name));
    }
}

fn now_ns() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

/// Records the unit `words` placed at `base` and translated from `eip`,
/// whose stretches start at `marks`.
pub(crate) fn record(
    base: usize,
    words: &[u32],
    eip: u32,
    retired: u32,
    marks: &[Mark],
    mode: &str,
) {
    let size = words.len() * 4;
    if MEMORY.load(Ordering::Acquire) {
        let mut units = UNITS.lock().unwrap_or_else(|poison| poison.into_inner());
        let mut marks = marks.to_vec();
        marks.sort_by_key(|mark| mark.offset);
        let unit = Unit {
            base,
            end: base + size,
            cold: None,
            eip,
            marks: marks.into(),
        };
        match units.0.last_mut() {
            Some(last) if last.units.last().is_none_or(|last| last.end <= base) => {
                last.units.push(unit)
            }
            _ => units.0.push(Generation {
                since_ns: now_ns(),
                units: vec![unit],
                cold_index: Vec::new(),
            }),
        }
    }
    let Some(files) = files() else {
        return;
    };
    // Decimal TSV: Unix ns, native base, bytes, guest start, mode,
    // guest span (unknown here, 0), retired guest instructions.
    let ns = now_ns();
    let row = format!("{ns}\t{base}\t{size}\t{eip}\t{mode}\t0\t{retired}\n");
    let stretches = stretches(ns, base, size, marks, mode);
    let mut files = files.lock().unwrap_or_else(|poison| poison.into_inner());
    let _ = files.0.write_all(row.as_bytes());
    let _ = files.1.write_all(stretches.as_bytes());
    let code: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let _ = files.2.write_all(&code);
}

/// Records a split Tier-1 unit whose hot code is at `hot` and cold code is at
/// `cold` (`cold >= hot + hot_words.len() * 4`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_split(
    hot: usize,
    hot_words: &[u32],
    cold: usize,
    cold_words: &[u32],
    eip: u32,
    retired: u32,
    marks: &[Mark],
    mode: &str,
) {
    let hot_size = hot_words.len() * 4;
    let cold_size = cold_words.len() * 4;
    if MEMORY.load(Ordering::Acquire) {
        let cold_shift = (cold - hot) - hot_size;
        let mut adjusted: Vec<Mark> = marks
            .iter()
            .copied()
            .map(|mut mark| {
                if mark.offset as usize >= hot_size {
                    mark.offset += cold_shift as u32;
                }
                mark
            })
            .collect();
        adjusted.sort_by_key(|mark| mark.offset);
        let unit = Unit {
            base: hot,
            end: hot + hot_size,
            cold: Some((cold, cold + cold_size)),
            eip,
            marks: adjusted.into(),
        };
        let mut units = UNITS.lock().unwrap_or_else(|poison| poison.into_inner());
        let generation = match units.0.last_mut() {
            Some(last) if last.units.last().is_none_or(|last| last.end <= hot) => last,
            _ => {
                units.0.push(Generation {
                    since_ns: now_ns(),
                    units: Vec::new(),
                    cold_index: Vec::new(),
                });
                units.0.last_mut().unwrap()
            }
        };
        let unit_idx = generation.units.len();
        generation.units.push(unit);
        let entry = (cold, cold + cold_size, unit_idx);
        let pos = generation
            .cold_index
            .partition_point(|&(start, ..)| start < cold);
        generation.cold_index.insert(pos, entry);
    }
    let Some(files) = files() else {
        return;
    };
    let ns = now_ns();
    let hot_marks: Vec<Mark> = marks
        .iter()
        .copied()
        .filter(|mark| (mark.offset as usize) < hot_size)
        .collect();
    let cold_marks: Vec<Mark> = marks
        .iter()
        .copied()
        .filter(|mark| (mark.offset as usize) >= hot_size)
        .map(|mut mark| {
            mark.offset -= hot_size as u32;
            mark
        })
        .collect();
    let hot_row = format!("{ns}\t{hot}\t{hot_size}\t{eip}\t{mode}\t0\t{retired}\n");
    let cold_row = format!("{ns}\t{cold}\t{cold_size}\t{eip}\t{mode}-cold\t0\t0\n");
    let hot_stretches = stretches(ns, hot, hot_size, &hot_marks, mode);
    let cold_mode = format!("{mode}-cold");
    let cold_stretches = stretches(ns, cold, cold_size, &cold_marks, &cold_mode);
    let mut files = files.lock().unwrap_or_else(|poison| poison.into_inner());
    let _ = files.0.write_all(hot_row.as_bytes());
    let _ = files.0.write_all(cold_row.as_bytes());
    let _ = files.1.write_all(hot_stretches.as_bytes());
    let _ = files.1.write_all(cold_stretches.as_bytes());
    let hot_code: Vec<u8> = hot_words
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .collect();
    let cold_code: Vec<u8> = cold_words
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .collect();
    let _ = files.2.write_all(&hot_code);
    let _ = files.2.write_all(&cold_code);
}

/// Records an AMD64 translated unit when `ADV_JIT_MAP_DIR` is active.
pub(crate) fn record64(base: usize, words: &[u32], rip: u64, retired: u32, mode: &str) {
    let Some(files) = files() else {
        return;
    };
    let size = words.len() * 4;
    let ns = now_ns();
    let row = format!("{ns}\t{base}\t{size}\t{rip}\t{mode}\t0\t{retired}\n");
    let mut files = files.lock().unwrap_or_else(|poison| poison.into_inner());
    let _ = files.0.write_all(row.as_bytes());
    let code: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let _ = files.2.write_all(&code);
}

type Files = Mutex<(
    BufWriter<File>,
    BufWriter<File>,
    BufWriter<File>,
    BufWriter<File>,
)>;

fn files() -> Option<&'static Files> {
    static MAP: OnceLock<Option<Files>> = OnceLock::new();
    MAP.get_or_init(|| {
        let directory = std::path::PathBuf::from(std::env::var_os("ADV_JIT_MAP_DIR")?);
        let pid = std::process::id();
        let create = |name: &str, extension: &str| {
            File::create(directory.join(format!("{name}-{pid}.{extension}")))
                .map(|file| BufWriter::with_capacity(1 << 20, file))
        };
        match std::fs::create_dir_all(&directory).and_then(|_| {
            Ok((
                create("jit", "tsv")?,
                create("insn", "tsv")?,
                create("code", "bin")?,
                create("opt", "tsv")?,
            ))
        }) {
            Ok(files) => {
                unsafe extern "C" {
                    fn atexit(callback: extern "C" fn()) -> i32;
                }
                extern "C" fn flush_at_exit() {
                    flush();
                }
                // SAFETY: the callback only flushes the files this map owns.
                // Statics are never dropped, so exits without a report flush here.
                unsafe { atexit(flush_at_exit) };
                Some(Mutex::new(files))
            }
            Err(error) => {
                eprintln!("warning: JIT address map disabled: {error}");
                None
            }
        }
    })
    .as_ref()
}

pub(crate) fn enabled() -> bool {
    files().is_some()
}

/// Writes the buffered rows out, so the files are whole up to now.
pub(crate) fn flush() {
    if let Some(files) = files() {
        let mut files = files.lock().unwrap_or_else(|poison| poison.into_inner());
        let _ = files.0.flush();
        let _ = files.1.flush();
        let _ = files.2.flush();
        let _ = files.3.flush();
    }
}

/// An `opt-{pid}.tsv` row: Unix ns, computation entry, then `outcome`: the
/// step, an address or count, and an operation. Steps follow a hot loop from
/// its promotion and extent (or `unlooped`, when no nearby trace has a loop
/// around the sampled EIP) through the proof's refusal (its stage, then the
/// instruction it stopped at) or the optimized form's request, build or
/// reject, and install. Formatting happens only with a map.
pub(crate) fn optimized(eip: u32, outcome: std::fmt::Arguments<'_>) {
    if let Some(files) = files() {
        let row = format!("{}\t{eip}\t{outcome}\n", now_ns());
        let mut files = files.lock().unwrap_or_else(|poison| poison.into_inner());
        let _ = files.3.write_all(row.as_bytes());
    }
}

pub(crate) fn demoted(head: u32, version: usize, entries: u64, iterations: u64) {
    if let Some(files) = files() {
        let mut files = files.lock().unwrap_or_else(|poison| poison.into_inner());
        let _ = writeln!(
            files.3,
            "demoted\t{head}\t{version}\t{entries}\t{iterations}"
        );
    }
}

#[cfg(native)]
pub(crate) fn declined(head: u32, reason: impl std::fmt::Debug) {
    if let Some(files) = files() {
        let mut files = files.lock().unwrap_or_else(|poison| poison.into_inner());
        let _ = writeln!(files.3, "declined\t{head}\t{reason:?}");
    }
}

#[cfg(test)]
thread_local! {
    static VECTORIZED: std::cell::RefCell<Option<Vec<(u32, u8)>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn collect_vectorized(run: impl FnOnce()) -> Vec<(u32, u8)> {
    VECTORIZED.with_borrow_mut(|rows| *rows = Some(Vec::new()));
    run();
    VECTORIZED.with_borrow_mut(|rows| rows.take().unwrap())
}

pub(crate) fn vectorized(head: u32, kernel: &str, lanes: u8, streams: usize) {
    #[cfg(test)]
    VECTORIZED.with_borrow_mut(|rows| {
        if let Some(rows) = rows {
            rows.push((head, lanes));
        }
    });
    if let Some(files) = files() {
        let mut files = files.lock().unwrap_or_else(|poison| poison.into_inner());
        let _ = writeln!(files.3, "vectorized\t{head}\t{kernel}\t{lanes}\t{streams}");
    }
}

pub(crate) fn loop_reject(head: u32, reason: std::fmt::Arguments<'_>) {
    if let Some(files) = files() {
        let mut files = files.lock().unwrap_or_else(|poison| poison.into_inner());
        let _ = writeln!(files.3, "loopreject\t{head}\t{reason}");
    }
}

/// `insn-{pid}.tsv` rows of a unit, keyed by its `jit-{pid}.tsv` row: Unix
/// ns, native base, start and end offsets of each stretch, guest
/// instruction, part and class (a64 has none).
fn stretches(ns: u128, base: usize, size: usize, marks: &[Mark], mode: &str) -> String {
    let mut marks = marks.to_vec();
    marks.sort_by_key(|mark| mark.offset);
    let mut rows = String::new();
    for (n, mark) in marks.iter().enumerate() {
        let end = marks.get(n + 1).map_or(size, |next| next.offset as usize);
        let (start, eip, part) = (mark.offset, mark.eip, mark.part);
        rows += &format!("{ns}\t{base}\t{start}\t{end}\t{eip}\t{part:?}\t{mode}\n");
    }
    rows
}

/// The base and marks of every unit recorded for `eip`.
#[cfg(test)]
pub(crate) fn units_of(eip: u32) -> Vec<(usize, Vec<Mark>)> {
    let units = UNITS.lock().unwrap_or_else(|poison| poison.into_inner());
    units
        .0
        .iter()
        .flat_map(|generation| &generation.units)
        .filter(|unit| unit.eip == eip)
        .map(|unit| (unit.base, unit.marks.to_vec()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Both cases share the process-wide map, so they run as one test.
    #[test]
    fn lookup_takes_the_newest_unit_placed_before_the_sample() {
        enable_memory();
        let mark = |offset, eip, part| Mark { offset, eip, part };
        record(
            0x1000,
            &[0; 16],
            0x401000,
            3,
            &[
                mark(0x20, 0x401004, Part::Cold),
                mark(0, 0x401000, Part::Body),
            ],
            "a64",
        );
        record(0x1040, &[0; 8], 0x401100, 2, &[], "a64");
        let first = now_ns();
        assert_eq!(lookup(0x1010, first), Some(0x401000));
        assert_eq!(lookup(0x1050, first), Some(0x401100));
        assert_eq!(lookup(0x1060, first), None);
        let location = |unit, eip, part| Some(Location { unit, eip, part });
        assert_eq!(
            locate(0x101c, first),
            location(0x401000, Some(0x401000), Part::Body)
        );
        assert_eq!(
            locate(0x1024, first),
            location(0x401000, Some(0x401004), Part::Cold)
        );
        assert_eq!(locate(0x1044, first), location(0x401100, None, Part::Body));
        assert_eq!(
            code_of(0x401004),
            vec![(Part::Cold, 0x20)],
            "the last stretch runs to the unit's end"
        );
        // A cleared cache places again from its bottom.
        std::thread::sleep(std::time::Duration::from_millis(2));
        record(0x1000, &[0; 12], 0x402000, 1, &[], "a64");
        let second = now_ns();
        assert_eq!(lookup(0x1010, second), Some(0x402000));
        assert_eq!(lookup(0x1010, first), Some(0x401000));
        // Beyond the new unit, the older generation still answers.
        assert_eq!(lookup(0x1050, second), Some(0x401100));
        record_stubs(0x9000, 0x9100, &[(0x40, "exit"), (0, "enter")]);
        assert_eq!(stub(0x9010), Some("enter"));
        assert_eq!(stub(0x9050), Some("exit"));
        assert_eq!(stub(0x9100), None);
    }

    #[test]
    fn stretches_run_from_each_mark_to_the_next_or_the_unit_end() {
        let mark = |offset, eip, part| Mark { offset, eip, part };
        let marks = [
            mark(0x20, 0x401004, Part::Cold),
            mark(0, 0x401000, Part::X87Entry),
        ];
        assert_eq!(
            stretches(7, 0x1000, 0x40, &marks, "a64"),
            "7\t4096\t0\t32\t4198400\tX87Entry\ta64\n7\t4096\t32\t64\t4198404\tCold\ta64\n"
        );
    }

    #[test]
    fn record_split_locates_hot_and_cold_parts_without_claiming_the_gap() {
        enable_memory();
        let mark = |offset, eip, part| Mark { offset, eip, part };
        // Use a dedicated high address range so parallel tests cannot overlap it.
        let hot1 = 0x7_0000_0000usize;
        let hot2 = hot1 + 0x20;
        let cold1 = hot1 + 0x7fe0;
        let cold2 = hot1 + 0x7fc0;
        let eip1 = 0x501000;
        let eip2 = 0x502000;
        record_split(
            hot1,
            &[0; 8],
            cold1,
            &[0; 8],
            eip1,
            2,
            &[mark(0, eip1, Part::Body), mark(0x20, eip1, Part::Cold)],
            "a64",
        );
        record_split(
            hot2,
            &[0; 8],
            cold2,
            &[0; 8],
            eip2,
            3,
            &[mark(0, eip2, Part::Body), mark(0x20, eip2, Part::Cold)],
            "a64",
        );
        let now = now_ns();
        assert_eq!(
            locate(hot1 + 4, now),
            Some(Location {
                unit: eip1,
                eip: Some(eip1),
                part: Part::Body,
            })
        );
        assert_eq!(
            locate(cold1 + 4, now),
            Some(Location {
                unit: eip1,
                eip: Some(eip1),
                part: Part::Cold,
            })
        );
        assert_eq!(
            locate(hot2 + 4, now),
            Some(Location {
                unit: eip2,
                eip: Some(eip2),
                part: Part::Body,
            })
        );
        assert_eq!(
            locate(cold2 + 4, now),
            Some(Location {
                unit: eip2,
                eip: Some(eip2),
                part: Part::Cold,
            })
        );
        // The unwritten gap between hot2's end and cold2's start is unattributed.
        assert_eq!(locate(hot2 + 0x40, now), None);
        // code_of counts exact hot + cold bytes, never the inter-arena gap.
        assert_eq!(code_of(eip1), vec![(Part::Body, 0x20), (Part::Cold, 0x20)]);
        assert_eq!(code_of(eip2), vec![(Part::Body, 0x20), (Part::Cold, 0x20)]);
    }
}
