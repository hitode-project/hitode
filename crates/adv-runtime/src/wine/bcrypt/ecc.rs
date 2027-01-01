//! ECDSA and ECDH on the NIST prime curves, over digests the caller computed.
//!
//! Field and scalar arithmetic is Montgomery multiplication on fixed-size
//! limbs. Operations on secrets take no data-dependent branch and index no
//! table by a secret. Nonces follow RFC 6979, so signing needs no entropy.
use std::sync::LazyLock;

use hmac::digest::KeyInit;
use hmac::{Hmac, Mac};
use rsa::rand_core::{OsRng, RngCore};
use sha2::{Sha256, Sha384, Sha512};

/// Enough for the 521 bits of the largest curve.
const LIMBS: usize = 9;
type Limbs = [u64; LIMBS];

const ZERO: Limbs = [0; LIMBS];
const ONE: Limbs = [1, 0, 0, 0, 0, 0, 0, 0, 0];

/// At most `8 * LIMBS` big-endian bytes.
fn from_bytes(bytes: &[u8]) -> Limbs {
    let mut limbs = ZERO;
    for (i, byte) in bytes.iter().rev().enumerate() {
        limbs[i / 8] |= u64::from(*byte) << (i % 8 * 8);
    }
    limbs
}

fn to_bytes(limbs: &Limbs, size: usize) -> Vec<u8> {
    (0..size)
        .rev()
        .map(|i| (limbs[i / 8] >> (i % 8 * 8)) as u8)
        .collect()
}

fn add(a: &Limbs, b: &Limbs) -> Limbs {
    let mut sum = ZERO;
    let mut carry = 0;
    for i in 0..LIMBS {
        carry += u128::from(a[i]) + u128::from(b[i]);
        sum[i] = carry as u64;
        carry >>= 64;
    }
    sum
}

/// The difference, and 1 if it borrowed.
fn sub(a: &Limbs, b: &Limbs) -> (Limbs, u64) {
    let mut difference = ZERO;
    let mut borrow = 0;
    for i in 0..LIMBS {
        let (d, first) = a[i].overflowing_sub(b[i]);
        let (d, second) = d.overflowing_sub(borrow);
        difference[i] = d;
        borrow = u64::from(first | second);
    }
    (difference, borrow)
}

/// `a` where `choice` is 0 and `b` where it is 1.
fn select(choice: u64, a: &Limbs, b: &Limbs) -> Limbs {
    let mask = choice.wrapping_neg();
    std::array::from_fn(|i| a[i] ^ (mask & (a[i] ^ b[i])))
}

fn is_zero(a: &Limbs) -> bool {
    a.iter().fold(0, |all, limb| all | limb) == 0
}

/// An odd modulus and what Montgomery multiplication by it needs.
struct Modulus {
    m: Limbs,
    len: usize,
    /// `-1 / m` modulo 2^64.
    inverse: u64,
    one: Limbs,
    square: Limbs,
}

impl Modulus {
    fn new(m: Limbs) -> Self {
        let len = LIMBS - m.iter().rev().take_while(|limb| **limb == 0).count();
        let mut inverse = 1u64;
        for _ in 0..6 {
            inverse = inverse.wrapping_mul(2u64.wrapping_sub(m[0].wrapping_mul(inverse)));
        }
        let mut modulus = Self {
            m,
            len,
            inverse: inverse.wrapping_neg(),
            one: ZERO,
            square: ZERO,
        };
        let mut power = ONE;
        for _ in 0..64 * len {
            power = modulus.add(&power, &power);
        }
        modulus.one = power;
        for _ in 0..64 * len {
            power = modulus.add(&power, &power);
        }
        modulus.square = power;
        modulus
    }

    /// `a` modulo the modulus, for `a` below twice that.
    fn reduce(&self, a: &Limbs) -> Limbs {
        let (difference, borrow) = sub(a, &self.m);
        select(borrow, &difference, a)
    }

    fn contains(&self, a: &Limbs) -> bool {
        sub(a, &self.m).1 == 1
    }

    fn add(&self, a: &Limbs, b: &Limbs) -> Limbs {
        self.reduce(&add(a, b))
    }

