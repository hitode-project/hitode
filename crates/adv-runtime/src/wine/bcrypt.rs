//! The Unix side of Wine 11's `bcrypt.dll`, for processes of both widths.
//!
//! Wine takes its asymmetric keys and symmetric ciphers from GnuTLS and
//! exports no call table without it, so host Rust answers the calls instead
//! (WINE-UNIX-9). `bcrypt.dll` keeps algorithm handles, hashes, padding and
//! chaining between calls. Here are the cipher streams and the key pairs,
//! which a guest key names by a number in its private words.
use std::collections::HashMap;
use std::sync::Arc;

use adv_abi::Registry;
use adv_cpu::backend::{Backend, Guest, GuestExt, Prot};
use adv_machine::{Conv, Env, Machine, Outcome};

mod cipher;
mod ecc;
mod rsa;

use cipher::Cipher;
use rsa::{Encryption, Hash, Signing};

pub(super) const MODULE: &str = "bcrypt.dll";

type Status = u32;

mod status {
    pub use adv_nt::status::{
        ACCESS_VIOLATION, INVALID_HANDLE, INVALID_PARAMETER, NOT_SUPPORTED, SUCCESS,
    };
    pub const BUFFER_TOO_SMALL: u32 = 0xc000_0023;
    pub const INTERNAL_ERROR: u32 = 0xc000_00e5;
    pub const INVALID_SIGNATURE: u32 = 0xc000_a000;
}

/// Wine's `enum alg_id`, whose values index `builtin_algorithms`.
const ALG_AES: u32 = 1;
const ALG_RC4: u32 = 2;
const ALG_RSA: u32 = 10;
const ALG_ECDH: u32 = 12;
const ALG_ECDH_P521: u32 = 15;
const ALG_RSA_SIGN: u32 = 16;
const ALG_ECDSA: u32 = 17;
const ALG_ECDSA_P521: u32 = 20;

/// `struct key`: an object header of a magic and an algorithm, three private
/// 64-bit words for the Unix side, then what the kind of key needs. Offsets up
/// to [`TAIL`] are those of both widths.
const ALGORITHM: u64 = 4;
/// The number of the key's state in [`Keys`], or 0.
const PRIVATE: u64 = 8;
/// The chaining mode of a symmetric key, the bits of an asymmetric one.
const MODE: u64 = 0x20;
/// The curve of an asymmetric key, 1 to 3 for P-256, P-384 and P-521.
const CURVE: u64 = 0x24;
/// The vector and the secret of a symmetric key, each a pointer and a length.
const TAIL: u64 = 0x28;

const PAD_PKCS1: u32 = 2;
const PAD_OAEP: u32 = 4;
const PAD_PSS: u32 = 8;

/// `KEY_EXPORT_FLAG_*` and `KEY_IMPORT_FLAG_*`.
const BLOB_PUBLIC: u32 = 1;
const EXPORT_RSA_FULL: u32 = 2;
const EXPORT_DH_PARAMETERS: u32 = 4;
const IMPORT_DH_PARAMETERS: u32 = 2;

/// The largest blob, digest or message of a call on a key pair.
const MAX_INPUT: u32 = 1 << 20;
/// The end of guest addresses, below which offsets cannot overflow.
const USER_END: u64 = 1 << 47;
/// Bytes of a message in host memory at once.
const CHUNK: usize = 1 << 16;

/// The calls by their number, Wine's `enum bcrypt_funcs`.
const NAMES: [&str; 18] = [
    "process_attach",
    "process_detach",
    "key_symmetric_vector_reset",
    "key_symmetric_set_auth_data",
    "key_symmetric_encrypt",
    "key_symmetric_decrypt",
    "key_symmetric_get_tag",
    "key_symmetric_destroy",
    "key_asymmetric_generate",
    "key_asymmetric_decrypt",
    "key_asymmetric_encrypt",
    "key_asymmetric_duplicate",
    "key_asymmetric_sign",
    "key_asymmetric_verify",
    "key_asymmetric_destroy",
    "key_asymmetric_export",
    "key_asymmetric_import",
    "key_asymmetric_derive_key",
];

/// The memory of the calling process. Failures are the status of the call.
pub(super) trait Memory {
    /// Whether pointers have 64 bits.
    const WIDE: bool;
    fn read(&self, at: u64, bytes: &mut [u8]) -> Result<(), Status>;
    fn write(&mut self, at: u64, bytes: &[u8]) -> Result<(), Status>;

