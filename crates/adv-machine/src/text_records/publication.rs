//! Host write versions queried when a frame reaches a consumer.
use super::{Effect, MoveKind, Store, empty, evidence, evidence::Evidence};
use std::collections::{BTreeMap, HashMap, HashSet};

type Rect = [i32; 4];

/// How a visible glyph was identified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvidenceLevel {
    /// Pixels agreed with an immutable glyph template.
    Content,
    /// A typed character reached the consumer through a proven use.
    Source,
    /// The host records suggest a glyph without proving its current identity.
    Prediction,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Root {
    pub window: u32,
    pub store: Store,
    pub rect: Rect,
}

/// A command's resource selection, including its read version and footprint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Sample {
    pub store: Store,
    pub version: u64,
    pub rect: Option<Rect>,
}

impl Sample {
    pub fn bytes(self) -> Option<(u32, u32)> {
        let Store::Memory(plane) = self.store else {
            return None;
        };
        evidence::byte_span(plane, self.rect?)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct FrameText {
    pub serial: u64,
    pub(super) cut: u64,
    pub windows: Vec<WindowText>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowText {
    pub root: Root,
    pub runs: Vec<evidence::Run>,
    pub selections: Vec<Sample>,
    pub gaps: Vec<Sample>,
    pub numbers: Vec<super::StartupNumber>,
    pub(super) resolved: Vec<Resolved>,
}

/// Host evidence for the visible field of a particular source version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub sample: Sample,
    pub statement: bool,
}

#[derive(Clone, Copy, PartialEq)]
struct Read {
    store: Store,
    version: u64,
    map: Option<super::Map>,
}

struct Write {
    store: Store,
    previous: u64,
    rect: Rect,
    reads: Vec<Read>,
    kind: MoveKind,
    cleared: bool,
    cut: u64,
}

struct FrameRoot {
    root: Root,
    version: u64,
    runs: Vec<evidence::Run>,
}

#[derive(Default)]
pub(super) struct Publications {
    serials: BTreeMap<u64, (u64, Vec<FrameRoot>)>,
    versions: HashMap<Store, u64>,
    writes: BTreeMap<u64, Write>,
    next: u64,
}

impl Publications {
    pub(super) fn moved(
        &mut self,
        kind: MoveKind,
        store: Store,
        rect: Rect,
        sources: &[(Store, Option<super::Map>)],
        cut: u64,
    ) {
        if !matches!(
            kind,
            MoveKind::Upload | MoveKind::Draw | MoveKind::DeviceCopy | MoveKind::Present
        ) {
            return;
        }
        let reads: Vec<_> = sources
            .iter()
            .map(|&(store, map)| Read {
                store,
                version: self.version(store),
                map,
            })
            .collect();
        let previous = self.version(store);
        if matches!(kind, MoveKind::Present | MoveKind::DeviceCopy)
            && self.writes.get(&previous).is_some_and(|write| {
                write.kind == kind && write.rect == rect && write.reads == reads
            })
            && reads.iter().all(|read| read.version != 0)
        {
            return;
        }
        self.write(Write {
            store,
            previous,
            rect,
            reads,
            kind,
            cleared: false,
            cut,
        });
    }

    pub(super) fn overwrote(&mut self, store: Store, rect: Rect, effect: Effect, cut: u64) {
        if empty(rect) || matches!(store, Store::Memory(_)) {
            return;
        }
        self.write(Write {
            store,
            previous: self.version(store),
            rect,
            reads: Vec::new(),
            kind: MoveKind::Copy,
            cleared: effect == Effect::Cleared,
            cut,
        });
    }

    fn version(&self, store: Store) -> u64 {
        self.versions.get(&store).copied().unwrap_or(0)
    }

    fn write(&mut self, write: Write) {
        self.next += 1;
        self.versions.insert(write.store, self.next);
        self.writes.insert(self.next, write);
        if self.writes.len() > super::TextRecords::CAPACITY {
            let (version, old) = self.writes.pop_first().unwrap();
            if self.version(old.store) == version {
                self.versions.remove(&old.store);
            }
        }
    }

    pub(super) fn stage(&mut self, serial: u64, roots: &[Root], evidence: &Evidence, cut: u64) {
        let (_, frame) = self
            .serials
            .entry(serial)
            .or_insert_with(|| (cut, Vec::new()));
        for &root in roots {
            let mut runs = evidence.runs(root.store, root.rect);
            if matches!(root.store, Store::Memory(_)) {
                for run in &mut runs {
                    run.levels.fill(EvidenceLevel::Prediction);
                    run.candidates.iter_mut().for_each(Vec::clear);
                    run.statement = None;
                }
            }
            frame.push(FrameRoot {
                version: self.versions.get(&root.store).copied().unwrap_or(0),
                runs,
                root,
            });
        }
        if self.serials.len() > 128 {
            self.serials.pop_first();
        }
    }

    pub(super) fn delivered(&mut self, serial: u64) -> Option<FrameText> {
        let mut newer = self.serials.split_off(&serial);
        let frame = newer.remove(&serial);
        self.serials = newer;
        let (cut, windows) = frame?;
        Some(FrameText {
            serial,
            cut,
            windows: windows
                .into_iter()
                .map(|frame| self.evaluate(frame))
                .collect(),
        })
    }

    pub(super) fn source_cut(&self, sample: Sample, frame: u64) -> Option<u64> {
        if sample.version == 0 {
            Some(frame)
        } else {
            self.writes.get(&sample.version).map(|write| write.cut)
        }
    }

    fn evaluate(&self, frame: FrameRoot) -> WindowText {
        let mut selections = Vec::new();
        let mut gaps = Vec::new();
        let mut seen = HashSet::new();
        let mut pending = vec![Sample {
            store: frame.root.store,
            version: frame.version,
            rect: Some(frame.root.rect),
        }];
        while let Some(sample) = pending.pop() {
            if !seen.insert(sample) {
                continue;
            }
            let (Some(rect), Some(write)) = (sample.rect, self.writes.get(&sample.version)) else {
                gaps.push(sample);
                continue;
            };
            let hit = intersect(rect, write.rect);
            if empty(hit) || write.kind == MoveKind::Draw {
                if write.previous != 0 {
                    pending.push(Sample {
                        version: write.previous,
                        ..sample
                    });
                }
            } else if write.previous != 0 {
                for rect in remainder(rect, hit)
                    .into_iter()
                    .filter(|&rect| !empty(rect))
                {
                    pending.push(Sample {
                        version: write.previous,
                        rect: Some(rect),
                        ..sample
                    });
                }
            }
            if empty(hit) || write.cleared {
                continue;
            }
            if write.reads.is_empty() {
                gaps.push(Sample {
                    rect: Some(hit),
                    ..sample
                });
            }
            for &read in &write.reads {
                let source = Sample {
                    store: read.store,
                    version: if matches!(read.store, Store::Memory(_)) {
                        sample.version
                    } else {
                        read.version
                    },
                    rect: read.map.map(|map| evidence::read_rect(hit, map)),
                };
                if write.kind == MoveKind::Draw && source.rect.is_some() {
                    selections.push(source);
                }
                if matches!(source.store, Store::Memory(_)) {
                    gaps.push(source);
                } else {
                    pending.push(source);
                }
            }
        }
        let explained = !frame.runs.is_empty()
            && selections.is_empty()
            && frame.runs.iter().all(|run| {
                (run.complete || run.statement.is_some())
                    && run
                        .levels
                        .iter()
                        .zip(&run.candidates)
                        .all(|(&level, codes)| {
                            level == EvidenceLevel::Source
                                || (level == EvidenceLevel::Content && codes.len() == 1)
                        })
            });
        let resolved = if explained {
            let statement = frame.runs.iter().all(|run| run.statement.is_some());
            gaps.drain(..)
                .map(|sample| Resolved { sample, statement })
                .collect()
        } else {
            Vec::new()
        };
        WindowText {
            root: frame.root,
            runs: frame.runs,
            selections,
            gaps,
            numbers: Vec::new(),
            resolved,
        }
    }
}

fn intersect(a: Rect, b: Rect) -> Rect {
    [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ]
}

fn remainder([left, top, right, bottom]: Rect, [x, y, end_x, end_y]: Rect) -> [Rect; 4] {
    [
        [left, top, right, y],
        [left, end_y, right, bottom],
        [left, y, x, end_y],
        [end_x, y, right, end_y],
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_records::{Map, Resource, TextRecords};

    // spec: WINE-UNIX-10
    #[test]
    fn only_delivered_roots_use_their_immediate_source_versions() {
        let resource = |n| {
            Store::Resource(Resource {
                allocation: (n, 0),
                subresource: 0,
            })
        };
        let atlas = resource(1);
        let back = resource(2);
        let window = Store::Window(1);
        let rect = [0, 0, 8, 8];
        let mut records = TextRecords::default();
        records.overwrote(1, atlas, [0, 0, 32, 8], Effect::Unknown);
        let draw = |records: &mut TextRecords, serial, x| {
            records.overwrote(1, back, rect, Effect::Cleared);
            records.drew(
                1,
                MoveKind::Draw,
                back,
                rect,
                &[(atlas, Some(Map::offset(x, 0)))],
                None,
            );
            records.drew(
                1,
                MoveKind::Present,
                window,
                rect,
                &[(back, Some(Map::offset(0, 0)))],
                None,
            );
            records.stage_frame(
                serial,
                &[Root {
                    window: 1,
                    store: window,
                    rect,
                }],
            );
        };
        draw(&mut records, 1, 0);
        draw(&mut records, 2, 8);
        assert!(records.take_delivered_frames().is_empty());
        assert!(records.take().records.is_empty());
        assert_eq!(records.matching(), Default::default());

        records.delivered_frame(1);
        let first = records.take_delivered_frames();
        let first = &first[0].windows[0];
        assert!(first.runs.is_empty());
        assert_eq!(first.selections.len(), 1);
        assert_eq!(first.selections[0].store, atlas);
        assert_eq!(first.selections[0].rect, Some(rect));
        assert_eq!(first.gaps, first.selections);

        draw(&mut records, 3, 16);
        records.delivered_frame(3);
        let third = records.take_delivered_frames();
        let third = &third[0].windows[0];
        assert_eq!(
            third.selections,
            [Sample {
                rect: Some([16, 0, 24, 8]),
                ..first.selections[0]
            }]
        );
        assert_eq!(third.gaps, third.selections);
        records.delivered_frame(2);
        assert!(records.take_delivered_frames().is_empty());
        assert!(records.take().records.is_empty());
        assert_eq!(records.matching(), Default::default());
    }
}