    fn sub(&self, a: &Limbs, b: &Limbs) -> Limbs {
        let (difference, borrow) = sub(a, b);
        select(borrow, &difference, &add(&difference, &self.m))
    }

    fn mul(&self, a: &Limbs, b: &Limbs) -> Limbs {
        let n = self.len;
        let mut t = [0u64; LIMBS + 2];
        for &a in &a[..n] {
            let mut carry = 0u128;
            for j in 0..n {
                carry += u128::from(t[j]) + u128::from(a) * u128::from(b[j]);
                t[j] = carry as u64;
                carry >>= 64;
            }
            carry += u128::from(t[n]);
            t[n] = carry as u64;
            t[n + 1] = (carry >> 64) as u64;
            let q = u128::from(t[0].wrapping_mul(self.inverse));
            let mut carry = (u128::from(t[0]) + q * u128::from(self.m[0])) >> 64;
            for j in 1..n {
                carry += u128::from(t[j]) + q * u128::from(self.m[j]);
                t[j - 1] = carry as u64;
                carry >>= 64;
            }
            carry += u128::from(t[n]);
            t[n - 1] = carry as u64;
            t[n] = t[n + 1] + (carry >> 64) as u64;
        }
        t[n + 1] = 0;
        self.reduce(&std::array::from_fn(|i| t[i]))
    }

    /// Into and out of Montgomery form.
    fn enter(&self, a: &Limbs) -> Limbs {
        self.mul(a, &self.square)
    }
    fn leave(&self, a: &Limbs) -> Limbs {
        self.mul(a, &ONE)
    }

    /// The inverse of `a` by Fermat, which branches only on the modulus.
    fn invert(&self, a: &Limbs) -> Limbs {
        let mut two = ZERO;
        two[0] = 2;
        let exponent = sub(&self.m, &two).0;
        let mut power = self.one;
        for bit in (0..64 * self.len).rev() {
            power = self.mul(&power, &power);
            if exponent[bit / 64] >> (bit % 64) & 1 == 1 {
                power = self.mul(&power, a);
            }
        }
        power
    }
}

/// Homogeneous projective coordinates in Montgomery form.
#[derive(Clone, Copy)]
struct Point {
    x: Limbs,
    y: Limbs,
    z: Limbs,
}

pub(super) struct Curve {
    pub bits: u32,
    /// Bytes of a coordinate, a scalar and half a signature.
    pub size: usize,
    p: Modulus,
    n: Modulus,
    b: Limbs,
    g: Point,
}

impl Curve {
    fn new(bits: u32, [p, n, b, x, y]: [&str; 5]) -> Self {
        let parse = |hex: &str| {
            let mut limbs = ZERO;
            for (i, digit) in hex.bytes().rev().enumerate() {
                let digit = (digit as char).to_digit(16).unwrap();
                limbs[i / 16] |= u64::from(digit) << (i % 16 * 4);
            }
            limbs
        };
        let p = Modulus::new(parse(p));
        Self {
            bits,
            size: bits.div_ceil(8) as usize,
            n: Modulus::new(parse(n)),
            b: p.enter(&parse(b)),
            g: Point {
                x: p.enter(&parse(x)),
                y: p.enter(&parse(y)),
                z: p.one,
            },
            p,
        }
    }

    /// The complete addition of Renes, Costello and Batina for `a = -3`
    /// (EUROCRYPT 2016, algorithm 4), which also doubles and takes infinity.
    fn add(&self, l: &Point, r: &Point) -> Point {
        let p = &self.p;
        let (add, sub, mul) = (
            |a: &Limbs, b: &Limbs| p.add(a, b),
            |a: &Limbs, b: &Limbs| p.sub(a, b),
            |a: &Limbs, b: &Limbs| p.mul(a, b),
        );
        let triple = |a: &Limbs| add(&add(a, a), a);
        let (xx, yy, zz) = (mul(&l.x, &r.x), mul(&l.y, &r.y), mul(&l.z, &r.z));
        let cross = |a: (&Limbs, &Limbs), b: (&Limbs, &Limbs), squares: Limbs| {
            sub(&mul(&add(a.0, a.1), &add(b.0, b.1)), &squares)
        };
        let xy = cross((&l.x, &l.y), (&r.x, &r.y), add(&xx, &yy));
        let yz = cross((&l.y, &l.z), (&r.y, &r.z), add(&yy, &zz));
        let xz = cross((&l.x, &l.z), (&r.x, &r.z), add(&xx, &zz));
        let bzz = triple(&sub(&xz, &mul(&self.b, &zz)));
        let (low, high) = (sub(&yy, &bzz), add(&yy, &bzz));
        let zz = triple(&zz);
        let bxz = triple(&sub(&mul(&self.b, &xz), &add(&zz, &xx)));
        let xx = sub(&triple(&xx), &zz);
        Point {
            x: sub(&mul(&high, &xy), &mul(&yz, &bxz)),
            y: add(&mul(&high, &low), &mul(&xx, &bxz)),
            z: add(&mul(&low, &yz), &mul(&xy, &xx)),
        }
    }