    fn u32(&self, at: u64) -> Result<u32, Status> {
        let mut bytes = [0; 4];
        self.read(at, &mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn u64(&self, at: u64) -> Result<u64, Status> {
        let mut bytes = [0; 8];
        self.read(at, &mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn bytes(&self, at: u64, len: u32) -> Result<Vec<u8>, Status> {
        if len > MAX_INPUT {
            return Err(status::INVALID_PARAMETER);
        }
        let mut bytes = vec![0; len as usize];
        if len != 0 {
            self.read(at, &mut bytes)?;
        }
        Ok(bytes)
    }
}

/// The memory of an i386 process.
struct Narrow<'a>(&'a mut dyn Guest);

impl Memory for Narrow<'_> {
    const WIDE: bool = false;
    fn read(&self, at: u64, bytes: &mut [u8]) -> Result<(), Status> {
        let at = u32::try_from(at).map_err(|_| status::ACCESS_VIOLATION)?;
        self.0.read(at, bytes).map_err(|_| status::ACCESS_VIOLATION)
    }
    fn write(&mut self, at: u64, bytes: &[u8]) -> Result<(), Status> {
        let at = u32::try_from(at).map_err(|_| status::ACCESS_VIOLATION)?;
        self.0
            .write(at, bytes)
            .map_err(|_| status::ACCESS_VIOLATION)
    }
}

/// The fields of a guest structure in order, aligned as C aligns them.
struct Fields<'a, M> {
    memory: &'a M,
    at: u64,
}

impl<'a, M: Memory> Fields<'a, M> {
    fn new(memory: &'a M, at: u64) -> Self {
        Self { memory, at }
    }

    fn word(&mut self) -> Result<u32, Status> {
        let value = self.memory.u32(self.at)?;
        self.at += 4;
        Ok(value)
    }

    fn pointer(&mut self) -> Result<u64, Status> {
        if !M::WIDE {
            return self.word().map(u64::from);
        }
        self.at = self.at.next_multiple_of(8);
        let value = self.memory.u64(self.at)?;
        self.at += 8;
        if value >= USER_END {
            return Err(status::ACCESS_VIOLATION);
        }
        Ok(value)
    }

    /// A pointer and the length of what it points to.
    fn buffer(&mut self) -> Result<(u64, u32), Status> {
        Ok((self.pointer()?, self.word()?))
    }

    fn input(&mut self) -> Result<Vec<u8>, Status> {
        let (at, len) = self.buffer()?;
        self.memory.bytes(at, len)
    }

    /// An output buffer and where its length goes.
    fn output(&mut self) -> Result<Output, Status> {
        let (at, len) = self.buffer()?;
        Ok(Output {
            at,
            len,
            returned: self.pointer()?,
        })
    }
}

struct Output {
    at: u64,
    len: u32,
    returned: u64,
}

impl Output {
    /// Report the size of a result, and whether the caller passed room for it.
    fn fits<M: Memory>(&self, memory: &mut M, size: usize) -> Result<bool, Status> {
        memory.write(self.returned, &(size as u32).to_le_bytes())?;
        match self.at {
            0 => Ok(false),
            _ if size > self.len as usize => Err(status::BUFFER_TOO_SMALL),
            _ => Ok(true),
        }
    }

    fn store<M: Memory>(&self, memory: &mut M, bytes: &[u8]) -> Result<(), Status> {
        if self.fits(memory, bytes.len())? {
            memory.write(self.at, bytes)?;
        }
        Ok(())
    }
}

/// A key pair or a public key. The keys of a secret agreement share theirs.
#[derive(Clone)]
enum Pair {
    Ecc(Arc<ecc::Key>),
    Rsa(Arc<rsa::Key>),
}

/// The state behind the keys of one process.
#[derive(Default)]
pub(super) struct Keys {
    last: u64,
    ciphers: HashMap<u64, (u32, Cipher)>,
    pairs: HashMap<u64, Pair>,
}

impl Keys {
    fn number(&mut self) -> u64 {
        self.last += 1;
        self.last
    }

