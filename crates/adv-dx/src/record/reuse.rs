//! Ordered preparation reuse and backoff for unused target histories and
//! high-churn draw buckets on mixed targets.
//! Keep the position indexes across frame swaps. Matching runs only
//! replace their entries; the first changed key rebuilds the suffix.
use super::{Arc, HashMap, damage, passes};
use smallvec::SmallVec;

pub(crate) struct Cache<K, E> {
    targets: HashMap<K, Sequence<E>>,
    /// Targets whose retained entries were dropped unused. Their draws record
    /// directly until `until`; then one frame retains entries for the next.
    resting: HashMap<K, Rest>,
    /// Per-target fixed-function draw buckets whose retained entries went
    /// unused (or nearly unused) while other draws on the same target hit.
    resting_buckets: HashMap<K, HashMap<u128, Rest>>,
    /// Frames finished, which rests count.
    frame: u64,
    pub(crate) disabled: bool,
}

/// The first frame after a rest and its span, which doubles while retained
/// entries keep going unused. The first waste rests for no frame, so one
/// unavailable history alone keeps reuse.
#[derive(Clone, Copy)]
struct Rest {
    until: u64,
    span: u64,
}

const MAX_REST: u64 = 64;
const BUCKET_REST_MIN_DRAWS: u32 = 8;

struct Sequence<E> {
    previous: Vec<Arc<E>>,
    next: Vec<Arc<E>>,
    index: Index,
    next_index: Index,
    bucket_previous: HashMap<u128, u32>,
    bucket_next: HashMap<u128, u32>,
    bucket_hits: HashMap<u128, u32>,
    cursor: usize,
    hits: u32,
}

#[derive(Default)]
struct Index {
    keys: Vec<(u128, u64)>,
    exemplar: HashMap<u128, usize>,
    positions: HashMap<(u128, u64), SmallVec<[usize; 2]>>,
}

impl Index {
    fn truncate(&mut self, len: usize) {
        if len == 0 {
            self.keys.clear();
            self.exemplar.clear();
            self.positions.clear();
            return;
        }
        while self.keys.len() > len {
            let key = self.keys.pop().unwrap();
            if self.exemplar[&key.0] == self.keys.len() {
                self.exemplar.remove(&key.0);
            }
            let positions = self.positions.get_mut(&key).unwrap();
            positions.pop();
            if positions.is_empty() {
                self.positions.remove(&key);
            }
        }
    }

    fn record(&mut self, pos: usize, key: (u128, u64)) {
        if self.keys.get(pos) == Some(&key) {
            return;
        }
        if pos < self.keys.len() {
            self.truncate(pos);
        }
        self.exemplar.entry(key.0).or_insert(pos);
        self.positions.entry(key).or_default().push(pos);
        self.keys.push(key);
    }
}

/// The preparation of a command that holds for any destination versions.
/// Occurrences meeting other destination versions share it.
pub(crate) struct Core {
    pub command: u128,
    pub attachment: u128,
    pub damage: Arc<damage::Saved>,
    pub pass: passes::Effects,
}
#[derive(Clone)]
pub(crate) struct Saved {
    pub core: Arc<Core>,
    pub keys: damage::Keys,
    pub destinations: SmallVec<[Option<u128>; 1]>,
    pub outputs: SmallVec<[u128; 1]>,
}
impl<K: Copy + Eq + std::hash::Hash, E> Cache<K, E> {
    /// Drops all entries; this frame's draws record directly.
    pub fn invalidate(&mut self) {
        for (target, s) in std::mem::take(&mut self.targets) {
            if s.hits == 0 {
                self.waste(target);
            }
        }
        self.disabled = true;
    }

    fn advance_rest(rest: &mut Rest, frame: u64) {
        rest.span = match rest.span {
            u64::MAX => 0,
            0 => 1,
            span => (span * 2).min(MAX_REST),
        };
        rest.until = frame + 1 + rest.span;
    }

    fn waste(&mut self, target: K) {
        let frame = self.frame;
        let rest = self.resting.entry(target).or_insert(Rest {
            until: 0,
            span: u64::MAX,
        });
        Self::advance_rest(rest, frame);
    }

