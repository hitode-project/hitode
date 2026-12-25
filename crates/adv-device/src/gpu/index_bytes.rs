//! Immutable index snapshots retain their maximum across queue retries.
use std::{
    hash::{Hash, Hasher},
    ops::{Deref, DerefMut},
    sync::{Arc, OnceLock},
};
#[derive(Clone, Debug)]
struct Storage {
    bytes: Vec<u32>,
    maximum: OnceLock<Option<u32>>,
    digest: OnceLock<[u64; 2]>,
}
#[derive(Clone, Debug)]
pub struct IndexBytes(Arc<Storage>);
impl IndexBytes {
    pub fn maximum(&self) -> Option<u32> {
        *self
            .0
            .maximum
            .get_or_init(|| self.0.bytes.iter().max().copied())
    }
    pub fn rebase(&mut self, first: u32) {
        let maximum = self.maximum().map(|n| n - first);
        let storage = Arc::make_mut(&mut self.0);
        for index in &mut storage.bytes {
            *index -= first;
        }
        storage.maximum = OnceLock::from(maximum);
        storage.digest.take();
    }
}
fn index_digest(words: &[u32]) -> [u64; 2] {
    let mut a = 0x9e37_79b9_7f4a_7c15_u64 ^ (words.len() as u64);
    let mut b = 0xbf58_476d_1ce4_e5b9_u64 ^ ((words.len() as u64).rotate_left(32));
    for chunk in words.chunks(2) {
        let w = u64::from(chunk[0]) | (u64::from(*chunk.get(1).unwrap_or(&0)) << 32);
        a = (a ^ w).wrapping_mul(0x94d0_49bb_1331_11eb);
        a ^= a >> 27;
        b = (b.rotate_left(13) ^ w).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    }
    [a ^ (a >> 31), b ^ (b >> 29)]
}
impl From<Vec<u32>> for IndexBytes {
    fn from(bytes: Vec<u32>) -> Self {
        let maximum = bytes.iter().max().copied();
        Self(Arc::new(Storage {
            bytes,
            maximum: OnceLock::from(maximum),
            digest: OnceLock::new(),
        }))
    }
}
impl FromIterator<u32> for IndexBytes {
    fn from_iter<T: IntoIterator<Item = u32>>(indices: T) -> Self {
        let mut maximum = None;
        let bytes = indices
            .into_iter()
            .inspect(|&n| maximum = Some(maximum.map_or(n, |old: u32| old.max(n))))
            .collect();
        Self(Arc::new(Storage {
            bytes,
            maximum: OnceLock::from(maximum),
            digest: OnceLock::new(),
        }))
    }
}
impl Deref for IndexBytes {
    type Target = Vec<u32>;
    fn deref(&self) -> &Vec<u32> {
        &self.0.bytes
    }
}
impl DerefMut for IndexBytes {
    fn deref_mut(&mut self) -> &mut Vec<u32> {
        let storage = Arc::make_mut(&mut self.0);
        storage.maximum.take();
        storage.digest.take();
        &mut storage.bytes
    }
}
impl PartialEq for IndexBytes {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0.bytes == other.0.bytes
    }
}
impl Eq for IndexBytes {}
impl Hash for IndexBytes {
    fn hash<H: Hasher>(&self, state: &mut H) {
        if self.0.bytes.len() <= 16 {
            self.0.bytes.hash(state);
        } else {
            let [a, b] = *self.0.digest.get_or_init(|| index_digest(&self.0.bytes));
            self.0.bytes.len().hash(state);
            a.hash(state);
            b.hash(state);
        }
    }
}

// spec: GFX-REC-1
#[test]
fn mutating_indices_refreshes_the_maximum_without_changing_snapshots() {
    let mut indices = IndexBytes::from(vec![1, 2, 3]);
    let captured = indices.clone();
    indices[2] = 99;
    assert_eq!(indices.maximum(), Some(99));
    assert_eq!(captured.maximum(), Some(3));
    indices.pop();
    indices.rebase(1);
    assert_eq!(indices.maximum(), Some(1));
    indices.clear();
    assert_eq!(indices.maximum(), None);
}
