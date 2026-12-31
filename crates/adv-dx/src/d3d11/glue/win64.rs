//! Microsoft x64 entries for Direct3D 11, Direct3D 10, and their DXGI faces.
mod objects;

use super::*;
use crate::win64::{Call, Entry, Interface, Loan, bridge, lend, mapped, reclaim as reclaim_loan};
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
        let wide: Vec<u64> = pointers.iter().map(|&p| u64::from(p)).collect();
        call.write_bytes(at.cast(), bytemuck::cast_slice(&wide))
            .map_err(|_| Error::InvalidArgument)?;
        let env = &mut call.env();
        let table = table(env);
        for &pointer in pointers {
            if pointer != 0 {
                table.add_ref(&mut env.sys.objects, pointer)?;
            }
        }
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
    make: impl FnOnce(&mut Env<'_>) -> Result<u32, Error>,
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
    make: impl FnOnce(&mut Env<'_>) -> Result<u32, Error>,
) -> Result<u32, Error> {
    let pointer = publish(&mut call.env(), make)?;
    write(call, out, u64::from(pointer))?;
    Ok(0)
}

/// Clear `out`, then fill it with the interface `find` returns.
pub(super) fn found(
    call: &mut Call<'_>,
    out: Output,
    find: impl FnOnce(&mut Env<'_>) -> Result<u32, Error>,
) -> Outcome {
    super::call((|| {
        write(call, out, 0)?;
        let pointer = find(&mut call.env())?;
        write(call, out, u64::from(pointer))
    })())
}

pub(super) fn retire64(call: &mut Call<'_>, mut released: Release) -> Outcome {
    let status = released.references;
    let interfaces64 = std::mem::take(&mut released.private_interfaces64);
    let interfaces32 = {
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
) -> Outcome {
    while let Some(pointer) = interfaces64.pop() {
        if pointer == 0 {
            continue;
        }
        if let Ok(outcome) = call.call_interface(pointer, 2, move |call, _| {
            drop_private64(call, interfaces64, interfaces32, status)
        }) {
            return outcome;
        }
        return Outcome::Return(Error::InvalidArgument.hresult());
    }
    super::drop_private(&mut call.env(), interfaces32, status)
}

pub(super) fn query(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<Iid>, Output),
) -> Outcome {
    let known = {
        let env = &call.env();
        ops::object(env, table(env), this.0).map(|_| ())
    };
    let iid = known.and_then(|()| read(call, iid));
    found(call, out, |env| ops::query(env, table(env), this.0, iid?))
}

pub(super) fn add_ref(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    let env = &mut call.env();
    Outcome::Return(ops::add_ref(env, table(env), this.0).unwrap_or(0))
}

pub(super) fn release(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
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
) -> Outcome {
    found(call, out, |env| {
        ops::related(env, table(env), this.0, relation)
    })
}

pub(super) fn set_private(
    call: &mut Call<'_>,
    (this, key, len, data): (Interface, GuestPtr64<Iid>, u32, GuestPtr64<u8>),
) -> Outcome {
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
        Err(error) => Outcome::Return(error.hresult()),
    }
}

pub(super) fn set_private_interface(
    call: &mut Call<'_>,
    (this, key, interface): (Interface, GuestPtr64<Iid>, u64),
) -> Outcome {
    let key = (|| {
        {
            let env = &call.env();
            ops::object(env, table(env), this.0)?;
        }
        read(call, key)
    })();
    let key = match key {
        Ok(key) => key,
        Err(error) => return Outcome::Return(error.hresult()),
    };
    if interface == 0 {
        return store_private64(call, this.0, key, Some(PrivateData::Interface64(0)));
    }
    match call.call_interface(interface, 1, move |call, _| {
        store_private64(call, this.0, key, Some(PrivateData::Interface64(interface)))
    }) {
        Ok(outcome) => outcome,
        Err(_) => Outcome::Return(Error::InvalidArgument.hresult()),
    }
}

fn store_private64(
    call: &mut Call<'_>,
    this: u32,
    key: Iid,
    value: Option<PrivateData>,
) -> Outcome {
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
            .call_interface(pointer, 2, |_, _| Outcome::Return(0))
            .unwrap_or_else(|_| Outcome::Return(Error::InvalidArgument.hresult())),
        Ok(Some(PrivateData::Interface(pointer))) if pointer != 0 => {
            super::unknown(&mut call.env(), pointer, 2, |_| Outcome::Return(0))
        }
        Ok(None) if remove => Outcome::Return(1),
        Ok(_) => Outcome::Return(0),
        Err(error) if acquired != 0 => call
            .call_interface(acquired, 2, move |_, _| Outcome::Return(error.hresult()))
            .unwrap_or_else(|_| Outcome::Return(error.hresult())),
        Err(error) => Outcome::Return(error.hresult()),
    }
}