    fn mul(&self, point: &Point, scalar: &Limbs) -> Point {
        let infinity = Point {
            x: ZERO,
            y: self.p.one,
            z: ZERO,
        };
        let mut table = [infinity; 16];
        for i in 1..16 {
            table[i] = self.add(&table[i - 1], point);
        }
        let mut sum = infinity;
        for i in (0..2 * self.size).rev() {
            for _ in 0..4 {
                sum = self.add(&sum, &sum);
            }
            let digit = scalar[i / 16] >> (i % 16 * 4) & 15;
            let mut entry = infinity;
            for (j, candidate) in (0u64..).zip(&table) {
                // 1 for the digit's entry only.
                let choice = ((j ^ digit).wrapping_sub(1)) >> 63;
                entry = Point {
                    x: select(choice, &entry.x, &candidate.x),
                    y: select(choice, &entry.y, &candidate.y),
                    z: select(choice, &entry.z, &candidate.z),
                };
            }
            sum = self.add(&sum, &entry);
        }
        sum
    }

    /// The coordinates of a point, unless it is infinity.
    fn affine(&self, point: &Point) -> Option<[Limbs; 2]> {
        if is_zero(&point.z) {
            return None;
        }
        let z = self.p.invert(&point.z);
        Some([point.x, point.y].map(|v| self.p.leave(&self.p.mul(&v, &z))))
    }

    fn point(&self, [x, y]: &[Limbs; 2]) -> Point {
        Point {
            x: self.p.enter(x),
            y: self.p.enter(y),
            z: self.p.one,
        }
    }

    fn on_curve(&self, at: &[Limbs; 2]) -> bool {
        let p = &self.p;
        let Point { x, y, .. } = self.point(at);
        let three = p.add(&p.add(&p.one, &p.one), &p.one);
        let slope = p.sub(&p.mul(&x, &x), &three);
        at.iter().all(|v| p.contains(v)) && p.mul(&y, &y) == p.add(&p.mul(&slope, &x), &self.b)
    }

    /// The leftmost bits of a digest, as many as the order has.
    fn digest(&self, digest: &[u8]) -> Limbs {
        let mut value = from_bytes(&digest[..digest.len().min(self.size)]);
        let excess = 8 * self.size as u32 - self.bits;
        if digest.len() >= self.size && excess != 0 {
            for i in 0..LIMBS {
                let above = value.get(i + 1).copied().unwrap_or(0);
                value[i] = value[i] >> excess | above << (64 - excess);
            }
        }
        value
    }

    /// Whether a scalar is in `1..n`.
    fn is_scalar(&self, a: &Limbs) -> bool {
        !is_zero(a) && self.n.contains(a)
    }
}

