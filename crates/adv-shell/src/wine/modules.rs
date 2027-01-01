//! Translation indices of the DLLs that a Win64 guest loads. A program can
//! keep nearly all of its code there, so each file has an index of its own,
//! which every game that loads the same bytes shares.
//!
//! A worker hashes an image and reads its index while the guest runs on. An
//! index names RVAs, so the live base does not matter.
use super::ActiveCodeIndex;
use crate::{CacheLookup, CodeCacheKey, CodeIndexCache, GuestArch, WarmIndexHints};
use adv_runtime::wine::session::{MappedImage64, Session64};
use std::{
    cell::Cell,
    collections::{BTreeMap, VecDeque},
    ops::Range,
    rc::Rc,
    sync::{
        Arc,
        mpsc::{Receiver, channel, sync_channel},
    },
    thread,
};

/// An index costs a file and a hash check. Fewer entries do not repay them.
const MIN_ENTRIES: usize = 16;
/// Files that wait for their hash. One image of any size can always wait.
const MAX_QUEUED: usize = 256 << 20;

struct Loaded {
    mapping: u64,
    base: u64,
    bytes: usize,
    index: Option<(ActiveCodeIndex, Option<WarmIndexHints>)>,
}

/// The entries of one mapping that are yet to be prepared.
struct Waiting {
    base: u64,
    mapping: u64,
    rvas: std::vec::IntoIter<u64>,
}

#[derive(Default)]
pub(super) struct Modules {
    results: Option<Receiver<Loaded>>,
    /// Images and bytes that the worker has yet to answer for.
    queued: Rc<Cell<(usize, usize)>>,
    /// By base, with the mapping that the index belongs to.
    active: BTreeMap<u64, (u64, ActiveCodeIndex)>,
    waiting: VecDeque<Waiting>,
    /// Whether the last step left something to prepare.
    preparing: bool,
    images: usize,
    hinted: usize,
    hints: usize,
    persisted: usize,
}

fn load(cache: &Arc<CodeIndexCache>, image: &MappedImage64) -> Loaded {
    let meta = crate::inspect_pe_bytes(&image.bytes).ok();
    let meta = meta.filter(|meta| meta.arch == GuestArch::Amd64 && meta.size_of_image != 0);
    let index = meta.map(|meta| {
        let key = CodeCacheKey::current(meta.arch, image.identity());
        let found =
            cache.load_validated_index_checked(&key, |index| index.validate_for_image(&key, &meta));
        let (prior, hints) = match found {
            Ok(CacheLookup::Hit((index, hints))) => (Some(index), Some(hints)),
            _ => (None, None),
        };
        let index = ActiveCodeIndex::new(cache.clone(), key, meta, None, prior);
        (index, hints)
    });
    Loaded {
        mapping: image.mapping,
        base: image.base,
        bytes: image.bytes.len(),
        index,
    }
}

/// The next live address, from the image that has waited longest.
fn next(waiting: &mut VecDeque<Waiting>) -> Option<u64> {
    loop {
        let image = waiting.front_mut()?;
        if let Some(rva) = image.rvas.next() {
            return Some(image.base + rva);
        }
        waiting.pop_front();
    }
}

impl Modules {
    /// Install the observer before the first DLL is mapped.
    pub fn observe(options: &mut super::Win64Options<'_>, cache: Option<CodeIndexCache>) -> Self {
        let mut modules = Self::default();
        let Some(cache) = cache else {
            return modules;
        };
        let cache = Arc::new(cache);
        let (images, requests) = channel::<MappedImage64>();
        let (send, results) = sync_channel(1);
        let worker = thread::Builder::new()
            .name("code-index".into())
            .spawn(move || {
                adv_sync::background::compilation_priority();
                for image in requests {
                    if send.send(load(&cache, &image)).is_err() {
                        break;
                    }
                }
            });
        if worker.is_err() {
            return modules;
        }
        modules.results = Some(results);
        let queued = modules.queued.clone();
        options.image_observer = Some(Box::new(move |image| {
            let (count, bytes) = queued.get();
            let total = bytes + image.bytes.len();
            if (count == 0 || total <= MAX_QUEUED) && images.send(image).is_ok() {
                queued.set((count + 1, total));
            }
        }));
        modules
    }