    /// Call `code` of the table with the parameters at `args`.
    pub fn call<M: Memory>(&mut self, memory: &mut M, code: u32, args: u64) -> Status {
        let result = match code {
            _ if args >= USER_END => Err(status::ACCESS_VIOLATION),
            0 => Ok(()),
            1 => {
                self.ciphers.clear();
                self.pairs.clear();
                Ok(())
            }
            2 | 7 | 14 => self.forget(memory, args),
            3 => self.authenticate(memory, args),
            4 | 5 => self.apply(memory, args, code == 4),
            6 => self.tag(memory, args),
            8 => self.generate(memory, args),
            9 | 10 => self.crypt(memory, args, code == 10),
            11 => self.duplicate(memory, args),
            12 => self.sign(memory, args),
            13 => self.verify(memory, args),
            15 => self.export(memory, args),
            16 => self.import(memory, args),
            17 => self.derive(memory, args),
            _ => Err(status::NOT_SUPPORTED),
        };
        result.err().unwrap_or(status::SUCCESS)
    }

    /// Drop a key's state. A symmetric key restarts from its vector.
    fn forget<M: Memory>(&mut self, memory: &mut M, key: u64) -> Result<(), Status> {
        let number = memory.u64(key + PRIVATE)?;
        if number != 0 {
            self.ciphers.remove(&number);
            self.pairs.remove(&number);
            memory.write(key + PRIVATE, &[0; 8])?;
        }
        Ok(())
    }

    fn cipher<M: Memory>(&mut self, memory: &mut M, key: u64) -> Result<&mut Cipher, Status> {
        let mut number = memory.u64(key + PRIVATE)?;
        let mode = memory.u32(key + MODE)?;
        let stale = self
            .ciphers
            .get(&number)
            .is_none_or(|(cached_mode, _)| *cached_mode != mode);
        if stale {
            self.forget(memory, key)?;
            let mut tail = Fields::new(memory, key + TAIL);
            let (vector, secret) = (tail.input()?, tail.input()?);
            let alg = memory.u32(key + ALGORITHM)?;
            let cipher = Cipher::new(alg, mode, &secret, &vector)?;
            number = self.number();
            memory.write(key + PRIVATE, &number.to_le_bytes())?;
            self.ciphers.insert(number, (mode, cipher));
        }
        Ok(&mut self.ciphers.get_mut(&number).unwrap().1)
    }

    fn authenticate<M: Memory>(&mut self, memory: &mut M, args: u64) -> Result<(), Status> {
        let mut args = Fields::new(memory, args);
        let (key, (data, len)) = (args.pointer()?, args.buffer()?);
        let cipher = self.cipher(memory, key)?;
        cipher.authenticate(&[])?;
        let mut chunk = vec![0; CHUNK.min(len as usize)];
        for done in (0..u64::from(len)).step_by(CHUNK) {
            let part = CHUNK.min((u64::from(len) - done) as usize);
            let chunk = &mut chunk[..part];
            memory.read(data + done, chunk)?;
            cipher.authenticate(chunk)?;
        }
        Ok(())
    }

    fn apply<M: Memory>(&mut self, memory: &mut M, args: u64, encrypt: bool) -> Result<(), Status> {
        let mut args = Fields::new(memory, args);
        let key = args.pointer()?;
        let ((input, len), (output, room)) = (args.buffer()?, args.buffer()?);
        let cipher = self.cipher(memory, key)?;
        if room < len {
            return Err(status::BUFFER_TOO_SMALL);
        }
        if !(len as usize).is_multiple_of(cipher.block()) {
            return Err(status::INVALID_PARAMETER);
        }
        let mut chunk = vec![0; CHUNK.min(len as usize)];
        for done in (0..u64::from(len)).step_by(CHUNK) {
            let part = CHUNK.min((u64::from(len) - done) as usize);
            let chunk = &mut chunk[..part];
            memory.read(input + done, chunk)?;
            cipher.apply(encrypt, chunk);
            memory.write(output + done, chunk)?;
        }
        Ok(())
    }

    fn tag<M: Memory>(&mut self, memory: &mut M, args: u64) -> Result<(), Status> {
        let mut args = Fields::new(memory, args);
        let (key, (at, len)) = (args.pointer()?, args.buffer()?);
        let tag = self.cipher(memory, key)?.tag()?;
        let tag = tag.get(..len as usize).ok_or(status::INVALID_PARAMETER)?;
        memory.write(at, tag)
    }

    fn pair<M: Memory>(&self, memory: &M, key: u64) -> Result<Pair, Status> {
        self.pairs
            .get(&memory.u64(key + PRIVATE)?)
            .cloned()
            .ok_or(status::INVALID_HANDLE)
    }

