//! Microsoft x64 entries for Direct3D 11, Direct3D 10, and their DXGI faces.
mod objects;

use super::*;
use crate::win64::{Call, Entry, Interface};
use adv_abi::{com::Header64, guest::GuestPtr64};
use adv_cpu::amd64::Access;

/// Where a caller wants an interface pointer.
pub(super) type Output = GuestPtr64<u64>;
/// An array of interface pointers.
pub(super) type Interfaces = GuestPtr64<GuestPtr64<Header64>>;

pub(crate) fn lookup(name: &str) -> Option<Entry> {
    device::win64::lookup(name)
        .or_else(|| context::win64::lookup(name))
        .or_else(|| objects::lookup(name))
}

pub(super) fn read<T: Pod>(call: &mut Call<'_>, at: GuestPtr64<T>) -> Result<T, Error> {
    call.read(at).map_err(|_| Error::InvalidArgument)
}

pub(super) fn write<T: Pod>(call: &mut Call<'_>, at: GuestPtr64<T>, value: T) -> Result<(), Error> {
    call.write(at, value).map_err(|_| Error::InvalidArgument)
}

pub(super) fn optional<T: Pod>(
    call: &mut Call<'_>,
    at: GuestPtr64<T>,
    value: T,
) -> Result<(), Error> {
    if !at.is_null() {
        write(call, at, value)?;
    }
    Ok(())
}

pub(super) fn output_array<T: Pod>(
    call: &mut Call<'_>,
    at: GuestPtr64<T>,
    values: &[T],
) -> Result<(), Error> {
    if !at.is_null() {
        call.write_bytes(at.cast(), bytemuck::cast_slice(values))
            .map_err(|_| Error::InvalidArgument)?;
    }
    Ok(())
}

pub(super) fn reference_array(
    call: &mut Call<'_>,
    at: Output,
    pointers: &[u32],
) -> Result<(), Error> {
    if !at.is_null() {
        let mut wide = [0u64; 32];
        if pointers.len() <= wide.len() {
            for (dst, &p) in wide.iter_mut().zip(pointers) {
                *dst = u64::from(p);
            }
            call.write_bytes(at.cast(), bytemuck::cast_slice(&wide[..pointers.len()]))
                .map_err(|_| Error::InvalidArgument)?;
        } else {
            let bytes = pointers
                .len()
                .checked_mul(size_of::<u64>())
                .ok_or(Error::InvalidArgument)?;
            call.range(at, bytes, Access::Write)
                .map_err(|_| Error::InvalidArgument)?;
            let mut offset = 0usize;
            while offset < pointers.len() {
                let n = (pointers.len() - offset).min(wide.len());
                for (dst, &p) in wide[..n].iter_mut().zip(&pointers[offset..offset + n]) {
                    *dst = u64::from(p);
                }
                let chunk = at.offset(offset as u64).ok_or(Error::InvalidArgument)?;
                call.write_bytes(chunk.cast(), bytemuck::cast_slice(&wide[..n]))
                    .map_err(|_| Error::InvalidArgument)?;
                offset += n;
            }
        }
        let env = &mut call.env();
        let table = table(env);
        for &pointer in pointers {
            if pointer != 0 {
                table.add_ref(&mut env.services.objects, pointer)?;
            }
        }
    }
    Ok(())
}

pub(super) fn read_slice<T: Pod>(
    call: &mut Call<'_>,
    at: GuestPtr64<T>,
    out: &mut [T],
) -> Result<(), Error> {
    if out.is_empty() {
        return Ok(());
    }
    call.read_bytes(at.cast(), bytemuck::cast_slice_mut(out))
        .map_err(|_| Error::InvalidArgument)
}

pub(super) fn read_interfaces_into(
    call: &mut Call<'_>,
    at: Interfaces,
    out: &mut [u32],
) -> Result<(), Error> {
    if out.is_empty() {
        return Ok(());
    }
    let len = out.len();
    let mut raw = [0u64; 32];
    if len <= raw.len() {
        call.read_bytes(at.cast(), bytemuck::cast_slice_mut(&mut raw[..len]))
            .map_err(|_| Error::InvalidArgument)?;
        for (dst, &bits) in out.iter_mut().zip(&raw[..len]) {
            *dst = Interface::from(GuestPtr64::<Header64>::new(bits)).0;
        }
        return Ok(());
    }
    let bytes = out
        .len()
        .checked_mul(size_of::<u64>())
        .ok_or(Error::InvalidArgument)?;
    call.range(at, bytes, Access::Read)
        .map_err(|_| Error::InvalidArgument)?;
    let mut offset = 0usize;
    while offset < out.len() {
        let n = (out.len() - offset).min(raw.len());
        let chunk = at.offset(offset as u64).ok_or(Error::InvalidArgument)?;
        call.read_bytes(chunk.cast(), bytemuck::cast_slice_mut(&mut raw[..n]))
            .map_err(|_| Error::InvalidArgument)?;
        for (dst, &bits) in out[offset..offset + n].iter_mut().zip(&raw[..n]) {
            *dst = Interface::from(GuestPtr64::<Header64>::new(bits)).0;
        }
        offset += n;
    }
    Ok(())
}

