//! Each generation keeps a rolling difference against the prefix it has
//! matched in the preceding frame. A command reads those differences before
//! advancing any of its writes. This makes depth and stencil tests local
//! even when the same command also writes the attachment.
use super::*;

type Changes<'a> = [Option<Progress<'a>>];

#[derive(Default)]
pub(super) struct Scratch {
    pub(super) results: Vec<Option<Region>>,
    inputs: [Region; 3],
}

pub(super) struct Progress<'a> {
    len: usize,
    cursor: usize,
    old: Option<&'a Sequence>,
    next: &'a Sequence,
    append_final: bool,
    same_start: bool,
    pub(super) region: Region,
    /// Pixels written since the retained frame-start version.
    written: Option<Region>,
}
impl<'a> Progress<'a> {
    #[cfg(test)]
    pub(super) fn new(h: &'a History, generation: usize, force: bool, append_final: bool) -> Self {
        let mut pool = Vec::new();
        Self::with_pool(h, generation, force, append_final, &mut pool)
    }

    pub(super) fn with_pool(
        h: &'a History,
        generation: usize,
        force: bool,
        append_final: bool,
        pool: &mut Vec<Region>,
    ) -> Self {
        let next = &h.next[generation];
        let extent = size(next.full);
        let old = h.matched[generation]
            .map(|m| &h.previous[m])
            .filter(|old| !force && h.serial != 0 && old.shape == next.shape);
        let same_start = old.is_some_and(|old| {
            (old.independent && next.independent)
                || (!old.independent && !next.independent && old.initial == next.initial)
        });
        Self {
            len: 0,
            cursor: 0,
            old,
            next,
            append_final,
            same_start,
            region: take_region(pool, extent, old.is_none()),
            written: (generation == 0 && !next.independent)
                .then(|| take_region(pool, extent, false)),
        }
    }

    pub(super) fn advance(&mut self, inputs: Option<&Region>) {
        let next = self.next;
        let (_, bounds) = next.entries[self.len];
        if let Some(written) = &mut self.written {
            written.add(bounds.into());
        }
        if let Some(old) = self.old {
            if let Some(entry) = next.matches[self.len] {
                for &(_, r) in &old.entries[self.cursor..entry.index] {
                    self.region.add(r.into());
                }
                self.cursor = entry.index + 1;
                if entry.inputs {
                    if let Some(inputs) = inputs {
                        self.region.union_clipped(inputs, bounds.into());
                    } else {
                        self.region.add(bounds.into());
                    }
                }
            } else {
                self.region.add(bounds.into());
            }
        }
        self.len += 1;
    }

    pub(super) fn finish(&mut self) {
        if let Some(old) = self.old {
            for &(_, bounds) in &old.entries[self.cursor..] {
                self.region.add(bounds.into());
            }
        }
        // Appends leave everything outside their writes in the retained image.
        // This is a comparison with the previous final version, never a read
        // of a prefix whose previous version could still be transient.
        if let Some(written) = &self.written
            && self.append_final
        {
            self.region.intersect(written);
        }
    }
}

