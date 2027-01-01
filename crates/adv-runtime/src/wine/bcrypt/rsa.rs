//! RSA keys in the layout of `BCRYPT_RSAKEY_BLOB`, over digests the caller
//! computed.
use rsa::hazmat::{rsa_decrypt_and_check, rsa_encrypt};
use rsa::rand_core::{OsRng, RngCore};
use rsa::traits::{PrivateKeyParts, PublicKeyParts};
use rsa::{BigUint, Pkcs1v15Encrypt, Pkcs1v15Sign, Pss, RsaPrivateKey, RsaPublicKey};
use sha1::{Digest, Sha1};
use sha2::{Sha256, Sha384, Sha512};

use super::{Status, status};

const PUBLIC: u32 = u32::from_le_bytes(*b"RSA1");
const PRIVATE: u32 = u32::from_le_bytes(*b"RSA2");
const FULL_PRIVATE: u32 = u32::from_le_bytes(*b"RSA3");
const HEADER: usize = 24;
/// The largest key Windows accepts.
const MAX_BITS: usize = 16384;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Hash {
    Md5,
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl Hash {
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "MD5" => Self::Md5,
            "SHA1" => Self::Sha1,
            "SHA256" => Self::Sha256,
            "SHA384" => Self::Sha384,
            "SHA512" => Self::Sha512,
            _ => return None,
        })
    }

    pub fn size(self) -> usize {
        match self {
            Self::Md5 => 16,
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }

    /// The DER of `DigestInfo` up to the digest (RFC 8017, section 9.2).
    fn prefix(self) -> &'static [u8] {
        match self {
            Self::Md5 => b"\x30\x20\x30\x0c\x06\x08\x2a\x86\x48\x86\xf7\x0d\x02\x05\x05\0\x04\x10",
            Self::Sha1 => b"\x30\x21\x30\x09\x06\x05\x2b\x0e\x03\x02\x1a\x05\0\x04\x14",
            Self::Sha256 => {
                b"\x30\x31\x30\x0d\x06\x09\x60\x86\x48\x01\x65\x03\x04\x02\x01\x05\0\x04\x20"
            }
            Self::Sha384 => {
                b"\x30\x41\x30\x0d\x06\x09\x60\x86\x48\x01\x65\x03\x04\x02\x02\x05\0\x04\x30"
            }
            Self::Sha512 => {
                b"\x30\x51\x30\x0d\x06\x09\x60\x86\x48\x01\x65\x03\x04\x02\x03\x05\0\x04\x40"
            }
        }
    }
}

/// How a signature pads its digest.
#[derive(Clone, Copy, Debug)]
pub(super) enum Signing {
    /// Without a hash, the digest goes in without a `DigestInfo`.
    Pkcs1(Option<Hash>),
    Pss(Hash, usize),
}

pub(super) enum Encryption {
    Pkcs1,
    Oaep(Hash, Vec<u8>),
}

fn pkcs1(hash: Option<Hash>) -> Pkcs1v15Sign {
    Pkcs1v15Sign {
        hash_len: hash.map(Hash::size),
        prefix: hash.map_or(&[][..], Hash::prefix).into(),
    }
}

fn pss(hash: Hash, salt: usize) -> Result<Pss, Status> {
    Ok(match hash {
        Hash::Md5 => return Err(status::NOT_SUPPORTED),
        Hash::Sha1 => Pss::new_with_salt::<Sha1>(salt),
        Hash::Sha256 => Pss::new_with_salt::<Sha256>(salt),
        Hash::Sha384 => Pss::new_with_salt::<Sha384>(salt),
        Hash::Sha512 => Pss::new_with_salt::<Sha512>(salt),
    })
}