    fn waste_bucket(&mut self, target: K, bucket: u128) {
        let frame = self.frame;
        let rest = self
            .resting_buckets
            .entry(target)
            .or_default()
            .entry(bucket)
            .or_insert(Rest {
                until: 0,
                span: u64::MAX,
            });
        Self::advance_rest(rest, frame);
    }
    #[cfg(test)]
    pub fn any_entry(&self, mut matches: impl FnMut(&E) -> bool) -> bool {
        self.targets
            .values()
            .any(|s| s.previous.iter().chain(&s.next).any(|entry| matches(entry)))
    }
    pub fn finish(&mut self) {
        let mut wasted_targets = Vec::new();
        let mut bucket_outcomes = Vec::new();
        for (&target, s) in &self.targets {
            if s.previous.is_empty() {
                continue;
            }
            if s.hits == 0 {
                wasted_targets.push((target, true));
            } else {
                wasted_targets.push((target, false));
                for (&bucket, &prev_count) in &s.bucket_previous {
                    if self.rests_bucket(target, bucket) {
                        continue;
                    }
                    let hits = s.bucket_hits.get(&bucket).copied().unwrap_or(0);
                    let wasted =
                        prev_count >= BUCKET_REST_MIN_DRAWS && hits.saturating_mul(16) < prev_count;
                    if wasted {
                        bucket_outcomes.push((target, bucket, true));
                    } else if hits > 0 {
                        bucket_outcomes.push((target, bucket, false));
                    }
                }
            }
        }
        for (target, unused) in wasted_targets {
            if unused {
                self.waste(target);
                self.resting_buckets.remove(&target);
            } else {
                self.resting.remove(&target);
            }
        }
        for (target, bucket, wasted) in bucket_outcomes {
            if wasted {
                self.waste_bucket(target, bucket);
            } else if let Some(buckets) = self.resting_buckets.get_mut(&target) {
                buckets.remove(&bucket);
                if buckets.is_empty() {
                    self.resting_buckets.remove(&target);
                }
            }
        }
        self.frame += 1;
        let (frame, resting, resting_buckets) = (self.frame, &self.resting, &self.resting_buckets);
        self.targets.retain(|target, s| {
            std::mem::swap(&mut s.previous, &mut s.next);
            s.next.clear();
            std::mem::swap(&mut s.index, &mut s.next_index);
            s.index.truncate(s.previous.len());
            std::mem::swap(&mut s.bucket_previous, &mut s.bucket_next);
            s.bucket_next.clear();
            if let Some(buckets) = resting_buckets.get(target) {
                s.bucket_previous
                    .retain(|b, _| buckets.get(b).is_none_or(|r| r.until <= frame));
            }
            s.bucket_hits.clear();
            s.cursor = 0;
            s.hits = 0;
            !s.previous.is_empty() && resting.get(target).is_none_or(|r| r.until <= frame)
        });
        self.disabled = false;
    }

    pub fn rests(&self, target: K) -> bool {
        self.resting
            .get(&target)
            .is_some_and(|r| r.until > self.frame)
    }

    pub fn has_resting_buckets(&self, target: K) -> bool {
        self.resting_buckets
            .get(&target)
            .is_some_and(|buckets| !buckets.is_empty())
    }

    pub fn rests_bucket(&self, target: K, bucket: u128) -> bool {
        self.resting_buckets
            .get(&target)
            .and_then(|buckets| buckets.get(&bucket))
            .is_some_and(|r| r.until > self.frame)
    }

