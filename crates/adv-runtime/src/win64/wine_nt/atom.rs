//! Win64 global atom names. The Wine server owns named atom identity and lifetime.
use adv_cpu::amd64::{Access, GuestAddressSpace};
use adv_nt::status;

const FIRST_STRING: u16 = 0xc000;
const MAX_NAME_UNITS: usize = 255;

fn decimal(bytes: &[u8]) -> Option<u32> {
    let (prefix, digits) = bytes.split_at_checked(2)?;
    if prefix != [b'#', 0] || digits.is_empty() {
        return None;
    }
    digits
        .as_chunks::<2>()
        .0
        .iter()
        .try_fold(0u32, |n, &[c, hi]| {
            (hi == 0 && c.is_ascii_digit())
                .then(|| n.saturating_mul(10).saturating_add(u32::from(c - b'0')))
        })
}

pub(super) fn lookup(
    memory: &mut GuestAddressSpace,
    name: u64,
    length: u32,
    out: u64,
    named: impl FnOnce(&[u8]) -> Result<(u32, u32), String>,
) -> Result<u32, String> {
    // In particular, don't ask the global table to acquire a reference if
    // the caller can't receive it. Only a single 16-bit result is written.
    if out == 0 || memory.check(out, 2, Access::Write).is_err() {
        return Ok(status::ACCESS_VIOLATION);
    }
    let numeric = |n: u32| {
        if (1..u32::from(FIRST_STRING)).contains(&n) {
            Ok(n as u16)
        } else {
            Err(status::INVALID_PARAMETER)
        }
    };
    let result = if name <= u64::from(u16::MAX) {
        numeric(name as u32)
    } else {
        let n = length as usize;
        if n == 0 {
            return Ok(status::OBJECT_NAME_INVALID);
        }
        if n > MAX_NAME_UNITS * 2 || !n.is_multiple_of(2) {
            return Ok(status::INVALID_PARAMETER);
        }
        let mut bytes = [0; MAX_NAME_UNITS * 2];
        let bytes = &mut bytes[..n];
        if memory.read(name, bytes).is_err() {
            return Ok(status::ACCESS_VIOLATION);
        }
        if let Some(value) = decimal(bytes) {
            numeric(value)
        } else {
            let (code, id) = named(bytes)?;
            if code != status::SUCCESS {
                return Ok(code);
            }
            u16::try_from(id)
                .ok()
                .filter(|&x| x >= FIRST_STRING)
                .ok_or(status::INVALID_HANDLE)
        }
    };
    Ok(match result {
        Err(code) => code,
        Ok(id) => match memory.write(out, &id.to_le_bytes()) {
            Ok(()) => status::SUCCESS,
            Err(_) => status::ACCESS_VIOLATION,
        },
    })
}

pub(super) fn delete(
    id: u16,
    named: impl FnOnce(u16) -> Result<u32, String>,
) -> Result<u32, String> {
    match id {
        0 => Ok(status::INVALID_HANDLE),
        1..FIRST_STRING => Ok(status::SUCCESS),
        _ => named(id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu::amd64::Permissions;

    const NAME: u64 = 0x10000;
    const OUT: u64 = NAME + 1024;

    fn memory() -> GuestAddressSpace {
        let mut m = GuestAddressSpace::new(1);
        m.map_zeroed(
            NAME,
            4096,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        m.write(OUT - 1, &[0xa5; 4]).unwrap();
        m
    }

    // spec: EXEC-AMD64-67
    #[test]
    fn sends_only_counted_utf16_and_stores_only_a_successful_u16() {
        let mut m = memory();
        let name = [b'A', 0, 0xb2, 0x03, b'z', 0];
        m.write(NAME, &name).unwrap();
        let mut got = [0; 4];
        let code = lookup(&mut m, NAME, 4, OUT, |bytes| {
            assert_eq!(bytes, &name[..4]);
            Ok((status::OBJECT_NAME_NOT_FOUND, 0))
        })
        .unwrap();
        assert_eq!(code, status::OBJECT_NAME_NOT_FOUND);
        m.read(OUT - 1, &mut got).unwrap();
        assert_eq!(got, [0xa5; 4]);
        assert_eq!(
            lookup(&mut m, NAME, 4, OUT, |_| Ok((0, 0xc042))).unwrap(),
            0
        );
        m.read(OUT - 1, &mut got).unwrap();
        assert_eq!(got, [0xa5, 0x42, 0xc0, 0xa5]);
    }

    // spec: EXEC-AMD64-67
    #[test]
    fn numeric_atoms_and_invalid_requests_do_not_reach_server() {
        let mut m = memory();
        m.write(NAME, &[b'#', 0, b'4', 0, b'2', 0]).unwrap();
        let no_server =
            |_: &[u8]| -> Result<(u32, u32), String> { panic!("unexpected server request") };
        for (name, len, out, expected) in [
            (42, 0, OUT, status::SUCCESS),
            (NAME, 6, OUT, status::SUCCESS),
            (NAME, 0, OUT, status::OBJECT_NAME_INVALID),
            (NAME, 3, OUT, status::INVALID_PARAMETER),
            (NAME, 512, OUT, status::INVALID_PARAMETER),
            (NAME, 6, NAME + 4095, status::ACCESS_VIOLATION),
            (NAME + 4095, 6, OUT, status::ACCESS_VIOLATION),
            (0xc000, 0, OUT, status::INVALID_PARAMETER),
        ] {
            assert_eq!(lookup(&mut m, name, len, out, no_server).unwrap(), expected);
        }
        let mut got = [0; 2];
        m.read(OUT, &mut got).unwrap();
        assert_eq!(u16::from_le_bytes(got), 42);
        assert_eq!(delete(42, |_| unreachable!()).unwrap(), 0);
        assert_eq!(
            delete(0, |_| unreachable!()).unwrap(),
            status::INVALID_HANDLE
        );
        assert_eq!(
            delete(0xc003, |id| {
                assert_eq!(id, 0xc003);
                Ok(status::INVALID_HANDLE)
            })
            .unwrap(),
            status::INVALID_HANDLE
        );
    }
}