fn hash_parts(hash: Hash, parts: &[&[u8]]) -> Result<Vec<u8>, Status> {
    fn compute<D: Digest>(parts: &[&[u8]]) -> Vec<u8> {
        let mut hasher = D::new();
        for part in parts {
            hasher.update(part);
        }
        hasher.finalize().to_vec()
    }
    Ok(match hash {
        Hash::Md5 => return Err(status::NOT_SUPPORTED),
        Hash::Sha1 => compute::<Sha1>(parts),
        Hash::Sha256 => compute::<Sha256>(parts),
        Hash::Sha384 => compute::<Sha384>(parts),
        Hash::Sha512 => compute::<Sha512>(parts),
    })
}

fn mgf1_xor(hash: Hash, seed: &[u8], out: &mut [u8]) -> Result<(), Status> {
    let h_len = hash.size();
    for (counter, chunk) in (0u32..).zip(out.chunks_mut(h_len)) {
        let mask = hash_parts(hash, &[seed, &counter.to_be_bytes()])?;
        for (dst, src) in chunk.iter_mut().zip(mask) {
            *dst ^= src;
        }
    }
    Ok(())
}

fn pad_be(bytes: &[u8], size: usize) -> Result<Vec<u8>, Status> {
    let pad = size
        .checked_sub(bytes.len())
        .ok_or(status::INVALID_PARAMETER)?;
    let mut out = vec![0; size];
    out[pad..].copy_from_slice(bytes);
    Ok(out)
}

/// RSAES-OAEP (RFC 8017, section 7.1) over arbitrary raw-byte labels.
fn oaep_encrypt(
    public: &RsaPublicKey,
    hash: Hash,
    label: &[u8],
    data: &[u8],
) -> Result<Vec<u8>, Status> {
    let l_hash = hash_parts(hash, &[label])?;
    let k = public.size();
    let h_len = hash.size();
    let max_len = k
        .checked_sub(2 * h_len + 2)
        .ok_or(status::INVALID_PARAMETER)?;
    if data.len() > max_len {
        return Err(status::INVALID_PARAMETER);
    }
    let mut em = vec![0u8; k];
    let (_, payload) = em.split_at_mut(1);
    let (seed, db) = payload.split_at_mut(h_len);
    OsRng.fill_bytes(seed);
    db[..h_len].copy_from_slice(&l_hash);
    let db_len = db.len();
    db[db_len - data.len() - 1] = 1;
    db[db_len - data.len()..].copy_from_slice(data);
    mgf1_xor(hash, seed, db)?;
    mgf1_xor(hash, db, seed)?;
    let m = BigUint::from_bytes_be(&em);
    let c = rsa_encrypt(public, &m).map_err(|_| status::INVALID_PARAMETER)?;
    pad_be(&c.to_bytes_be(), k)
}

