//! Wine Mono 10.4.1 AMD64 SHA256Managed. The JIT owns the method, its
//! partial blocks, padding and the final digest.
use super::{Access, Bytes, GuestAddressSpace, last_address, spans};
use crate::amd64::{Amd64State, Reg64};
use sha2::{Digest, Sha256, Sha256VarCore, compress256, digest::core_api::Block};

// Complete mscorlib image and the two JIT bodies with absolute call,
// safepoint and static field addresses masked. All eight static loads
// must read the same array of standard little-endian round constants.
const MSCORLIB: [u8; 32] = [
    212, 237, 12, 246, 3, 193, 153, 5, 27, 49, 191, 0, 213, 223, 6, 230, 163, 38, 181, 243, 102,
    92, 201, 166, 31, 3, 225, 109, 163, 132, 187, 101,
];
const HASH_DATA: [u8; 32] = [
    147, 125, 211, 114, 48, 193, 121, 243, 167, 159, 237, 104, 215, 56, 187, 1, 233, 102, 25, 209,
    217, 135, 96, 103, 48, 49, 12, 254, 171, 56, 18, 177,
];
const TRANSFORM: [u8; 32] = [
    90, 30, 155, 150, 189, 197, 101, 78, 13, 83, 125, 210, 187, 203, 35, 61, 87, 117, 117, 158,
    186, 76, 193, 21, 233, 149, 41, 128, 185, 127, 254, 25,
];
const ROUND_CONSTANTS: [u8; 32] = [
    116, 239, 115, 6, 231, 69, 45, 104, 89, 182, 70, 60, 228, 150, 184, 223, 48, 146, 95, 105, 225,
    178, 150, 158, 31, 63, 52, 187, 201, 198, 175, 4,
];

impl GuestAddressSpace {
    pub fn bind_mono_bcl(&mut self, image: &[u8]) {
        self.mono_bcl = Sha256::digest(image)[..] == MSCORLIB;
        self.mono_verified = None;
    }

    fn mono_body<const N: usize>(
        &self,
        rip: u64,
        relocations: &[usize],
        table_loads: &[usize],
        expected: [u8; 32],
    ) -> bool {
        let mut body = [0; N];
        if self.check(rip, N, Access::Execute).is_err() || self.read(rip, &mut body).is_err() {
            return false;
        }
        if spans(rip, N).any(|(at, _)| matches!(self.page(at).unwrap().bytes, Bytes::Shared(..))) {
            return false;
        }
        for &offset in relocations {
            body[offset..offset + 8].fill(0);
        }
        if let Some(&first) = table_loads.first() {
            let mut address = [0; 4];
            address.copy_from_slice(&body[first..first + 4]);
            for &offset in table_loads {
                if body[offset..offset + 4] != address {
                    return false;
                }
                body[offset..offset + 4].fill(0);
            }
        }
        Sha256::digest(body)[..] == expected
    }

    pub fn mono_sha256_entry(&self, rip: u64, trace_len: u64) -> bool {
        // The first trace ends at the safepoint helper call.
        trace_len == 83 && self.hash_data(rip)
    }

    fn hash_data(&self, rip: u64) -> bool {
        self.mono_bcl
            && self.mono_body::<665>(
                rip,
                &[
                    0x33, 0x48, 0x158, 0x188, 0x1a2, 0x1b8, 0x1e0, 0x200, 0x238, 0x280,
                ],
                &[],
                HASH_DATA,
            )
    }

    fn mono_word(&self, base: u64, offset: u64) -> Option<u64> {
        let mut bytes = [0; 8];
        self.read(base.checked_add(offset)?, &mut bytes).ok()?;
        Some(u64::from_le_bytes(bytes))
    }

    fn sha_transform(&self, transform: u64) -> bool {
        self.mono_body::<1988>(
            transform,
            &[
                0x3e, 0x50, 0xf8, 0x110, 0x12a, 0x140, 0x150, 0x1c0, 0x1f8, 0x268, 0x2a0, 0x310,
                0x348, 0x3b8, 0x3f0, 0x460, 0x4a0, 0x510, 0x550, 0x5c0, 0x5f8, 0x668, 0x788,
            ],
            &[0x17f, 0x224, 0x2ca, 0x372, 0x41a, 0x4cd, 0x580, 0x628],
            TRANSFORM,
        )
    }