/// The curves by the number Wine gives them, less one.
static CURVES: LazyLock<[Curve; 3]> = LazyLock::new(|| {
    [
        Curve::new(
            256,
            [
                "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff",
                "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551",
                "5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b",
                "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296",
                "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5",
            ],
        ),
        Curve::new(
            384,
            [
                "fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe\
                 ffffffff0000000000000000ffffffff",
                "ffffffffffffffffffffffffffffffffffffffffffffffffc7634d81f4372ddf\
                 581a0db248b0a77aecec196accc52973",
                "b3312fa7e23ee7e4988e056be3f82d19181d9c6efe8141120314088f5013875a\
                 c656398d8a2ed19d2a85c8edd3ec2aef",
                "aa87ca22be8b05378eb1c71ef320ad746e1d3b628ba79b9859f741e082542a38\
                 5502f25dbf55296c3a545e3872760ab7",
                "3617de4a96262c6f5d9e98bf9292dc29f8f41dbd289a147ce9da3113b5f0b8c0\
                 0a60b1ce1d7e819d7a431d7c90ea0e5f",
            ],
        ),
        Curve::new(
            521,
            [
                "01ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\
                 ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\
                 ff",
                "01fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\
                 ffa51868783bf2f966b7fcc0148f709a5d03bb5c9b8899c47aebb6fb71e913864\
                 09",
                "0051953eb9618e1c9a1f929a21a0b68540eea2da725b99b315f3b8b489918ef10\
                 9e156193951ec7e937b1652c0bd3bb1bf073573df883d2c34f1ef451fd46b503f\
                 00",
                "00c6858e06b70404e9cd9e3ecb662395b4429c648139053fb521f828af606b4d3\
                 dbaa14b5e77efe75928fe1dc127a2ffa8de3348b3c1856a429bf97e7e31c2e5bd\
                 66",
                "011839296a789a3bc0045c8a5fb42c7d1bd998f54449579b446817afbd17273e6\
                 62c97ee72995ef42640c550b9013fad0761353c7086a272c24088be94769fd166\
                 50",
            ],
        ),
    ]
});

/// Wine's curve numbers are 1 to 3.
pub(super) fn curve(number: u32) -> Option<&'static Curve> {
    CURVES.get(number.checked_sub(1)? as usize)
}

/// The nonces RFC 6979 derives from a private key and a digest.
struct Nonces<M> {
    k: Vec<u8>,
    v: Vec<u8>,
    mac: std::marker::PhantomData<M>,
}

impl<M: Mac + KeyInit> Nonces<M> {
    fn new(seed: &[u8]) -> Self {
        let size = M::output_size();
        let mut nonces = Self {
            k: vec![0; size],
            v: vec![1; size],
            mac: std::marker::PhantomData,
        };
        nonces.update(&[&[0], seed]);
        nonces.update(&[&[1], seed]);
        nonces
    }

    fn mac(&self, parts: &[&[u8]]) -> Vec<u8> {
        let mut mac = <M as KeyInit>::new_from_slice(&self.k).expect("HMAC takes any key");
        mac.update(&self.v);
        for part in parts {
            mac.update(part);
        }
        mac.finalize().into_bytes().to_vec()
    }

    fn update(&mut self, parts: &[&[u8]]) {
        self.k = self.mac(parts);
        self.v = self.mac(&[]);
    }

    fn next(&mut self, curve: &Curve) -> Limbs {
        loop {
            let mut bytes = Vec::new();
            while bytes.len() < curve.size {
                self.v = self.mac(&[]);
                bytes.extend_from_slice(&self.v);
            }
            let k = curve.digest(&bytes);
            if curve.is_scalar(&k) {
                return k;
            }
            self.update(&[&[0]]);
        }
    }
}

pub(super) struct Key {
    pub curve: &'static Curve,
    public: [Limbs; 2],
    private: Option<Limbs>,
}

impl Key {
    fn from_private(curve: &'static Curve, d: Limbs) -> Option<Self> {
        if !curve.is_scalar(&d) {
            return None;
        }
        Some(Self {
            curve,
            public: curve.affine(&curve.mul(&curve.g, &d))?,
            private: Some(d),
        })
    }

    pub fn generate(curve: &'static Curve) -> Option<Self> {
        let mut bytes = vec![0; curve.size];
        loop {
            OsRng.try_fill_bytes(&mut bytes).ok()?;
            bytes[0] &= 0xff >> (8 * curve.size as u32 - curve.bits);
            if let Some(key) = Self::from_private(curve, from_bytes(&bytes)) {
                return Some(key);
            }
        }
    }