fn oaep_decrypt(
    private: &RsaPrivateKey,
    hash: Hash,
    label: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, Status> {
    let k = private.size();
    let h_len = hash.size();
    let l_hash = hash_parts(hash, &[label])?;
    if ciphertext.len() != k || k < 2 * h_len + 2 {
        return Err(status::INVALID_PARAMETER);
    }
    let c = BigUint::from_bytes_be(ciphertext);
    let m = rsa_decrypt_and_check(private, Some(&mut OsRng), &c)
        .map_err(|_| status::INVALID_PARAMETER)?;
    let mut em = pad_be(&m.to_bytes_be(), k)?;
    let mut bad = em[0];
    let (_, payload) = em.split_at_mut(1);
    let (seed, db) = payload.split_at_mut(h_len);
    mgf1_xor(hash, db, seed)?;
    mgf1_xor(hash, seed, db)?;
    for (a, b) in db[..h_len].iter().zip(&l_hash) {
        bad |= a ^ b;
    }
    let mut looking = 1u8;
    let mut index = 0usize;
    for (i, &byte) in db[h_len..].iter().enumerate() {
        let is_zero = (u16::from(byte).wrapping_sub(1) >> 8) as u8 & 1;
        let is_one = (u16::from(byte ^ 1).wrapping_sub(1) >> 8) as u8 & 1;
        let mask = usize::from(looking & is_one).wrapping_neg();
        index = (index & !mask) | (i & mask);
        looking &= 1 ^ is_one;
        bad |= looking & (1 ^ is_zero);
    }
    bad |= looking;
    if bad != 0 {
        return Err(status::INVALID_PARAMETER);
    }
    Ok(db[h_len + index + 1..].to_vec())
}

pub(super) struct Key {
    public: RsaPublicKey,
    private: Option<RsaPrivateKey>,
}

impl Key {
    fn from_private(private: RsaPrivateKey) -> Self {
        Self {
            public: private.to_public_key(),
            private: Some(private),
        }
    }

    pub fn generate(bits: u32) -> Result<Self, Status> {
        let bits = bits as usize;
        if !(512..=MAX_BITS).contains(&bits) || !bits.is_multiple_of(64) {
            return Err(status::INVALID_PARAMETER);
        }
        // A blob leaves out the private exponent, which has more than one valid
        // value, so a key takes the one an import of its primes would.
        RsaPrivateKey::new(&mut OsRng, bits)
            .and_then(|key| {
                let [p, q] = [&key.primes()[0], &key.primes()[1]];
                RsaPrivateKey::from_p_q(p.clone(), q.clone(), key.e().clone())
            })
            .map(Self::from_private)
            .map_err(|_| status::INTERNAL_ERROR)
    }

    pub fn import(blob: &[u8], private: bool) -> Result<Self, Status> {
        let bad = status::INVALID_PARAMETER;
        let (header, mut rest) = blob.split_at_checked(HEADER).ok_or(bad)?;
        let word = |i: usize| u32::from_le_bytes(header[4 * i..][..4].try_into().unwrap());
        let mut take = |size: u32| {
            let (part, after) = rest.split_at_checked(size as usize).ok_or(bad)?;
            rest = after;
            Ok::<_, Status>(BigUint::from_bytes_be(part))
        };
        let (e, n) = (take(word(2))?, take(word(3))?);
        if n.bits() > MAX_BITS {
            return Err(bad);
        }
        if !private {
            return Ok(Self {
                public: RsaPublicKey::new_with_max_size(n, e, MAX_BITS).map_err(|_| bad)?,
                private: None,
            });
        }
        if !matches!(word(0), PRIVATE | FULL_PRIVATE) {
            return Err(bad);
        }
        let (p, q) = (take(word(4))?, take(word(5))?);
        // Either would underflow the totient.
        if p.bits() < 2 || q.bits() < 2 {
            return Err(bad);
        }
        let key = RsaPrivateKey::from_p_q(p, q, e).map_err(|_| bad)?;
        if *key.n() != n {
            return Err(bad);
        }
        Ok(Self::from_private(key))
    }

    /// A public blob, a private one with the primes, or a full one with the
    /// exponents as well.
    pub fn export(&self, private: bool, full: bool) -> Option<Vec<u8>> {
        let (n, e) = (self.public.n(), self.public.e().to_bytes_be());
        let size = self.size();
        let mut parts = vec![(e.len(), e), (size, n.to_bytes_be())];
        let mut primes = [0; 2];
        if private {
            let key = self.private.as_ref()?;
            let [p, q] = [&key.primes()[0], &key.primes()[1]];
            primes = [p, q].map(|prime| prime.bits().div_ceil(8));
            parts.extend([(primes[0], p.to_bytes_be()), (primes[1], q.to_bytes_be())]);
            if full {
                parts.extend([
                    (primes[0], key.dp()?.to_bytes_be()),
                    (primes[1], key.dq()?.to_bytes_be()),
                    (primes[0], key.crt_coefficient()?.to_bytes_be()),
                    (size, key.d().to_bytes_be()),
                ]);
            }
        }
        let magic = match (private, full) {
            (false, _) => PUBLIC,
            (true, false) => PRIVATE,
            (true, true) => FULL_PRIVATE,
        };
        let mut blob: Vec<u8> = [
            magic,
            n.bits() as u32,
            parts[0].0 as u32,
            size as u32,
            primes[0] as u32,
            primes[1] as u32,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
        for (size, part) in parts {
            blob.resize(blob.len() + size - part.len(), 0);
            blob.extend(part);
        }
        Some(blob)
    }

    /// Bytes of the modulus, a signature and a ciphertext.
    pub fn size(&self) -> usize {
        self.public.size()
    }

    pub fn is_private(&self) -> bool {
        self.private.is_some()
    }

    pub fn sign(&self, padding: Signing, digest: &[u8]) -> Result<Vec<u8>, Status> {
        let key = self.private.as_ref().ok_or(status::INVALID_PARAMETER)?;
        match padding {
            Signing::Pkcs1(hash) => key.sign_with_rng(&mut OsRng, pkcs1(hash), digest),
            Signing::Pss(hash, _) if digest.len() != hash.size() => {
                return Err(status::INVALID_PARAMETER);
            }
            Signing::Pss(hash, salt) => key.sign_with_rng(&mut OsRng, pss(hash, salt)?, digest),
        }
        .map_err(|_| status::INVALID_PARAMETER)
    }

    pub fn verify(&self, padding: Signing, digest: &[u8], signature: &[u8]) -> Result<(), Status> {
        let hash = match padding {
            Signing::Pkcs1(hash) => hash,
            Signing::Pss(hash, _) => Some(hash),
        };
        if hash.is_some_and(|hash| hash.size() != digest.len()) {
            return Err(status::INVALID_PARAMETER);
        }
        match padding {
            Signing::Pkcs1(hash) => self.public.verify(pkcs1(hash), digest, signature),
            Signing::Pss(hash, salt) => self.public.verify(pss(hash, salt)?, digest, signature),
        }
        .map_err(|_| status::INVALID_SIGNATURE)
    }

    pub fn encrypt(&self, padding: Encryption, data: &[u8]) -> Result<Vec<u8>, Status> {
        match padding {
            Encryption::Pkcs1 => self
                .public
                .encrypt(&mut OsRng, Pkcs1v15Encrypt, data)
                .map_err(|_| status::INVALID_PARAMETER),
            Encryption::Oaep(hash, label) => oaep_encrypt(&self.public, hash, &label, data),
        }
    }

    pub fn decrypt(&self, padding: Encryption, data: &[u8]) -> Result<Vec<u8>, Status> {
        let key = self.private.as_ref().ok_or(status::INVALID_PARAMETER)?;
        match padding {
            Encryption::Pkcs1 => key
                .decrypt_blinded(&mut OsRng, Pkcs1v15Encrypt, data)
                .map_err(|_| status::INVALID_PARAMETER),
            Encryption::Oaep(hash, label) => oaep_decrypt(key, hash, &label, data),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-UNIX-9
    #[test]
    fn keys_survive_their_blobs_and_reject_tampering() {
        let key = Key::generate(1024).unwrap();
        assert_eq!(Key::generate(500).err(), Some(status::INVALID_PARAMETER));
        let public = key.export(false, false).unwrap();
        assert_eq!(public.len(), HEADER + 3 + 128);
        let private = key.export(true, false).unwrap();
        assert_eq!(private.len(), public.len() + 128);
        let full = key.export(true, true).unwrap();
        assert_eq!(full.len(), private.len() + 3 * 64 + 128);
        let reader = Key::import(&public, false).unwrap();
        assert_eq!(reader.export(false, false).unwrap(), public);
        assert!(reader.export(true, false).is_none());
        for blob in [&private, &full] {
            let copy = Key::import(blob, true).unwrap();
            assert_eq!(copy.export(true, true).unwrap(), full);
        }
        for cut in [0, HEADER, private.len() - 1] {
            assert!(Key::import(&private[..cut], true).is_err());
        }
        let mut bad = private.clone();
        *bad.last_mut().unwrap() ^= 2;
        assert!(Key::import(&bad, true).is_err());

        for (padding, size) in [
            (Signing::Pkcs1(Some(Hash::Md5)), 16),
            (Signing::Pkcs1(Some(Hash::Sha1)), 20),
            (Signing::Pkcs1(Some(Hash::Sha512)), 64),
            (Signing::Pkcs1(None), 36),
            (Signing::Pss(Hash::Sha256, 32), 32),
            (Signing::Pss(Hash::Sha384, 0), 48),
        ] {
            let mut digest = vec![7; size];
            let mut signature = key.sign(padding, &digest).unwrap();
            assert_eq!(reader.verify(padding, &digest, &signature), Ok(()));
            assert!(reader.sign(padding, &digest).is_err());
            signature[9] ^= 1;
            let invalid = Err(status::INVALID_SIGNATURE);
            assert_eq!(reader.verify(padding, &digest, &signature), invalid);
            signature[9] ^= 1;
            digest[0] ^= 1;
            assert_eq!(reader.verify(padding, &digest, &signature), invalid);
        }
        let short = Err(status::INVALID_PARAMETER);
        let padding = Signing::Pkcs1(Some(Hash::Sha256));
        assert_eq!(reader.verify(padding, &[0; 20], &[0; 128]), short);

        let paddings: [fn() -> Encryption; 3] = [
            || Encryption::Pkcs1,
            || Encryption::Oaep(Hash::Sha256, b"label".to_vec()),
            || Encryption::Oaep(Hash::Sha256, vec![0xff, 0x00, 0x80]),
        ];
        for padding in paddings {
            let sealed = reader.encrypt(padding(), b"secret").unwrap();
            assert_eq!(key.decrypt(padding(), &sealed).unwrap(), b"secret");
            assert!(reader.decrypt(padding(), &sealed).is_err());
            assert!(reader.encrypt(padding(), &[0; 128]).is_err());
        }
    }

    // spec: WINE-UNIX-9
    #[test]
    fn oaep_matches_rsa_crate_and_accepts_raw_byte_labels() {
        use rsa::Oaep;

        let key = Key::generate(1536).unwrap();
        let private = key.private.as_ref().unwrap();
        for hash in [Hash::Sha1, Hash::Sha256, Hash::Sha384, Hash::Sha512] {
            for label in ["", "oaep-label"] {
                let make_ref = || {
                    let mut p = match hash {
                        Hash::Sha1 => Oaep::new::<Sha1>(),
                        Hash::Sha256 => Oaep::new::<Sha256>(),
                        Hash::Sha384 => Oaep::new::<Sha384>(),
                        Hash::Sha512 => Oaep::new::<Sha512>(),
                        Hash::Md5 => unreachable!(),
                    };
                    p.label = (!label.is_empty()).then(|| label.to_owned());
                    p
                };
                // Ours -> rsa::Oaep
                let ct = key
                    .encrypt(Encryption::Oaep(hash, label.as_bytes().to_vec()), b"hello")
                    .unwrap();
                assert_eq!(private.decrypt(make_ref(), &ct).unwrap(), b"hello");
                // rsa::Oaep -> ours
                let ct = key
                    .public
                    .encrypt(&mut OsRng, make_ref(), b"world")
                    .unwrap();
                assert_eq!(
                    key.decrypt(Encryption::Oaep(hash, label.as_bytes().to_vec()), &ct)
                        .unwrap(),
                    b"world"
                );
            }
            // Arbitrary non-UTF-8 raw byte label and empty plaintext.
            let raw = vec![0xff, 0x00, 0xfe, 0x80];
            for msg in [&b""[..], &b"binary-label-msg"[..]] {
                let ct = key
                    .encrypt(Encryption::Oaep(hash, raw.clone()), msg)
                    .unwrap();
                assert_eq!(
                    key.decrypt(Encryption::Oaep(hash, raw.clone()), &ct)
                        .unwrap(),
                    msg
                );
                assert_eq!(
                    key.decrypt(Encryption::Oaep(hash, vec![0xff, 0x01]), &ct),
                    Err(status::INVALID_PARAMETER)
                );
            }
        }
        assert_eq!(
            key.encrypt(Encryption::Oaep(Hash::Md5, vec![]), b"x"),
            Err(status::NOT_SUPPORTED)
        );
    }
}