    /// Take the indices that are ready and spend a step on their entries.
    /// Without either, this costs a slice two comparisons.
    pub fn prepare(&mut self, session: &mut Session64) {
        let mut retired = false;
        while self.queued.get().0 != 0
            && let Some(loaded) = self.results.as_ref().and_then(|r| r.try_recv().ok())
        {
            // Only a new batch can grow the live index set.
            if !retired {
                self.active
                    .retain(|&base, (mapping, _)| session.image_mapping(base) == Some(*mapping));
                retired = true;
            }
            let live = session.image_mapping(loaded.base);
            self.take(loaded, live);
        }
        if self.preparing {
            self.waiting
                .retain(|image| session.image_mapping(image.base) == Some(image.mapping));
            self.preparing = session.prepare_entries(|| next(&mut self.waiting));
            if !self.preparing {
                self.waiting.clear();
            }
        }
    }

    /// Prepare the program's own entries too, whose index `code_index` holds.
    pub fn add_program(&mut self, session: &Session64, hints: &WarmIndexHints) {
        let base = session.process.image_base.0;
        if let Some(mapping) = session.image_mapping(base) {
            self.wait(base, mapping, hints.warm_rvas.clone());
        }
    }

    fn wait(&mut self, base: u64, mapping: u64, rvas: Vec<u64>) {
        let rvas = rvas.into_iter();
        self.waiting.push_back(Waiting {
            base,
            mapping,
            rvas,
        });
        self.preparing = true;
    }

    /// Keep an image's index and its hints. An image that is gone by now
    /// leaves nothing, whatever `live` mapping replaced it.
    fn take(&mut self, loaded: Loaded, live: Option<u64>) {
        let (count, bytes) = self.queued.get();
        self.queued.set((count - 1, bytes - loaded.bytes));
        self.images += 1;
        let Some((index, hints)) = loaded.index.filter(|_| live == Some(loaded.mapping)) else {
            return;
        };
        // Repeated mappings of one file share a disk entry. Bound their
        // in-memory copies too, including the RVAs waiting to be decoded.
        let footprint = |index: &ActiveCodeIndex| {
            size_of::<ActiveCodeIndex>()
                + index.prior.as_ref().map_or(0, |p| {
                    p.entries.len() * (size_of::<crate::IndexedEntry>() + size_of::<u64>())
                })
        };
        let used: usize = self
            .active
            .values()
            .map(|(_, index)| footprint(index))
            .sum();
        if used + footprint(&index) > crate::DEFAULT_MAX_CACHE_BYTES as usize {
            return;
        }
        self.active.insert(loaded.base, (loaded.mapping, index));
        if let Some(hints) = hints {
            self.hinted += 1;
            self.hints += hints.len();
            self.wait(loaded.base, loaded.mapping, hints.warm_rvas);
        }
    }

    pub fn has_indices(&self) -> bool {
        self.queued.get().0 != 0 || !self.active.is_empty()
    }

    /// Divide the run's entries among the images that are still mapped, and
    /// write the indices that learned something.
    pub fn finish(&mut self, observed: &[(u64, u32)], live: impl Fn(u64) -> Option<u64>) {
        while self.queued.get().0 != 0
            && let Some(Ok(loaded)) = self.results.as_ref().map(Receiver::recv)
        {
            let live = live(loaded.base);
            self.take(loaded, live);
        }
        // Code which replaced an image says nothing about the image's file.
        self.active
            .retain(|&base, &mut (mapping, _)| live(base) == Some(mapping));
        self.record(observed);
        for (_, index) in self.active.values_mut() {
            if index.learned(MIN_ENTRIES) && index.flush_and_finalize_retired().is_some() {
                self.persisted += 1;
            }
        }
    }

    fn record(&mut self, observed: &[(u64, u32)]) {
        for &(address, hits) in observed {
            if let Some((base, (_, index))) = self.active.range_mut(..=address).next_back() {
                let (kind, flags) = (crate::ENTRY_KIND_NATIVE, crate::ENTRY_FLAG_WARM_HINT);
                // An address past the image belongs to no module.
                index.record(address - base, kind, flags, hits);
            }
        }
    }

    /// The report's `module_index` object. Entry counts exclude the program
    /// in `main`. Discarded work has a single process-wide counter.
    pub fn json(&self, session: &Session64, main: Range<u64>) -> String {
        let all = session.prepared_entries(0..u64::MAX);
        let own = session.prepared_entries(main);
        format!(
            "{{\"images\": {}, \"hinted_images\": {}, \"persisted_images\": {}, \"warm_hints\": {}, \"warmed_entries\": {}, \"reached_warmed_entries\": {}, \"process_discarded_stale_entries\": {}}}",
            self.images,
            self.hinted,
            self.persisted,
            self.hints,
            all.placed - own.placed,
            all.used - own.used,
            all.total_stale
        )
    }
}

#[cfg(test)]
mod tests;
