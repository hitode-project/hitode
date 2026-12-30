//! Microsoft x64 entries over the calls each front shares between conventions.
//!
//! An [`Entry`] decodes one method's arguments and moves the caller's 64-bit
//! memory; the front's own calls, on decoded values, do the rest. An entry
//! settles the object it is called on before it reads what the caller points to.
//! From there it reads and refuses in the order of its Win32 counterpart, so
//! both give a caller the same HRESULT and leave the same outputs behind.
//!
//! [`lookup`] finds an entry by the name its method is registered under, and
//! [`dispatch`] runs it against a [`Host`]. [`body`] finds the faster form of a
//! hot method, which the machine tries first. Interfaces are the `u32` keys of
//! [`adv_abi::com::InterfaceLayout::Win64`]. No method here returns a
//! structure, so none takes a hidden return pointer.
use adv_abi::com::Header64;
use adv_abi::guest::ms_x64::{
    Arguments, Callee, Class, DirectBody64, Frame, Invocation, ReturnValue, Scalar,
};
use adv_abi::guest::{GuestPtr64, Handle, Handle64};
use adv_abi::{Env, Outcome};
use adv_cpu::amd64::{Access, MemoryError};
use bytemuck::Pod;

/// A process stopped at a method's first instruction.
///
/// The guest's address space can be the very memory the environment's CPU sees
/// below 4 GiB, so the two are lent one at a time.
pub trait Host {
    fn invocation(&mut self) -> Invocation<'_>;
    /// Its `thunk` must be the method's, which diagnostics name.
    fn env(&mut self) -> Env<'_>;
}

/// A call an entry is answering.
pub struct Call<'a> {
    host: &'a mut dyn Host,
}

/// Answers a call, or fails where its stack arguments are out of reach.
pub type Entry = fn(&mut Call<'_>) -> Result<Outcome, MemoryError>;

/// The entry for a method or export, named as the registry names it.
pub fn lookup(module: &str, name: &str) -> Option<Entry> {
    match module {
        "d3d11.dll" => crate::d3d11::win64(name),
        #[cfg(feature = "gpu")]
        "d3d9.dll" => crate::d3d9::win64(name),
        "dsound.dll" => crate::dsound::win64(name),
        "dxgi.dll" => crate::dxgi::win64(name),
        _ => None,
    }
}

/// The host body for a hot method, which answers without an environment or
/// stops for its [`lookup`] entry to answer.
pub fn body(module: &str, name: &str) -> Option<DirectBody64> {
    match (module, name) {
        #[cfg(feature = "gpu")]
        ("d3d9.dll", name) => crate::d3d9::win64_body(name),
        _ => None,
    }
}

/// Run `entry` and [`settle`] what it asks for.
pub fn dispatch(entry: Entry, host: &mut dyn Host) -> Option<Outcome> {
    let outcome = entry(&mut Call { host }).unwrap_or_else(fault);
    settle(host, outcome)
}

/// Return a finished call to its caller. Any other outcome is the machine's to
/// carry out, and what its continuation answers comes back here.
pub fn settle(host: &mut dyn Host, outcome: Outcome) -> Option<Outcome> {
    let value = match outcome {
        Outcome::Return(value) => ReturnValue::scalar(value),
        Outcome::Return64(value) => ReturnValue::scalar(value),
        Outcome::ReturnF32(value) => ReturnValue::scalar(value),
        Outcome::ReturnF64(value) => ReturnValue::scalar(value),
        unfinished => return Some(unfinished),
    };
    host.invocation().finish(Some(value)).err().map(fault)
}

fn fault(error: MemoryError) -> Outcome {
    Outcome::Fail(format!("ABI guest memory fault: {error:?}"))
}

impl Call<'_> {
    pub fn env(&mut self) -> Env<'_> {
        self.host.env()
    }

    /// The arguments of a method or function, `this` included.
    pub fn arguments<T: Parameters>(&mut self) -> Result<T, MemoryError> {
        let invocation = self.host.invocation();
        T::decode(&mut invocation.arguments(Callee::Method, Some(Class::Integer)))
    }

    pub fn read<T: Pod>(&mut self, at: GuestPtr64<T>) -> Result<T, MemoryError> {
        at.read(self.host.invocation().space)
    }

    pub fn write<T: Pod>(&mut self, at: GuestPtr64<T>, value: T) -> Result<(), MemoryError> {
        at.write(self.host.invocation().space, value)
    }

    /// Whether a whole value could be read or written.
    pub fn check<T>(&mut self, at: GuestPtr64<T>, access: Access) -> Result<(), MemoryError> {
        self.range(at, size_of::<T>(), access)
    }

    /// Read `count` elements, touching nothing for an empty array.
    pub fn array<T: Pod>(&mut self, at: GuestPtr64<T>, count: u64) -> Result<Vec<T>, MemoryError> {
        let bytes = count
            .checked_mul(size_of::<T>() as u64)
            .and_then(|bytes| usize::try_from(bytes).ok())
            .ok_or(MemoryError::AddressOverflow)?;
        // The range is mapped before its size is allocated.
        self.range(at, bytes, Access::Read)?;
        let mut values = vec![T::zeroed(); count as usize];
        let space = self.host.invocation().space;
        space.read(at.addr(), bytemuck::cast_slice_mut(&mut values))?;
        Ok(values)
    }

    /// The interfaces an array of pointers names.
    pub fn interfaces(
        &mut self,
        at: GuestPtr64<GuestPtr64<Header64>>,
        count: u64,
    ) -> Result<Vec<u32>, MemoryError> {
        let pointers = self.array(at, count)?;
        Ok(pointers.into_iter().map(|p| Interface::from(p).0).collect())
    }

    pub fn read_bytes(&mut self, at: GuestPtr64<u8>, bytes: &mut [u8]) -> Result<(), MemoryError> {
        self.range(at, bytes.len(), Access::Read)?;
        self.host.invocation().space.read(at.addr(), bytes)
    }

    /// Write every byte or none.
    pub fn write_bytes(&mut self, at: GuestPtr64<u8>, bytes: &[u8]) -> Result<(), MemoryError> {
        self.range(at, bytes.len(), Access::Write)?;
        self.host.invocation().space.write(at.addr(), bytes)
    }

    /// Whether `length` bytes could be read or written.
    pub fn range<T>(
        &mut self,
        at: GuestPtr64<T>,
        length: usize,
        access: Access,
    ) -> Result<(), MemoryError> {
        if length != 0 && at.is_null() {
            return Err(MemoryError::Unmapped(0));
        }
        let space = self.host.invocation().space;
        space.check(at.addr(), length, access)
    }
}

