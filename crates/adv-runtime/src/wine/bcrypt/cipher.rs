//! Symmetric cipher state between two resets of a key's chaining vector.
use aes::cipher::{Array, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use aes::{Aes128, Aes192, Aes256, Block};
use ghash::GHash;
use ghash::universal_hash::UniversalHash;

use super::{ALG_AES, ALG_RC4, Status, status};

const BLOCK: usize = 16;

/// Wine's `enum chain_mode`.
const CBC: u32 = 0;
const ECB: u32 = 1;
const CFB: u32 = 2;
const GCM: u32 = 4;

pub(super) enum Aes {
    Aes128(Aes128),
    Aes192(Aes192),
    Aes256(Aes256),
}

impl Aes {
    fn new(key: &[u8]) -> Result<Self, Status> {
        let bad = |_| status::INVALID_PARAMETER;
        match key.len() {
            16 => Aes128::new_from_slice(key).map(Self::Aes128).map_err(bad),
            24 => Aes192::new_from_slice(key).map(Self::Aes192).map_err(bad),
            _ => Aes256::new_from_slice(key).map(Self::Aes256).map_err(bad),
        }
    }

    fn encrypt(&self, blocks: &mut [Block]) {
        match self {
            Self::Aes128(aes) => aes.encrypt_blocks(blocks),
            Self::Aes192(aes) => aes.encrypt_blocks(blocks),
            Self::Aes256(aes) => aes.encrypt_blocks(blocks),
        }
    }

    fn encrypt_block(&self, block: [u8; BLOCK]) -> [u8; BLOCK] {
        let mut block = [Array(block)];
        self.encrypt(&mut block);
        block[0].0
    }

    fn decrypt_block(&self, block: [u8; BLOCK]) -> [u8; BLOCK] {
        let mut block = Array(block);
        match self {
            Self::Aes128(aes) => aes.decrypt_block(&mut block),
            Self::Aes192(aes) => aes.decrypt_block(&mut block),
            Self::Aes256(aes) => aes.decrypt_block(&mut block),
        }
        block.0
    }
}

pub(super) struct Gcm {
    aes: Aes,
    hash: GHash,
    /// The counter block, whose last word the keystream increments.
    counter: [u8; BLOCK],
    /// The encrypted first counter block, which hides the tag.
    mask: [u8; BLOCK],
    authenticated: u64,
    length: u64,
}

pub(super) enum Cipher {
    Ecb(Aes),
    Cbc(Aes, [u8; BLOCK]),
    /// CFB with 8 bits of feedback, the default on Windows.
    Cfb(Aes, [u8; BLOCK]),
    Gcm(Box<Gcm>),
    Rc4 {
        state: [u8; 256],
        i: u8,
        j: u8,
    },
}

fn xor(a: [u8; BLOCK], b: &[u8]) -> [u8; BLOCK] {
    std::array::from_fn(|i| a[i] ^ b[i])
}

impl Cipher {
    /// A cipher at the start of its stream. An empty `vector` is zero.
    pub fn new(alg: u32, mode: u32, secret: &[u8], vector: &[u8]) -> Result<Self, Status> {
        if alg == ALG_RC4 {
            if !(1..=256).contains(&secret.len()) {
                return Err(status::INVALID_PARAMETER);
            }
            let mut state = std::array::from_fn(|i| i as u8);
            let mut j = 0u8;
            for i in 0..256 {
                j = j
                    .wrapping_add(state[i])
                    .wrapping_add(secret[i % secret.len()]);
                state.swap(i, j.into());
            }
            return Ok(Self::Rc4 { state, i: 0, j: 0 });
        }
        if alg != ALG_AES {
            return Err(status::NOT_SUPPORTED);
        }
        let aes = Aes::new(secret)?;
        let chain = || match vector {
            [] => Ok([0; BLOCK]),
            vector => vector.try_into().map_err(|_| status::INVALID_PARAMETER),
        };
        Ok(match mode {
            ECB => Self::Ecb(aes),
            CBC => Self::Cbc(aes, chain()?),
            CFB => Self::Cfb(aes, chain()?),
            GCM => {
                let nonce: [u8; 12] = vector.try_into().map_err(|_| status::INVALID_PARAMETER)?;
                let mut counter = [0; BLOCK];
                counter[..12].copy_from_slice(&nonce);
                counter[15] = 1;
                Self::Gcm(Box::new(Gcm {
                    hash: GHash::new(&Array(aes.encrypt_block([0; BLOCK]))),
                    mask: aes.encrypt_block(counter),
                    aes,
                    counter,
                    authenticated: 0,
                    length: 0,
                }))
            }
            _ => return Err(status::NOT_SUPPORTED),
        })
    }

    /// Bytes [`Self::apply`] takes at a time.
    pub fn block(&self) -> usize {
        match self {
            Self::Ecb(_) | Self::Cbc(..) => BLOCK,
            _ => 1,
        }
    }

    /// Data to authenticate, all of it before the first [`Self::apply`].
    pub fn authenticate(&mut self, data: &[u8]) -> Result<(), Status> {
        let Self::Gcm(gcm) = self else {
            return Err(status::NOT_SUPPORTED);
        };
        gcm.hash.update_padded(data);
        gcm.authenticated += data.len() as u64;
        Ok(())
    }

    /// Transform whole blocks in place. All but the last call of a GCM
    /// message pass a multiple of 16 bytes.
    pub fn apply(&mut self, encrypt: bool, data: &mut [u8]) {
        let blocks = data.as_chunks_mut::<BLOCK>().0;
        match self {
            Self::Ecb(aes) if encrypt => {
                blocks.iter_mut().for_each(|b| *b = aes.encrypt_block(*b));
            }
            Self::Ecb(aes) => blocks.iter_mut().for_each(|b| *b = aes.decrypt_block(*b)),
            Self::Cbc(aes, chain) if encrypt => {
                for block in blocks {
                    *block = aes.encrypt_block(xor(*block, chain));
                    *chain = *block;
                }
            }
            Self::Cbc(aes, chain) => {
                for block in blocks {
                    let next = *block;
                    *block = xor(aes.decrypt_block(next), chain);
                    *chain = next;
                }
            }
            Self::Cfb(aes, shift) => {
                for byte in data {
                    let output = *byte ^ aes.encrypt_block(*shift)[0];
                    shift.rotate_left(1);
                    shift[BLOCK - 1] = if encrypt { output } else { *byte };
                    *byte = output;
                }
            }
            Self::Gcm(gcm) => gcm.apply(encrypt, data),
            Self::Rc4 { state, i, j } => {
                for byte in data {
                    *i = i.wrapping_add(1);
                    let first = state[usize::from(*i)];
                    *j = j.wrapping_add(first);
                    state.swap((*i).into(), (*j).into());
                    let index = first.wrapping_add(state[usize::from(*i)]);
                    *byte ^= state[usize::from(index)];
                }
            }
        }
    }

    pub fn tag(&self) -> Result<[u8; BLOCK], Status> {
        let Self::Gcm(gcm) = self else {
            return Err(status::NOT_SUPPORTED);
        };
        let mut lengths = [0; BLOCK];
        lengths[..8].copy_from_slice(&(8 * gcm.authenticated).to_be_bytes());
        lengths[8..].copy_from_slice(&(8 * gcm.length).to_be_bytes());
        let mut hash = gcm.hash.clone();
        hash.update(&[Array(lengths)]);
        Ok(xor(gcm.mask, &hash.finalize()))
    }
}

impl Gcm {
    fn apply(&mut self, encrypt: bool, data: &mut [u8]) {
        self.length += data.len() as u64;
        if !encrypt {
            self.hash.update_padded(data);
        }
        let mut stream = [Block::default(); 64];
        for data in data.chunks_mut(stream.len() * BLOCK) {
            let stream = &mut stream[..data.len().div_ceil(BLOCK)];
            for block in stream.iter_mut() {
                let count = u32::from_be_bytes(self.counter[12..].try_into().unwrap());
                self.counter[12..].copy_from_slice(&count.wrapping_add(1).to_be_bytes());
                *block = Array(self.counter);
            }
            self.aes.encrypt(stream);
            for (byte, key) in data.iter_mut().zip(stream.iter().flatten()) {
                *byte ^= key;
            }
        }
        if encrypt {
            self.hash.update_padded(data);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    /// NIST SP 800-38A F.1.1, F.2.1, F.2.5 and F.3.7, two blocks each, and
    /// the RC4 vector of RFC 6229's 40-bit key.
    // spec: WINE-UNIX-9
    #[test]
    fn block_modes_match_the_nist_vectors() {
        let key = "2b7e151628aed2a6abf7158809cf4f3c";
        let long = "603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4";
        let iv = "000102030405060708090a0b0c0d0e0f";
        let text = "6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51";
        for (alg, mode, key, iv, text, expected) in [
            (
                ALG_AES,
                ECB,
                key,
                "",
                text,
                "3ad77bb40d7a3660a89ecaf32466ef97f5d3d58503b9699de785895a96fdbaaf",
            ),
            (
                ALG_AES,
                CBC,
                key,
                iv,
                text,
                "7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b2",
            ),
            (
                ALG_AES,
                CBC,
                long,
                iv,
                text,
                "f58c4c04d6e5f1ba779eabfb5f7bfbd69cfc4e967edb808d679f777bc6702c7d",
            ),
            (
                ALG_AES,
                CFB,
                key,
                iv,
                &text[..36],
                "3b79424c9c0dd436bace9e0ed4586a4f32b9",
            ),
            (
                ALG_RC4,
                CBC,
                "0102030405",
                "",
                "00000000000000000000000000000000",
                "b2396305f03dc027ccc3524a0a1118a8",
            ),
        ] {
            let start = || Cipher::new(alg, mode, &bytes(key), &bytes(iv)).unwrap();
            let mut data = bytes(text);
            // Wine passes one block per call.
            let mut cipher = start();
            let block = cipher.block();
            for block in data.chunks_mut(block) {
                cipher.apply(true, block);
            }
            assert_eq!(data, bytes(expected), "mode {mode}");
            start().apply(false, &mut data);
            assert_eq!(data, bytes(text), "mode {mode}");
        }
    }

    /// Test cases 2 and 4 of the GCM specification.
    // spec: WINE-UNIX-9
    #[test]
    fn gcm_matches_the_specification_vectors() {
        for (key, nonce, aad, text, expected, tag) in [
            (
                "00000000000000000000000000000000",
                "000000000000000000000000",
                "",
                "00000000000000000000000000000000",
                "0388dace60b6a392f328c2b971b2fe78",
                "ab6e47d42cec13bdf53a67b21257bddf",
            ),
            (
                "feffe9928665731c6d6a8f9467308308",
                "cafebabefacedbaddecaf888",
                "feedfacedeadbeeffeedfacedeadbeefabaddad2",
                "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a72\
                 1c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39",
                "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e\
                 21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091",
                "5bc94fbc3221a5db94fae95ae7121a47",
            ),
        ] {
            let mut data = bytes(text);
            for encrypt in [true, false] {
                let mut cipher = Cipher::new(ALG_AES, GCM, &bytes(key), &bytes(nonce)).unwrap();
                cipher.authenticate(&bytes(aad)).unwrap();
                let (head, tail) = data.split_at_mut(16);
                cipher.apply(encrypt, head);
                cipher.apply(encrypt, tail);
                assert_eq!(data, bytes(if encrypt { expected } else { text }));
                assert_eq!(cipher.tag().unwrap().to_vec(), bytes(tag));
            }
        }
        assert_eq!(
            Cipher::new(ALG_AES, GCM, &[0; 16], &[0; 16]).err(),
            Some(status::INVALID_PARAMETER)
        );
    }
}