    /// The big-endian `X || Y` of a public blob, or `X || Y || d`. A private
    /// blob may leave the public point zero.
    pub fn import(curve: &'static Curve, blob: &[u8], private: bool) -> Option<Self> {
        let mut parts = blob.chunks_exact(curve.size).map(from_bytes);
        let public = [parts.next()?, parts.next()?];
        if private {
            let key = Self::from_private(curve, parts.next()?)?;
            return (key.public == public || public.iter().all(is_zero)).then_some(key);
        }
        curve.on_curve(&public).then_some(Self {
            curve,
            public,
            private: None,
        })
    }

    pub fn is_private(&self) -> bool {
        self.private.is_some()
    }

    pub fn export(&self, private: bool) -> Option<Vec<u8>> {
        let mut parts = self.public.to_vec();
        if private {
            parts.push(self.private?);
        }
        Some(
            parts
                .iter()
                .flat_map(|part| to_bytes(part, self.curve.size))
                .collect(),
        )
    }

    /// `r || s` over a digest.
    pub fn sign(&self, digest: &[u8]) -> Option<Vec<u8>> {
        let (curve, d) = (self.curve, self.private?);
        let n = &curve.n;
        let e = n.reduce(&curve.digest(digest));
        let mut seed = to_bytes(&d, curve.size);
        seed.extend(to_bytes(&e, curve.size));
        let mut next: Box<dyn FnMut() -> Limbs> = match curve.bits {
            256 => {
                let mut nonces = Nonces::<Hmac<Sha256>>::new(&seed);
                Box::new(move || nonces.next(curve))
            }
            384 => {
                let mut nonces = Nonces::<Hmac<Sha384>>::new(&seed);
                Box::new(move || nonces.next(curve))
            }
            _ => {
                let mut nonces = Nonces::<Hmac<Sha512>>::new(&seed);
                Box::new(move || nonces.next(curve))
            }
        };
        loop {
            let k = next();
            let r = n.reduce(&curve.affine(&curve.mul(&curve.g, &k))?[0]);
            let sum = n.add(&n.enter(&e), &n.mul(&n.enter(&r), &n.enter(&d)));
            let s = n.leave(&n.mul(&n.invert(&n.enter(&k)), &sum));
            if !is_zero(&r) && !is_zero(&s) {
                let mut signature = to_bytes(&r, curve.size);
                signature.extend(to_bytes(&s, curve.size));
                return Some(signature);
            }
        }
    }

    pub fn verify(&self, digest: &[u8], signature: &[u8]) -> bool {
        let curve = self.curve;
        if signature.len() != 2 * curve.size {
            return false;
        }
        let (r, s) = signature.split_at(curve.size);
        let (r, s) = (from_bytes(r), from_bytes(s));
        if !curve.is_scalar(&r) || !curve.is_scalar(&s) {
            return false;
        }
        let n = &curve.n;
        let w = n.invert(&n.enter(&s));
        // A Montgomery factor and a plain one give a plain product.
        let u1 = n.mul(&n.reduce(&curve.digest(digest)), &w);
        let u2 = n.mul(&r, &w);
        let sum = curve.add(
            &curve.mul(&curve.g, &u1),
            &curve.mul(&curve.point(&self.public), &u2),
        );
        curve.affine(&sum).is_some_and(|[x, _]| n.reduce(&x) == r)
    }

