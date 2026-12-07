use adv_device::surface::Rect;
use std::hash::{Hash, Hasher};

/// Small stack-buffered XXH3-128 hasher that avoids initializing the 576-byte
/// streaming `Xxh3` state for the common <=128-byte keys in recording/damage.
pub(crate) struct SmallXxh3 {
    buf: [u8; 128],
    len: usize,
    stream: Option<Box<xxhash_rust::xxh3::Xxh3>>,
}

impl SmallXxh3 {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            buf: [0; 128],
            len: 0,
            stream: None,
        }
    }

    #[inline]
    pub(crate) fn digest128(self) -> u128 {
        match self.stream {
            Some(stream) => stream.digest128(),
            None => xxhash_rust::xxh3::xxh3_128(&self.buf[..self.len]),
        }
    }
}

impl Hasher for SmallXxh3 {
    #[inline]
    fn finish(&self) -> u64 {
        match &self.stream {
            Some(stream) => stream.digest(),
            None => xxhash_rust::xxh3::xxh3_64(&self.buf[..self.len]),
        }
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if let Some(stream) = &mut self.stream {
            stream.update(bytes);
            return;
        }
        let end = self.len + bytes.len();
        if end <= self.buf.len() {
            self.buf[self.len..end].copy_from_slice(bytes);
            self.len = end;
        } else {
            let mut stream = Box::new(xxhash_rust::xxh3::Xxh3::new());
            stream.update(&self.buf[..self.len]);
            stream.update(bytes);
            self.stream = Some(stream);
        }
    }
}

#[inline]
pub(crate) fn hash(value: impl Hash) -> u128 {
    let mut h = SmallXxh3::new();
    value.hash(&mut h);
    h.digest128()
}
pub(crate) fn rect(r: Rect) -> (u32, u32, u32, u32) {
    (r.x, r.y, r.w, r.h)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn streaming_hash(value: impl Hash) -> u128 {
        let mut h = xxhash_rust::xxh3::Xxh3::new();
        value.hash(&mut h);
        h.digest128()
    }

    #[test]
    fn small_xxh3_matches_streaming_xxh3_across_small_and_spilled_inputs() {
        assert_eq!(hash(0u64), streaming_hash(0u64));
        assert_eq!(
            hash((1u128, (2u32, 3u32, 4u32, 5u32), 7u8)),
            streaming_hash((1u128, (2u32, 3u32, 4u32, 5u32), 7u8))
        );
        let exact = [0x5Au8; 128];
        assert_eq!(hash(&exact[..]), streaming_hash(&exact[..]));
        let spilled = [0xA5u8; 300];
        assert_eq!(hash(&spilled[..]), streaming_hash(&spilled[..]));
    }
}