    fn set_pair<M: Memory>(&mut self, memory: &mut M, key: u64, pair: Pair) -> Result<(), Status> {
        self.forget(memory, key)?;
        let number = self.number();
        memory.write(key + PRIVATE, &number.to_le_bytes())?;
        self.pairs.insert(number, pair);
        Ok(())
    }

    fn generate<M: Memory>(&mut self, memory: &mut M, key: u64) -> Result<(), Status> {
        let pair = match Kind::of(memory, key)? {
            Kind::Ecc(curve) => Pair::Ecc(Arc::new(
                ecc::Key::generate(curve).ok_or(status::INTERNAL_ERROR)?,
            )),
            Kind::Rsa => Pair::Rsa(Arc::new(rsa::Key::generate(memory.u32(key + MODE)?)?)),
        };
        self.set_pair(memory, key, pair)
    }

    fn crypt<M: Memory>(&mut self, memory: &mut M, args: u64, encrypt: bool) -> Result<(), Status> {
        let mut args = Fields::new(memory, args);
        let (key, input) = (args.pointer()?, args.input()?);
        let (padding, output, flags) = (args.pointer()?, args.output()?, args.word()?);
        let Pair::Rsa(key) = self.pair(memory, key)? else {
            return Err(status::NOT_SUPPORTED);
        };
        // The length of a plaintext is only known from its padding.
        if (encrypt || output.at == 0) && !output.fits(memory, key.size())? {
            return Ok(());
        }
        let padding = match flags {
            PAD_PKCS1 => Encryption::Pkcs1,
            PAD_OAEP => {
                let mut info = Fields::new(memory, padding);
                let hash = hash(memory, info.pointer()?)?.ok_or(status::INVALID_PARAMETER)?;
                Encryption::Oaep(hash, info.input()?)
            }
            _ => return Err(status::INVALID_PARAMETER),
        };
        let data = if encrypt {
            key.encrypt(padding, &input)?
        } else {
            key.decrypt(padding, &input)?
        };
        output.store(memory, &data)
    }

    fn duplicate<M: Memory>(&mut self, memory: &mut M, args: u64) -> Result<(), Status> {
        let mut args = Fields::new(memory, args);
        let (key, copy) = (args.pointer()?, args.pointer()?);
        let curve = memory.u32(key + CURVE)?;
        memory.write(copy + CURVE, &curve.to_le_bytes())?;
        // A key that is not finalized has no host key pair yet.
        if memory.u64(key + PRIVATE)? == 0 {
            return Ok(());
        }
        let pair = self.pair(memory, key)?;
        self.set_pair(memory, copy, pair)
    }

    fn sign<M: Memory>(&mut self, memory: &mut M, args: u64) -> Result<(), Status> {
        let mut args = Fields::new(memory, args);
        let (key, padding, digest) = (args.pointer()?, args.pointer()?, args.input()?);
        let (output, flags) = (args.output()?, args.word()?);
        let (size, private) = match self.pair(memory, key)? {
            Pair::Ecc(ref key) => (2 * key.curve.size, key.is_private()),
            Pair::Rsa(ref key) => (key.size(), key.is_private()),
        };
        if !private {
            return Err(status::INVALID_PARAMETER);
        }
        if !output.fits(memory, size)? {
            return Ok(());
        }
        let signature = match self.pair(memory, key)? {
            Pair::Ecc(key) => key.sign(&digest).ok_or(status::INTERNAL_ERROR)?,
            Pair::Rsa(key) => key.sign(signing(memory, padding, flags)?, &digest)?,
        };
        output.store(memory, &signature)
    }

    fn verify<M: Memory>(&mut self, memory: &mut M, args: u64) -> Result<(), Status> {
        let mut args = Fields::new(memory, args);
        let (key, padding) = (args.pointer()?, args.pointer()?);
        let (digest, signature, flags) = (args.input()?, args.input()?, args.word()?);
        match self.pair(memory, key)? {
            Pair::Ecc(key) if key.verify(&digest, &signature) => Ok(()),
            Pair::Ecc(_) => Err(status::INVALID_SIGNATURE),
            Pair::Rsa(key) => key.verify(signing(memory, padding, flags)?, &digest, &signature),
        }
    }