pub(super) fn get_private(
    call: &mut Call<'_>,
    (this, key, length, data): (Interface, GuestPtr64<Iid>, GuestPtr64<u32>, GuestPtr64<u8>),
) -> Outcome {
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
            .call_interface(pointer, 1, |_, _| Outcome::Return(0))
            .unwrap_or_else(|_| Outcome::Return(Error::InvalidArgument.hresult())),
        Ok((_, pointer)) if pointer != 0 => {
            super::unknown(&mut call.env(), pointer, 1, |_| Outcome::Return(0))
        }
        Ok(_) => Outcome::Return(0),
        Err(error) => Outcome::Return(error.hresult()),
    }
}

/// Storage a method maps or unmaps: that of a resource, or what a deferred
/// context keeps of its next contents.
pub(super) struct Mapping {
    pub context: Option<u32>,
    pub resource: u32,
    pub subresource: u32,
}

impl Mapping {
    pub(super) fn of(resource: u32, subresource: u32) -> Self {
        Self {
            context: None,
            resource,
            subresource,
        }
    }

    pub(super) fn context(context: u32, resource: u32, subresource: u32) -> Self {
        Self {
            context: Some(context),
            resource,
            subresource,
        }
    }

    fn recording(&self, env: &Env<'_>) -> Option<u32> {
        self.context
            .filter(|&context| context::is_recording(env, context))
    }

    fn loan(&self, env: &Env<'_>, mode: u32) -> Option<Loan> {
        const READ: u32 = 1;
        const WRITE_DISCARD: u32 = 4;
        let table = table(env);
        let pointer = table.canonical(&env.sys.objects, self.resource)?;
        let object = table.get(&env.sys.objects, pointer)?;
        let storage = match self.recording(env) {
            Some(context) => context::recorded_mapping(env, context, pointer)?,
            None => object.mapped_storage()?,
        };
        if self.subresource >= object.resource()?.subresources() {
            return None;
        }
        let layout = storage.layout(self.subresource);
        Some(Loan {
            owner: storage.allocation(),
            at: layout.slice(storage.pointer(), 0),
            length: layout.size(),
            read: mode != WRITE_DISCARD,
            written: mode != READ,
        })
    }

    /// Run `do_map` with storage visible and lend the mapped region to the
    /// 64-bit caller. On OOM during `lend`, drops the map and returns
    /// `Error::Object(ObjectError::Exhausted)`.
    pub(super) fn map_with(
        self,
        call: &mut Call<'_>,
        mode: u32,
        do_map: impl FnOnce(&mut Env<'_>) -> Result<D3D11_MAPPED_SUBRESOURCE, Error>,
    ) -> Result<(u64, u32, u32), Error> {
        bridge::with_storage(call, |env| {
            let result = do_map(env)?;
            let Some(loan) = self.loan(env, mode) else {
                return Err(Error::InvalidArgument);
            };
            if lend(env, loan).is_err() {
                let recording = self.recording(env);
                if let Some(resource) = table(env).canonical(&env.sys.objects, self.resource) {
                    context::drop_map(env, recording, resource, self.subresource);
                }
                return Err(Error::Object(ObjectError::Exhausted));
            }
            Ok((
                mapped(env, result.pData),
                result.RowPitch,
                result.DepthPitch,
            ))
        })
    }

    /// Reclaim any lent storage before `after` runs.
    pub(super) fn unmap_with(
        self,
        call: &mut Call<'_>,
        after: impl FnOnce(&mut Env<'_>) -> Outcome,
    ) -> Outcome {
        bridge::with_storage(call, |env| {
            if let Some(loan) = self.loan(env, 0) {
                let _ = reclaim_loan(env, loan.at, loan.length);
            }
            after(env)
        })
    }
}

/// Check that `at` can be written with `T`.
pub(super) fn check_write<T>(call: &mut Call<'_>, at: GuestPtr64<T>) -> Result<(), Error> {
    call.check(at, Access::Write)
        .map_err(|_| Error::InvalidArgument)
}

#[cfg(test)]
mod tests;
