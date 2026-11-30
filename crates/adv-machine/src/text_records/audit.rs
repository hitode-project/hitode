//! Count host work within text observation at authored API entry points.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub calls: u64,
    pub allocations: u64,
    pub locks: u64,
    pub lookups: u64,
}

#[derive(Default)]
pub struct Report([Option<(&'static str, Counts)>; 24]);

impl Report {
    pub fn get(&self, name: &str) -> Counts {
        self.0
            .iter()
            .flatten()
            .find_map(|&(entry, counts)| (entry == name).then_some(counts))
            .unwrap_or_default()
    }
}

thread_local! {
    static ENTRY: Cell<Option<usize>> = const { Cell::new(None) };
    static REPORT: Cell<Option<Report>> = const { Cell::new(None) };
}

pub struct Scope(Option<usize>);

impl Drop for Scope {
    fn drop(&mut self) {
        ENTRY.set(self.0);
    }
}

pub fn enter(name: &'static str) -> Scope {
    let entry = REPORT.with(|report| {
        let mut counts = report.take()?;
        let index = counts
            .0
            .iter()
            .position(|entry| entry.is_none_or(|(entry, _)| entry == name))
            .unwrap();
        counts.0[index]
            .get_or_insert((name, Counts::default()))
            .1
            .calls += 1;
        report.set(Some(counts));
        Some(index)
    });
    Scope(ENTRY.replace(entry))
}

pub fn measure<T>(run: impl FnOnce() -> T) -> (T, Report) {
    assert!(REPORT.replace(Some(Report::default())).is_none());
    let result = run();
    (result, REPORT.take().unwrap())
}

fn count(update: impl FnOnce(&mut Counts)) {
    let _ = ENTRY.try_with(|entry| {
        if let Some(index) = entry.get() {
            REPORT.with(|report| {
                let mut counts = report.take().unwrap();
                update(&mut counts.0[index].as_mut().unwrap().1);
                report.set(Some(counts));
            });
        }
    });
}

pub fn lock() {
    count(|entry| entry.locks += 1);
}

pub(crate) fn lookup() {
    count(|entry| entry.lookups += 1);
}

pub struct Allocator;

// SAFETY: Every memory operation delegates to the system allocator.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(|entry| entry.allocations += 1);
        // SAFETY: The caller supplies a valid layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(|entry| entry.allocations += 1);
        // SAFETY: The caller supplies a valid layout.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(|entry| entry.allocations += 1);
        // SAFETY: The caller supplies a live allocation and valid layouts.
        unsafe { System.realloc(ptr, layout, size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: The caller supplies a live allocation with its original layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}