    fn export<M: Memory>(&mut self, memory: &mut M, args: u64) -> Result<(), Status> {
        let mut args = Fields::new(memory, args);
        let (key, flags, output) = (args.pointer()?, args.word()?, args.output()?);
        if flags & EXPORT_DH_PARAMETERS != 0 {
            return Err(status::NOT_SUPPORTED);
        }
        let private = flags & BLOB_PUBLIC == 0;
        let blob = match self.pair(memory, key)? {
            Pair::Ecc(pair) => {
                let agreement = is_agreement(memory.u32(key + ALGORITHM)?);
                let magic = magic(agreement, pair.curve, private);
                let size = (pair.curve.size as u32).to_le_bytes();
                pair.export(private)
                    .map(|parts| [&magic[..], &size, &parts].concat())
            }
            Pair::Rsa(pair) => pair.export(private, flags & EXPORT_RSA_FULL != 0),
        };
        output.store(memory, &blob.ok_or(status::INVALID_PARAMETER)?)
    }

    fn import<M: Memory>(&mut self, memory: &mut M, args: u64) -> Result<(), Status> {
        let mut args = Fields::new(memory, args);
        let (key, flags, blob) = (args.pointer()?, args.word()?, args.input()?);
        if flags & IMPORT_DH_PARAMETERS != 0 {
            return Err(status::NOT_SUPPORTED);
        }
        let private = flags & BLOB_PUBLIC == 0;
        let pair = match Kind::of(memory, key)? {
            // bcrypt.dll has checked the magic and the size of a coordinate.
            Kind::Ecc(curve) => blob
                .get(8..)
                .and_then(|parts| ecc::Key::import(curve, parts, private))
                .map(|key| Pair::Ecc(Arc::new(key)))
                .ok_or(status::INVALID_PARAMETER)?,
            Kind::Rsa => Pair::Rsa(Arc::new(rsa::Key::import(&blob, private)?)),
        };
        self.set_pair(memory, key, pair)
    }

