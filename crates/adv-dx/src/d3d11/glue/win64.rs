//! Microsoft x64 entries for the device and its immediate context.
mod bridged;

use super::*;
use crate::win64::{Call, Entry, Interface};
use adv_abi::{com::Header64, guest::GuestPtr64};

pub(crate) use bridged::WIN64;

/// Where a caller wants an interface pointer.
pub(super) type Output = GuestPtr64<u64>;
/// An array of interface pointers.
pub(super) type Interfaces = GuestPtr64<GuestPtr64<Header64>>;

pub(crate) fn lookup(name: &str) -> Option<Entry> {
    device::win64::lookup(name).or_else(|| context::win64::lookup(name))
}

pub(super) fn read<T: Pod>(call: &mut Call<'_>, at: GuestPtr64<T>) -> Result<T, Error> {
    call.read(at).map_err(|_| Error::InvalidArgument)
}

pub(super) fn write<T: Pod>(call: &mut Call<'_>, at: GuestPtr64<T>, value: T) -> Result<(), Error> {
    call.write(at, value).map_err(|_| Error::InvalidArgument)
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
    let env = &mut call.env();
    let released = ops::release(env, table(env), this.0);
    retire(env, released)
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

#[cfg(test)]
mod tests;