fn project_inputs(
    histories: &HashMap<Content, History>,
    changes: &Changes<'_>,
    next: &Sequence,
    entry: usize,
    old: &Sequence,
    matched: usize,
    out: &mut Region,
) -> Option<()> {
    let observed = next.observed[entry].as_ref().unwrap();
    let previous = old.observed[matched].as_ref().unwrap();
    let samples = &observed.samples.reads;
    let before = &previous.samples.reads;
    if samples.len() != before.len() {
        return None;
    }
    let bounds = next.entries[entry].1;
    for (i, (read, before)) in samples.iter().zip(before.iter()).enumerate() {
        if read.source != before.source {
            return None;
        }
        if read.version == before.version {
            continue;
        }
        let mut old_writes = &[][..];
        let region = match (observed.prefixes[i], previous.prefixes[i]) {
            (None, None) => {
                let source = histories.get(&read.source)?;
                if source.settled_from == Some(before.version)
                    && source.settled_to == Some(read.version)
                {
                    source.settled_changed.as_ref()?
                } else {
                    return None;
                }
            }
            (Some(prefix), prev_prefix) => {
                let change = changes[prefix.forward].as_ref()?;
                debug_assert_eq!(prefix.len, change.len);
                let compared = prev_prefix
                    .zip(change.old)
                    .filter(|(old_prefix, old_source)| {
                        if old_source.forward != old_prefix.forward {
                            return false;
                        }
                        if change.same_start {
                            return true;
                        }
                        let covered_in_both = |src: Rect| {
                            change.next.covers_before(change.len, src)
                                && old_source.covers_before(old_prefix.len, src)
                        };
                        if read.source.2 != 0 {
                            covered_in_both(bounds)
                        } else {
                            let mappings = if read.mappings.is_empty() {
                                &before.mappings
                            } else {
                                &read.mappings
                            };
                            !mappings.is_empty()
                                && mappings.iter().all(|m| covered_in_both(m.unmap(bounds)))
                        }
                    });
                if let Some((old_prefix, old_source)) = compared {
                    // If the aligned cursor is on either side of the observed old
                    // prefix, all writes between the two are possible differences.
                    let a = change.cursor.min(old_prefix.len);
                    let b = change.cursor.max(old_prefix.len);
                    old_writes = &old_source.entries[a..b];
                    &change.region
                } else if let Some(written) = &change.written
                    && change.next.initial == before.version
                {
                    written
                } else {
                    return None;
                }
            }
            (None, Some(_)) => return None,
        };
        if read.source.2 != 0 {
            out.union_clipped(region, bounds.into());
            for &(_, r) in old_writes {
                out.add(r.clipped(bounds).into());
            }
        } else {
            // The structural key proves the geometry and sampler match. A
            // read-only frame need not have run the coordinate analysis.
            let mappings = if read.mappings.is_empty() {
                &before.mappings
            } else {
                &read.mappings
            };
            if mappings.is_empty() {
                if !region.is_empty() || !old_writes.is_empty() {
                    return None;
                }
                continue;
            }
            region.for_each_rect(|r| {
                let r: Rect = r.into();
                for mapping in mappings {
                    out.add(mapping.map(r, bounds).into());
                }
            });
            for &(_, r) in old_writes {
                for mapping in mappings {
                    out.add(mapping.map(r, bounds).into());
                }
            }
        }
    }
    Some(())
}

pub(super) fn changes(
    histories: &HashMap<Content, History>,
    nodes: &[schedule::Node],
    count: usize,
    epoch: u64,
    force: bool,
    scratch: &mut Scratch,
    pool: &mut Vec<Region>,
) {
    let mut changes: Vec<Option<Progress<'_>>> = (0..count).map(|_| None).collect();
    for h in histories.values() {
        for (g, next) in h.next.iter().enumerate() {
            let missed = h.seen + 1 != epoch;
            let append_final = !force
                && (!missed || h.retains_start())
                && h.previous.len() == 1
                && h.previous[0].shape == next.shape;
            changes[next.forward] = Some(Progress::with_pool(
                h,
                g,
                force || missed,
                append_final,
                pool,
            ));
        }
    }
    let diagnose = trace::capturing();
    for (at, node) in nodes.iter().enumerate() {
        let writes = node.record.writes.iter().zip(&node.generations);
        // All aspects observe the inputs before this command's first write.
        let mut proven = [false; 3];
        for ((_, g), (proven, region)) in writes
            .clone()
            .zip(proven.iter_mut().zip(&mut scratch.inputs))
        {
            let Some(change) = &changes[g.forward] else {
                continue;
            };
            if let Some(old) = change.old
                && let Some(entry) = change.next.matches[change.len].filter(|entry| entry.inputs)
            {
                region.reset(change.region.size(), false);
                *proven = project_inputs(
                    histories,
                    &changes,
                    change.next,
                    change.len,
                    old,
                    entry.index,
                    region,
                )
                .is_some();
            }
        }
        for ((w, g), (proven, region)) in writes.zip(proven.into_iter().zip(&scratch.inputs)) {
            let Some(change) = &mut changes[g.forward] else {
                continue;
            };
            let entry = change.len;
            let before = diagnose.then(|| change.region.area());
            change.advance(proven.then_some(region));
            if let Some(before) = before {
                let after = change.region.area();
                if entry == 0 && change.old.is_none() {
                    trace::forward(
                        w.0,
                        g.index,
                        format_args!("node #{at} whole: no comparable generation prefix"),
                    );
                } else if before != after {
                    let reason = match change.next.matches[entry] {
                        Some(m) if m.inputs => {
                            if proven {
                                "mapped inputs"
                            } else {
                                "unproven inputs"
                            }
                        }
                        Some(_) => "skipped old writes",
                        None => "unmatched write",
                    };
                    trace::forward(
                        w.0,
                        g.index,
                        format_args!("node #{at} entry {entry} ({reason}): {before} -> {after} px"),
                    );
                }
            }
        }
    }
    scratch.results.clear();
    scratch.results.extend(changes.into_iter().map(|change| {
        change.map(|mut c| {
            c.finish();
            if let Some(written) = c.written.take() {
                recycle_region(pool, written);
            }
            c.region
        })
    }));
}