    /// The secret of an agreement, most significant byte first.
    fn derive<M: Memory>(&mut self, memory: &mut M, args: u64) -> Result<(), Status> {
        let mut args = Fields::new(memory, args);
        let (private, public, output) = (args.pointer()?, args.pointer()?, args.output()?);
        let (Pair::Ecc(private), Pair::Ecc(public)) =
            (self.pair(memory, private)?, self.pair(memory, public)?)
        else {
            return Err(status::NOT_SUPPORTED);
        };
        let secret = private.agree(&public).ok_or(status::INVALID_PARAMETER)?;
        output.store(memory, &secret)
    }
}

/// What a guest key holds, by its algorithm.
enum Kind {
    Ecc(&'static ecc::Curve),
    Rsa,
}

impl Kind {
    fn of<M: Memory>(memory: &M, key: u64) -> Result<Self, Status> {
        let curve = match memory.u32(key + ALGORITHM)? {
            ALG_RSA | ALG_RSA_SIGN => return Ok(Self::Rsa),
            // Only a generic algorithm records its curve: bcrypt.dll leaves
            // the field zero in a key it generates for a named one.
            ALG_ECDH | ALG_ECDSA => memory.u32(key + CURVE)?,
            alg @ ALG_ECDH..=ALG_ECDH_P521 => alg - ALG_ECDH,
            alg @ ALG_ECDSA..=ALG_ECDSA_P521 => alg - ALG_ECDSA,
            _ => return Err(status::NOT_SUPPORTED),
        };
        ecc::curve(curve)
            .map(Self::Ecc)
            .ok_or(status::INVALID_PARAMETER)
    }
}

fn is_agreement(alg: u32) -> bool {
    (ALG_ECDH..=ALG_ECDH_P521).contains(&alg)
}

/// `BCRYPT_ECDSA_PUBLIC_P256_MAGIC` and its siblings.
fn magic(agreement: bool, curve: &ecc::Curve, private: bool) -> [u8; 4] {
    let index = match curve.bits {
        256 => b'1',
        384 => b'3',
        _ => b'5',
    };
    let kind = if agreement { b'K' } else { b'S' };
    [b'E', b'C', kind, index + u8::from(private)]
}

/// The hash a padding structure names, if it names one.
fn hash<M: Memory>(memory: &M, name: u64) -> Result<Option<Hash>, Status> {
    if name == 0 {
        return Ok(None);
    }
    let mut text = String::new();
    for i in 0..8 {
        let mut unit = [0; 2];
        memory.read(name + 2 * i, &mut unit)?;
        match u16::from_le_bytes(unit) {
            0 => break,
            unit => text.push(char::from_u32(unit.into()).unwrap_or('?')),
        }
    }
    Hash::named(&text).map(Some).ok_or(status::NOT_SUPPORTED)
}

fn signing<M: Memory>(memory: &M, padding: u64, flags: u32) -> Result<Signing, Status> {
    if padding == 0 {
        return Err(status::INVALID_PARAMETER);
    }
    let mut info = Fields::new(memory, padding);
    let hash = hash(memory, info.pointer()?)?;
    match flags {
        PAD_PKCS1 => Ok(Signing::Pkcs1(hash)),
        PAD_PSS => Ok(Signing::Pss(
            hash.ok_or(status::INVALID_PARAMETER)?,
            info.word()? as usize,
        )),
        _ => Err(status::INVALID_PARAMETER),
    }
}

/// One thunk per call, which the ordinary Unix dispatcher of i386 enters.
pub(super) fn register(registry: &mut Registry) {
    for (code, name) in (0..).zip(NAMES) {
        registry.add_with_data(MODULE, name, Conv::Cdecl { argc: 1 }, entry, code);
    }
}

fn entry(env: &mut Env<'_>) -> Outcome {
    let code = env.sys.thunks.get(env.thunk).f.data as u32;
    let args = env.arg(0).into();
    let keys = env.ext.get_or_default::<Keys>();
    Outcome::Return(keys.call(&mut Narrow(env.cpu), code, args))
}

/// Publish the table to the i386 `bcrypt.dll`.
pub(super) fn install<B: Backend>(machine: &mut Machine<B>) -> Result<(), String> {
    let table = machine
        .sys
        .vm
        .alloc(&mut machine.cpu, 4096, Prot::RW)
        .map_err(|e| e.to_string())?;
    for (index, name) in (0..).zip(NAMES) {
        let entry = machine
            .sys
            .thunks
            .publish(&mut machine.cpu, MODULE, name)
            .map_err(|e| e.to_string())?;
        machine
            .cpu
            .write_u32(table + index * 4, entry)
            .map_err(|e| e.to_string())?;
    }
    machine
        .ext
        .get_or_default::<adv_nt::unixlib::HostTables>()
        .0
        .insert(MODULE.into(), table);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FlatMemory(Vec<u8>);

    impl FlatMemory {
        fn new(size: usize) -> Self {
            Self(vec![0; size])
        }

        fn put_u32(&mut self, at: u64, value: u32) {
            self.write(at, &value.to_le_bytes()).unwrap();
        }

        fn put_u64(&mut self, at: u64, value: u64) {
            self.write(at, &value.to_le_bytes()).unwrap();
        }
    }

    impl Memory for FlatMemory {
        const WIDE: bool = true;

        fn read(&self, at: u64, bytes: &mut [u8]) -> Result<(), Status> {
            let start = usize::try_from(at).map_err(|_| status::ACCESS_VIOLATION)?;
            let slice = self
                .0
                .get(
                    start
                        ..start
                            .checked_add(bytes.len())
                            .ok_or(status::ACCESS_VIOLATION)?,
                )
                .ok_or(status::ACCESS_VIOLATION)?;
            bytes.copy_from_slice(slice);
            Ok(())
        }

        fn write(&mut self, at: u64, bytes: &[u8]) -> Result<(), Status> {
            let start = usize::try_from(at).map_err(|_| status::ACCESS_VIOLATION)?;
            let slice = self
                .0
                .get_mut(
                    start
                        ..start
                            .checked_add(bytes.len())
                            .ok_or(status::ACCESS_VIOLATION)?,
                )
                .ok_or(status::ACCESS_VIOLATION)?;
            slice.copy_from_slice(bytes);
            Ok(())
        }
    }

    // spec: WINE-UNIX-9
    #[test]
    fn switching_aes_chaining_mode_rebuilds_cached_cipher() {
        let mut mem = FlatMemory::new(0x1000);
        let mut keys = Keys::default();
        let key = 0x100;
        let secret = 0x200;
        let input = 0x300;
        let output = 0x400;
        let args = 0x500;
        let secret_bytes = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf,
            0x4f, 0x3c,
        ];
        let block = [
            0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93,
            0x17, 0x2a,
        ];
        let expected_ecb = [
            0x3a, 0xd7, 0x7b, 0xb4, 0x0d, 0x7a, 0x36, 0x60, 0xa8, 0x9e, 0xca, 0xf3, 0x24, 0x66,
            0xef, 0x97,
        ];

        mem.write(secret, &secret_bytes).unwrap();
        mem.write(input, &block).unwrap();
        mem.put_u32(key + ALGORITHM, ALG_AES);
        mem.put_u32(key + MODE, 0); // CBC
        mem.put_u64(key + TAIL, 0); // no IV
        mem.put_u32(key + TAIL + 8, 0);
        mem.put_u64(key + TAIL + 16, secret);
        mem.put_u32(key + TAIL + 24, 16);

        mem.put_u64(args, key);
        mem.put_u64(args + 8, input);
        mem.put_u32(args + 16, 16);
        mem.put_u64(args + 24, output);
        mem.put_u32(args + 32, 16);

        // Encrypt one block in CBC without IV (chains the ciphertext block).
        assert_eq!(keys.call(&mut mem, 4, args), status::SUCCESS);
        // Switch the same key to ECB without resetting its vector.
        mem.put_u32(key + MODE, 1); // ECB
        assert_eq!(keys.call(&mut mem, 4, args), status::SUCCESS);
        let mut out = [0; 16];
        mem.read(output, &mut out).unwrap();
        assert_eq!(out, expected_ecb);
    }