    /// Fold complete blocks into the chaining state. A lazy binding
    /// can patch code past the entry trace, so watch both entire methods.
    pub fn mono_sha256_blocks(&mut self, state: &mut Amd64State) -> Option<u64> {
        let rip = state.rip;
        let size = state.regs[Reg64::R9 as usize];
        if !(64..=i32::MAX as u64).contains(&size) {
            return None;
        }
        let transform = self.mono_word(rip, 0x200)?;
        let key = (rip, self.code_generation());
        if self.mono_verified != Some(key) {
            if !self.hash_data(rip) || !self.sha_transform(transform) {
                return None;
            }
            self.watch_code(rip, 665);
            self.watch_code(transform, 1988);
            self.mono_verified = Some(key);
        }
        // Managed objects can move or change independently of code.
        let field = self.mono_word(transform, 0x17f)? as i32 as u64;
        let table = self.mono_word(field, 0)?;
        let mut words = [0; 256];
        if self.mono_word(table, 24)? != 64 {
            return None;
        }
        self.read(table.checked_add(32)?, &mut words).ok()?;
        if Sha256::digest(words)[..] != ROUND_CONSTANTS {
            return None;
        }
        let poll = self.mono_word(rip, 0x33)?;
        if self.mono_word(poll, 0)? & 1 != 0 {
            return None;
        }
        self.mono_prefix(state, size)?;
        Some(state.regs[Reg64::R9 as usize])
    }

    fn mono_prefix(&mut self, state: &mut Amd64State, size: u64) -> Option<()> {
        let this = state.regs[Reg64::Rcx as usize];
        let input = state.regs[Reg64::Rdx as usize];
        let start = state.regs[Reg64::R8 as usize];
        let end = start.checked_add(size)?;
        let count = self.mono_word(this, 0x40)?;
        if count % 64 != 0 || end > i32::MAX as u64 || end > self.mono_word(input, 0x18)? {
            return None;
        }
        let buffer = self.mono_word(this, 0x28)?;
        let chain = self.mono_word(this, 0x30)?;
        let schedule = self.mono_word(this, 0x38)?;
        if self.mono_word(buffer, 0x18)? != 64
            || self.mono_word(chain, 0x18)? != 8
            || self.mono_word(schedule, 0x18)? != 64
        {
            return None;
        }
        // Mono x64 has a 16-byte object header. An SZARRAY carries
        // bounds and length before its first element at offset 32.
        let len = (size & !63).min(256 * 1024);
        if len == 0 {
            return None;
        }
        let slice = input.checked_add(32)?.checked_add(start)?;
        let stack = state.regs[Reg64::Rsp as usize].checked_sub(0x98)?;
        let mut ranges = [
            (stack, 0x98, true),
            (this, 72, true),
            (input, 32, false),
            (slice, len, false),
            (buffer, 96, true),
            (chain, 64, true),
            (schedule, 288, true),
        ];
        for &(at, len, writable) in &ranges {
            last_address(at, len).ok()?;
            for (page, _) in spans(at, len as usize) {
                let page = self.page(page)?;
                if !page.permissions.read
                    || writable && !page.permissions.write
                    || page.permissions.execute
                    || matches!(page.bytes, Bytes::Shared(..))
                {
                    return None;
                }
            }
        }
        ranges.sort_unstable();
        if ranges.windows(2).any(|p| p[0].1 > p[1].0 - p[0].0) {
            return None;
        }
        let mut h = [0; 8];
        for (n, pair) in h.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let words = self.mono_word(chain, 32 + 8 * n as u64)?;
            pair[0] = words as u32;
            pair[1] = (words >> 32) as u32;
        }
        let mut bytes = [0; 4096];
        let mut blocks = [Block::<Sha256VarCore>::default(); 64];
        for offset in (0..len).step_by(bytes.len()) {
            let n = (len - offset).min(bytes.len() as u64) as usize;
            self.read(input + 32 + start + offset, &mut bytes[..n])
                .ok()?;
            for (dst, src) in blocks.iter_mut().zip(bytes[..n].as_chunks::<64>().0) {
                *dst = (*src).into();
            }
            compress256(&mut h, &blocks[..n / 64]);
        }
        // RustCrypto owns compression. Mono also exposes its last message
        // block and expanded schedule in two managed arrays.
        let last = ((len as usize - 64) % bytes.len())..;
        let block = bytes[last].first_chunk::<64>()?;
        self.write(buffer + 32, block).ok()?;
        self.write(
            schedule + 32,
            expanded_words(block).map(u32::to_le_bytes).as_flattened(),
        )
        .ok()?;
        self.write(chain + 32, h.map(u32::to_le_bytes).as_flattened())
            .ok()?;
        self.write(this + 64, &count.wrapping_add(len).to_le_bytes())
            .ok()?;
        state.regs[Reg64::R8 as usize] += len;
        state.regs[Reg64::R9 as usize] -= len;
        Some(())
    }
}