pub(super) fn array<T: Pod>(
    call: &mut Call<'_>,
    at: GuestPtr64<T>,
    count: impl Into<u64>,
) -> Result<Vec<T>, Error> {
    call.array(at, count.into())
        .map_err(|_| Error::InvalidArgument)
}

pub(super) fn interfaces(
    call: &mut Call<'_>,
    at: Interfaces,
    count: u32,
) -> Result<Vec<u32>, Error> {
    call.interfaces(at, count.into())
        .map_err(|_| Error::InvalidArgument)
}

#[cfg(feature = "gpu")]
pub(super) fn read_wide_string(
    call: &mut Call<'_>,
    at: GuestPtr64<u16>,
) -> Result<Vec<u16>, Error> {
    let mut name = Vec::new();
    for index in 0..260u64 {
        let ptr = at.offset(index).ok_or(Error::InvalidArgument)?;
        let ch = read(call, ptr)?;
        if ch == 0 {
            return Ok(name);
        }
        name.push(ch);
    }
    Err(Error::InvalidArgument)
}

/// As [`super::output`]: a caller that takes no object learns only that one
/// could be made.
pub(super) fn output(
    call: &mut Call<'_>,
    out: Output,
    make: impl FnOnce(&mut ServiceEnv<'_>) -> Result<u32, Error>,
) -> Result<u32, Error> {
    if out.is_null() {
        return Ok(1);
    }
    write(call, out, 0)?;
    fill(call, out, make)
}

/// Finish an [`output`] whose caller's memory is read after it is cleared.
pub(super) fn fill(
    call: &mut Call<'_>,
    out: Output,
    make: impl FnOnce(&mut ServiceEnv<'_>) -> Result<u32, Error>,
) -> Result<u32, Error> {
    let pointer = publish(&mut call.env(), make)?;
    write(call, out, u64::from(pointer))?;
    Ok(0)
}

/// Clear `out`, then fill it with the interface `find` returns.
pub(super) fn found(
    call: &mut Call<'_>,
    out: Output,
    find: impl FnOnce(&mut ServiceEnv<'_>) -> Result<u32, Error>,
) -> ServiceOutcome {
    super::call((|| {
        write(call, out, 0)?;
        let pointer = find(&mut call.env())?;
        write(call, out, u64::from(pointer))
    })())
}

pub(super) fn retire64(call: &mut Call<'_>, released: Release) -> ServiceOutcome {
    let status = released.references;
    let (interfaces32, interfaces64) = {
        let env = &mut call.env();
        super::reclaim(env, released)
    };
    drop_private64(call, interfaces64, interfaces32, status)
}

fn drop_private64(
    call: &mut Call<'_>,
    mut interfaces64: Vec<u64>,
    interfaces32: Vec<u32>,
    status: u32,
) -> ServiceOutcome {
    while let Some(pointer) = interfaces64.pop() {
        if pointer == 0 {
            continue;
        }
        if let Ok(outcome) = call.call_interface(pointer, 2, move |call, _| {
            drop_private64(call, interfaces64, interfaces32, status)
        }) {
            return outcome;
        }
        return ServiceOutcome::Return(Error::InvalidArgument.hresult());
    }
    super::drop_private(&mut call.env(), interfaces32, status)
}

pub(super) fn query(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    let known = {
        let env = &call.env();
        ops::object(env, table(env), this.0).map(|_| ())
    };
    let iid = known.and_then(|()| read(call, iid));
    found(call, out, |env| ops::query(env, table(env), this.0, iid?))
}

pub(super) fn add_ref(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    let env = &mut call.env();
    ServiceOutcome::Return(ops::add_ref(env, table(env), this.0).unwrap_or(0))
}

pub(super) fn release(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    let released = {
        let env = &mut call.env();
        ops::release(env, table(env), this.0)
    };
    retire64(call, released)
}

/// Retain and return an object `this` holds.
pub(super) fn related(
    call: &mut Call<'_>,
    relation: fn(&Object) -> Option<u32>,
    (this, out): (Interface, Output),
) -> ServiceOutcome {
    found(call, out, |env| {
        ops::related(env, table(env), this.0, relation)
    })
}

pub(super) fn set_private(
    call: &mut Call<'_>,
    (this, key, len, data): (Interface, GuestPtr64<Iid>, u32, GuestPtr64<u8>),
) -> ServiceOutcome {
    let value: Result<_, Error> = (|| {
        {
            let env = &call.env();
            ops::object(env, table(env), this.0)?;
        }
        let key = read(call, key)?;
        if len == 0 {
            return Ok((key, None));
        }
        let bytes = array(call, data, len)?;
        Ok((key, Some(PrivateData::Bytes(bytes))))
    })();
    match value {
        Ok((key, data)) => store_private64(call, this.0, key, data),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

pub(super) fn set_private_interface(
    call: &mut Call<'_>,
    (this, key, interface): (Interface, GuestPtr64<Iid>, u64),
) -> ServiceOutcome {
    let key = (|| {
        {
            let env = &call.env();
            ops::object(env, table(env), this.0)?;
        }
        read(call, key)
    })();
    let key = match key {
        Ok(key) => key,
        Err(error) => return ServiceOutcome::Return(error.hresult()),
    };
    if interface == 0 {
        return store_private64(call, this.0, key, Some(PrivateData::Interface64(0)));
    }
    match call.call_interface(interface, 1, move |call, _| {
        store_private64(call, this.0, key, Some(PrivateData::Interface64(interface)))
    }) {
        Ok(outcome) => outcome,
        Err(_) => ServiceOutcome::Return(Error::InvalidArgument.hresult()),
    }
}

fn store_private64(
    call: &mut Call<'_>,
    this: u32,
    key: Iid,
    value: Option<PrivateData>,
) -> ServiceOutcome {
    let remove = value.is_none();
    let acquired = match value {
        Some(PrivateData::Interface64(pointer)) => pointer,
        _ => 0,
    };
    let previous = {
        let env = &mut call.env();
        ops::set_private(env, table(env), this, key, value)
    };
    match previous {
        Ok(Some(PrivateData::Interface64(pointer))) if pointer != 0 => call
            .call_interface(pointer, 2, |_, _| ServiceOutcome::Return(0))
            .unwrap_or_else(|_| ServiceOutcome::Return(Error::InvalidArgument.hresult())),
        Ok(Some(PrivateData::Interface(pointer))) if pointer != 0 => {
            super::unknown(&mut call.env(), pointer, 2, |_| ServiceOutcome::Return(0))
        }
        Ok(None) if remove => ServiceOutcome::Return(1),
        Ok(_) => ServiceOutcome::Return(0),
        Err(error) if acquired != 0 => call
            .call_interface(acquired, 2, move |_, _| {
                ServiceOutcome::Return(error.hresult())
            })
            .unwrap_or_else(|_| ServiceOutcome::Return(error.hresult())),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

pub(super) fn get_private(
    call: &mut Call<'_>,
    (this, key, length, data): (Interface, GuestPtr64<Iid>, GuestPtr64<u32>, GuestPtr64<u8>),
) -> ServiceOutcome {
    let result = (|| {
        {
            let env = &call.env();
            ops::object(env, table(env), this.0)?;
        }
        let key = read(call, key)?;
        let available = read(call, length)?;
        let stored = {
            let env = &call.env();
            let object = ops::object(env, table(env), this.0)?;
            object.private(key).cloned()
        };
        let Some(value) = stored else {
            write(call, length, 0u32)?;
            return Err(Error::NotFound);
        };
        let (bytes, interface64, interface32) = match value {
            PrivateData::Bytes(bytes) => (bytes, 0u64, 0u32),
            PrivateData::Interface64(pointer) => (pointer.to_le_bytes().to_vec(), pointer, 0u32),
            PrivateData::Interface(pointer) => {
                (u64::from(pointer).to_le_bytes().to_vec(), 0u64, pointer)
            }
        };
        write(call, length, bytes.len() as u32)?;
        if !data.is_null() {
            if (available as usize) < bytes.len() {
                return Err(Error::MoreData);
            }
            call.write_bytes(data, &bytes)
                .map_err(|_| Error::InvalidArgument)?;
            return Ok((interface64, interface32));
        }
        Ok((0, 0))
    })();
    match result {
        Ok((pointer, _)) if pointer != 0 => call
            .call_interface(pointer, 1, |_, _| ServiceOutcome::Return(0))
            .unwrap_or_else(|_| ServiceOutcome::Return(Error::InvalidArgument.hresult())),
        Ok((_, pointer)) if pointer != 0 => {
            super::unknown(&mut call.env(), pointer, 1, |_| ServiceOutcome::Return(0))
        }
        Ok(_) => ServiceOutcome::Return(0),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

/// Check that `at` can be written with `T`.
pub(super) fn check_write<T>(call: &mut Call<'_>, at: GuestPtr64<T>) -> Result<(), Error> {
    call.check(at, Access::Write)
        .map_err(|_| Error::InvalidArgument)
}

#[cfg(test)]
mod tests;