    // spec: WINE-UNIX-9
    #[test]
    fn duplicating_unfinalized_generic_ecc_key_preserves_curve() {
        let mut mem = FlatMemory::new(0x1000);
        let mut keys = Keys::default();
        let orig = 0x100;
        let copy = 0x200;
        let args = 0x300;

        mem.put_u32(orig + ALGORITHM, ALG_ECDSA);
        mem.put_u32(orig + CURVE, 1); // P-256
        mem.put_u32(copy + ALGORITHM, ALG_ECDSA);
        mem.put_u32(copy + CURVE, 0);

        mem.put_u64(args, orig);
        mem.put_u64(args + 8, copy);
        assert_eq!(keys.call(&mut mem, 11, args), status::SUCCESS);
        assert_eq!(mem.u32(copy + CURVE).unwrap(), 1);
        assert_eq!(keys.call(&mut mem, 8, copy), status::SUCCESS);
        assert_ne!(mem.u64(copy + PRIVATE).unwrap(), 0);
    }

    // spec: WINE-UNIX-9
    #[test]
    fn gcm_authenticates_aad_larger_than_one_mib() {
        let aad_len: usize = (1 << 20) + 123;
        let aad_at = 0x1000u64;
        let mut mem = FlatMemory::new(aad_at as usize + aad_len + 0x100);
        let mut keys = Keys::default();
        let key = 0x100;
        let nonce = 0x200;
        let secret = 0x220;
        let tag_out = 0x240;
        let args = 0x300;
        let secret_bytes = [0x42u8; 16];
        let nonce_bytes = [0x11u8; 12];
        let aad_bytes: Vec<u8> = (0..aad_len).map(|i| (i * 31 + 7) as u8).collect();

        mem.write(nonce, &nonce_bytes).unwrap();
        mem.write(secret, &secret_bytes).unwrap();
        mem.write(aad_at, &aad_bytes).unwrap();
        mem.put_u32(key + ALGORITHM, ALG_AES);
        mem.put_u32(key + MODE, 4); // GCM
        mem.put_u64(key + TAIL, nonce);
        mem.put_u32(key + TAIL + 8, 12);
        mem.put_u64(key + TAIL + 16, secret);
        mem.put_u32(key + TAIL + 24, 16);

        mem.put_u64(args, key);
        mem.put_u64(args + 8, aad_at);
        mem.put_u32(args + 16, aad_len as u32);
        assert_eq!(keys.call(&mut mem, 3, args), status::SUCCESS);

        mem.put_u64(args, key);
        mem.put_u64(args + 8, tag_out);
        mem.put_u32(args + 16, 16);
        assert_eq!(keys.call(&mut mem, 6, args), status::SUCCESS);

        let mut got = [0u8; 16];
        mem.read(tag_out, &mut got).unwrap();

        let mut expected = Cipher::new(ALG_AES, 4, &secret_bytes, &nonce_bytes).unwrap();
        expected.authenticate(&aad_bytes).unwrap();
        assert_eq!(got, expected.tag().unwrap());
    }
}