/// An interface argument by its key: zero for null, and for a pointer no
/// interface can have a key none is registered under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interface(pub u32);

impl From<GuestPtr64<Header64>> for Interface {
    fn from(pointer: GuestPtr64<Header64>) -> Self {
        if pointer.is_null() {
            Self(0)
        } else {
            // Interfaces are aligned, so this key is never one's.
            Self(pointer.key().unwrap_or(u32::MAX))
        }
    }
}

impl Scalar for Interface {
    const CLASS: Class = Class::Integer;
    fn from_bits(bits: u64) -> Self {
        GuestPtr64::new(bits).into()
    }
    fn into_bits(self) -> u64 {
        u64::from(self.0)
    }
}

/// The handle an argument holds. `u32::MAX`, which names no object or window,
/// stands for a value that is not a handle's.
pub fn handle(wide: Handle64) -> u32 {
    wide.narrow().map_or(u32::MAX, |handle| handle.0)
}

/// A handle as a 64-bit process sees it.
pub fn wide_handle(handle: u32) -> Handle64 {
    Handle(handle).into()
}

/// Arguments decoded in order from their registers and stack slots.
pub trait Parameters: Sized {
    fn decode<F: Frame>(arguments: &mut Arguments<'_, F>) -> Result<Self, F::Fault>;
}

macro_rules! parameters {
    ($($name:ident)+) => {
        impl<$($name: Scalar),+> Parameters for ($($name,)+) {
            fn decode<Fr: Frame>(arguments: &mut Arguments<'_, Fr>) -> Result<Self, Fr::Fault> {
                Ok(($(arguments.next::<$name>()?,)+))
            }
        }
    };
}
parameters!(A);
parameters!(A B);
parameters!(A B C);
parameters!(A B C D);
parameters!(A B C D E);
parameters!(A B C D E F);
parameters!(A B C D E F G);
parameters!(A B C D E F G H);
parameters!(A B C D E F G H I);
parameters!(A B C D E F G H I J);
parameters!(A B C D E F G H I J K L);

/// Defines `$lookup`, naming entries by interface and method. A handler takes
/// the call, any values given here, and its arguments as one tuple.
macro_rules! entries {
    ($vis:vis fn $lookup:ident { $($face:literal {
        $($method:ident => $handler:ident $(($($given:expr),+))?),+ $(,)?
    })+ }) => {
        $vis fn $lookup(name: &str) -> Option<$crate::win64::Entry> {
            Some(match name {
                $($(concat!($face, "::", stringify!($method)) => |call| {
                    let arguments = call.arguments()?;
                    Ok($handler(call, $($($given,)+)? arguments))
                },)+)+
                _ => return None,
            })
        }

        /// The methods above, which the registry must know as well.
        #[cfg(test)]
        $vis const METHODS: &[&str] = &[$($(concat!($face, "::", stringify!($method)),)+)+];
    };
}
pub(crate) use entries;

#[cfg(test)]
pub(crate) mod tests;