    pub fn lookup(
        &self,
        target: K,
        same_state: impl Fn(&E) -> bool,
        key: impl FnOnce() -> u128,
        entry_key: impl Fn(&E) -> u128,
        content_key: impl Fn(&E) -> Option<u64>,
        matches_content: impl Fn(&E) -> bool,
    ) -> (u128, bool, Option<Arc<E>>) {
        let sequence = self.targets.get(&target);
        let expected = sequence
            .and_then(|s| s.previous.get(s.cursor))
            .filter(|e| same_state(e));
        let index_key = expected.map_or_else(key, |e| entry_key(e));
        if let Some(entry) = expected
            && matches_content(entry)
        {
            return (index_key, true, Some(entry.clone()));
        }
        let Some(sequence) = sequence else {
            return (index_key, false, None);
        };
        // The next index may still have a suffix from its last use.
        // Only positions backed by this frame's next entries are visible.
        let exemplar = expected
            .or_else(|| {
                sequence
                    .index
                    .exemplar
                    .get(&index_key)
                    .and_then(|&n| sequence.previous.get(n))
            })
            .or_else(|| {
                sequence
                    .next_index
                    .exemplar
                    .get(&index_key)
                    .and_then(|&n| sequence.next.get(n))
            });
        let Some(exemplar) = exemplar else {
            return (index_key, expected.is_some(), None);
        };
        let Some(content) = content_key(exemplar) else {
            return (index_key, expected.is_some(), None);
        };
        let found = sequence
            .index
            .positions
            .get(&(index_key, content))
            .into_iter()
            .flatten()
            .filter_map(|&n| sequence.previous.get(n))
            .chain(
                sequence
                    .next_index
                    .positions
                    .get(&(index_key, content))
                    .into_iter()
                    .flatten()
                    .filter_map(|&n| sequence.next.get(n)),
            )
            .find(|e| same_state(e) && matches_content(e))
            .cloned();
        (index_key, expected.is_some(), found)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn remember(
        &mut self,
        target: K,
        index_key: u128,
        content_key: u64,
        bucket: Option<u128>,
        expected: bool,
        origin: Option<&Arc<E>>,
        entry: Arc<E>,
    ) {
        let sequence = self.targets.entry(target).or_default();
        let hit = origin.is_some();
        sequence.hits += u32::from(hit);
        if let Some(bucket) = bucket {
            *sequence.bucket_next.entry(bucket).or_insert(0) += 1;
            if hit {
                *sequence.bucket_hits.entry(bucket).or_insert(0) += 1;
            }
        }
        if let Some(o) = origin
            && sequence
                .previous
                .get(sequence.cursor)
                .is_some_and(|e| Arc::ptr_eq(e, o))
        {
            sequence.cursor += 1;
        } else if let Some(o) = origin
            && let Some(positions) = sequence.index.positions.get(&(index_key, content_key))
            && let Some(&n) = positions
                .iter()
                .find(|&&n| n >= sequence.cursor && Arc::ptr_eq(&sequence.previous[n], o))
        {
            sequence.cursor = n + 1;
        } else if expected {
            sequence.cursor += 1;
        }
        let pos = sequence.next.len();
        sequence.next_index.record(pos, (index_key, content_key));
        sequence.next.push(entry);
    }
}
impl<K, E> Default for Cache<K, E> {
    fn default() -> Self {
        Self {
            targets: HashMap::default(),
            resting: HashMap::default(),
            resting_buckets: HashMap::default(),
            frame: 0,
            disabled: false,
        }
    }
}
impl<E> Default for Sequence<E> {
    fn default() -> Self {
        Self {
            previous: Vec::new(),
            next: Vec::new(),
            index: Index::default(),
            next_index: Index::default(),
            bucket_previous: HashMap::default(),
            bucket_next: HashMap::default(),
            bucket_hits: HashMap::default(),
            cursor: 0,
            hits: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Dummy {
        state: u128,
        content: u64,
    }

    // spec: GFX-REC-11
    #[test]
    fn ordered_runs_keep_their_index_and_realign_after_edits() {
        let mut cache: Cache<u32, Dummy> = Cache::default();
        let repeated = [(1, 7), (1, 8), (1, 7), (2, 2), (3, 4)];
        for keys in [
            &repeated[..],
            &repeated,
            &repeated,
            &[(1, 7), (1, 8), (2, 2), (1, 7)],
            &[(1, 7), (1, 8)],
            &[(1, 7), (1, 8), (3, 4), (1, 7)],
            &[(3, 4), (1, 7)],
        ] {
            for (pos, &(state, content)) in keys.iter().enumerate() {
                let (_, expected, origin) = cache.lookup(
                    1,
                    |e| e.state == state,
                    || state,
                    |e| e.state,
                    |_| Some(content),
                    |e| e.content == content,
                );
                let previous = cache.targets.get(&1).is_some_and(|s| {
                    s.previous
                        .iter()
                        .any(|e| (e.state, e.content) == (state, content))
                });
                assert_eq!(
                    origin.is_some(),
                    previous || keys[..pos].contains(&(state, content))
                );
                // The destination can change without changing the search key.
                cache.remember(
                    1,
                    state,
                    content,
                    None,
                    expected,
                    origin.as_ref(),
                    Arc::new(Dummy { state, content }),
                );
            }
            cache.finish();
            let index = &cache.targets[&1].index;
            assert_eq!(index.keys, keys);
            assert_eq!(
                index.positions.values().map(|v| v.len()).sum::<usize>(),
                keys.len()
            );
            for (pos, key) in keys.iter().enumerate() {
                assert!(index.positions[key].contains(&pos));
                assert_eq!(
                    index.exemplar[&key.0],
                    keys.iter().position(|k| k.0 == key.0).unwrap()
                );
            }
        }
    }

    #[test]
    // spec: GFX-REC-11
    fn same_state_churning_lookup_scales_linearly_with_content_index() {
        let mut cache: Cache<u32, Dummy> = Cache::default();
        let count = 200u64;
        for i in 0..count {
            let entry = Arc::new(Dummy {
                state: 42,
                content: i,
            });
            cache.remember(1, 42, i, Some(7), false, None, entry);
        }
        cache.finish();

        let state_checks = Cell::new(0usize);
        let content_checks = Cell::new(0usize);
        // Miss 200 distinct contents sharing the exact same state key.
        for i in count..count * 2 {
            let (index_key, expected, found) = cache.lookup(
                1,
                |e| {
                    state_checks.set(state_checks.get() + 1);
                    e.state == 42
                },
                || 42,
                |e| e.state,
                |_| Some(i),
                |e| {
                    content_checks.set(content_checks.get() + 1);
                    e.content == i
                },
            );
            assert!(found.is_none());
            let entry = Arc::new(Dummy {
                state: 42,
                content: i,
            });
            cache.remember(1, index_key, i, Some(7), expected, None, entry);
        }
        // Without content indexing, 200 misses over 200 previous + 0..200 next
        // entries would perform ~60,000 state/content checks.
        assert!(
            state_checks.get() <= (count as usize) * 2,
            "expected O(N) state checks, got {}",
            state_checks.get()
        );
        assert!(
            content_checks.get() <= (count as usize) * 2,
            "expected O(N) content checks, got {}",
            content_checks.get()
        );

        // Out-of-order hit still succeeds in O(1).
        let (_, _, found) = cache.lookup(
            1,
            |e| e.state == 42,
            || 42,
            |e| e.state,
            |_| Some(123),
            |e| e.content == 123,
        );
        assert_eq!(found.map(|e| e.content), Some(123));
    }
}