    /// The big-endian x coordinate both keys agree on.
    pub fn agree(&self, peer: &Self) -> Option<Vec<u8>> {
        let curve = self.curve;
        if curve.bits != peer.curve.bits {
            return None;
        }
        let shared = curve.mul(&curve.point(&peer.public), &self.private?);
        Some(to_bytes(&curve.affine(&shared)?[0], curve.size))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest;

    fn bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    fn private(curve: &'static Curve, d: &str) -> Key {
        let mut blob = vec![0; 2 * curve.size];
        blob.extend(bytes(d));
        Key::import(curve, &blob, true).unwrap()
    }

    /// RFC 6979 A.2.5 to A.2.7, message "sample" under the curve's own hash.
    // spec: WINE-UNIX-9
    #[test]
    fn signatures_match_the_rfc_6979_vectors() {
        let message = b"sample";
        for (number, digest, d, r, s) in [
            (
                1,
                Sha256::digest(message).to_vec(),
                "c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721",
                "efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716",
                "f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8",
            ),
            (
                2,
                Sha384::digest(message).to_vec(),
                "6b9d3dad2e1b8c1c05b19875b6659f4de23c3b667bf297ba9aa47740787137d8\
                 96d5724e4c70a825f872c9ea60d2edf5",
                "94edbb92a5ecb8aad4736e56c691916b3f88140666ce9fa73d64c4ea95ad133c\
                 81a648152e44acf96e36dd1e80fabe46",
                "99ef4aeb15f178cea1fe40db2603138f130e740a19624526203b6351d0a3a94f\
                 a329c145786e679e7b82c71a38628ac8",
            ),
            (
                3,
                Sha512::digest(message).to_vec(),
                "00fad06daa62ba3b25d2fb40133da757205de67f5bb0018fee8c86e1b68c7e75\
                 caa896eb32f1f47c70855836a6d16fcc1466f6d8fbec67db89ec0c08b0e996b8\
                 3538",
                "00c328fafcbd79dd77850370c46325d987cb525569fb63c5d3bc53950e6d4c5f\
                 174e25a1ee9017b5d450606add152b534931d7d4e8455cc91f9b15bf05ec36e3\
                 77fa",
                "00617cce7cf5064806c467f678d3b4080d6f1cc50af26ca209417308281b68af\
                 282623eaa63e5b5c0723d8b8c37ff0777b1a20f8ccb1dccc43997f1ee0e44da4\
                 a67a",
            ),
        ] {
            let curve = curve(number).unwrap();
            let key = private(curve, d);
            let signature = key.sign(&digest).unwrap();
            assert_eq!(signature, [bytes(r), bytes(s)].concat());
            let public = Key::import(curve, &key.export(false).unwrap(), false).unwrap();
            assert!(public.export(true).is_none() && public.sign(&digest).is_none());
            assert!(public.verify(&digest, &signature));
            for at in [0, curve.size - 1, curve.size, 2 * curve.size - 1] {
                let mut bad = signature.clone();
                bad[at] ^= 1;
                assert!(!public.verify(&digest, &bad));
            }
            let mut other = digest.clone();
            other[0] ^= 0x80;
            assert!(!public.verify(&other, &signature));
            assert!(!public.verify(&digest, &signature[1..]));
            assert!(!public.verify(&digest, &vec![0; 2 * curve.size]));
        }
    }

    // spec: WINE-UNIX-9
    #[test]
    fn curves_have_their_order_and_reject_foreign_points() {
        for number in 1..=3 {
            let curve = curve(number).unwrap();
            let g = curve.affine(&curve.g).unwrap();
            assert!(curve.on_curve(&g));
            assert!(curve.affine(&curve.mul(&curve.g, &curve.n.m)).is_none());
            let last = curve.mul(&curve.g, &sub(&curve.n.m, &ONE).0);
            let [x, y] = curve.affine(&last).unwrap();
            assert_eq!((x, curve.p.add(&y, &g[1])), (g[0], ZERO));

            let mut blob = [to_bytes(&g[0], curve.size), to_bytes(&g[1], curve.size)].concat();
            assert!(Key::import(curve, &blob, false).is_some());
            *blob.last_mut().unwrap() ^= 1;
            assert!(Key::import(curve, &blob, false).is_none());
            assert!(Key::import(curve, &blob[1..], false).is_none());
            blob.extend(to_bytes(&ONE, curve.size));
            assert!(Key::import(curve, &blob, true).is_none());
            for d in [ZERO, curve.n.m] {
                assert!(Key::from_private(curve, d).is_none());
            }
        }
        assert!(curve(0).is_none() && curve(4).is_none());
    }

    // spec: WINE-UNIX-9
    #[test]
    fn generated_keys_agree_and_sign_digests_of_any_length() {
        for number in 1..=3 {
            let curve = curve(number).unwrap();
            let [a, b] = [(); 2].map(|()| Key::generate(curve).unwrap());
            assert_eq!(a.agree(&b).unwrap(), b.agree(&a).unwrap());
            for length in [1, 20, 32, 48, 64, 80] {
                let digest = vec![0xff; length];
                let signature = a.sign(&digest).unwrap();
                assert!(a.verify(&digest, &signature));
                assert!(!b.verify(&digest, &signature));
            }
        }
    }
}