// SHA256Managed.SHA256Expand fills every element, even for the final
// iteration of a multi-block call. These are observable scratch bytes.
fn expanded_words(block: &[u8; 64]) -> [u32; 64] {
    use std::num::Wrapping;
    let mut words = [0u32; 64];
    for (dst, src) in words.iter_mut().zip(block.as_chunks::<4>().0) {
        *dst = u32::from_be_bytes(*src);
    }
    for i in 16..64 {
        let a = words[i - 15];
        let b = words[i - 2];
        let s0 = a.rotate_right(7) ^ a.rotate_right(18) ^ (a >> 3);
        let s1 = b.rotate_right(17) ^ b.rotate_right(19) ^ (b >> 10);
        words[i] =
            (Wrapping(words[i - 16]) + Wrapping(s0) + Wrapping(words[i - 7]) + Wrapping(s1)).0;
    }
    words
}

// spec: NAT-BODY-1
#[cfg(test)]
#[test]
fn managed_prefix_respects_offsets_and_leaves_the_partial_block() {
    use crate::amd64::Prot;
    let mut memory = GuestAddressSpace::new(4);
    memory.map_zeroed(0x1000, 0x4000, Prot::RW.into()).unwrap();
    let mut cpu = Amd64State::new(0);
    cpu.regs[Reg64::Rcx as usize] = 0x1000;
    cpu.regs[Reg64::Rdx as usize] = 0x1fc0;
    cpu.regs[Reg64::Rsp as usize] = 0x5000;
    cpu.regs[Reg64::R8 as usize] = 3;
    cpu.regs[Reg64::R9 as usize] = 170;
    for (at, word) in [
        (0x1028, 0x3000_u64),
        (0x1030, 0x3100),
        (0x1038, 0x3200),
        (0x1fd8, 173),
        (0x3018, 64),
        (0x3118, 8),
        (0x3218, 64),
    ] {
        memory.write(at, &word.to_le_bytes()).unwrap();
    }
    let bytes = std::array::from_fn::<_, 173, _>(|n| n as u8);
    memory.write(0x1fe0, &bytes).unwrap();
    memory.write(0x1040, &17u64.to_le_bytes()).unwrap();
    let original = cpu.regs;
    assert!(memory.mono_prefix(&mut cpu, 170).is_none());
    assert_eq!(cpu.regs, original);
    assert_eq!(memory.mono_word(0x3100, 32), Some(0));
    memory.write(0x1040, &64u64.to_le_bytes()).unwrap();
    memory.mono_prefix(&mut cpu, 170).unwrap();
    assert_eq!(cpu.regs[Reg64::R8 as usize], 131);
    assert_eq!(cpu.regs[Reg64::R9 as usize], 42);
    assert_eq!(memory.mono_word(0x1000, 64), Some(192));
    let mut expected = [0; 8];
    compress256(
        &mut expected,
        &[
            Block::<Sha256VarCore>::clone_from_slice(&bytes[3..67]),
            Block::<Sha256VarCore>::clone_from_slice(&bytes[67..131]),
        ],
    );
    let mut saved = [0; 64];
    memory.read(0x3020, &mut saved).unwrap();
    assert_eq!(saved, bytes[67..131]);
    assert_eq!(memory.mono_word(0x3200, 32), Some(0x4748494a_43444546));
    // Final two schedule words from the same offset and input in a
    // SHA256Managed.TransformBlock probe on the unaccelerated runtime.
    assert_eq!(
        memory.mono_word(0x3200, 32 + 62 * 4),
        Some(0xd318ff82_8220a723)
    );
    let mut actual = [0; 32];
    memory.read(0x3120, &mut actual).unwrap();
    assert_eq!(
        actual.as_slice(),
        expected.map(u32::to_le_bytes).as_flattened()
    );
}
