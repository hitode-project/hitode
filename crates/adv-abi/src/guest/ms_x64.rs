//! The Microsoft x64 calling convention.
//!
//! Every argument owns one position, and position N names both an integer and
//! an SSE register: RCX/XMM0, RDX/XMM1, R8/XMM2, R9/XMM3. Later positions are
//! eight-byte stack slots above the 32-byte home space the caller reserves for
//! the first four. Stack offsets here are from RSP at function entry, where
//! `[rsp]` holds the return address. The caller pops the arguments.
//!
//! [`Prototype`] places a function's values, [`Arguments`] and [`ReturnValue`]
//! decode and answer a call the guest made, and [`Outgoing`] lays out a call
//! the host makes. [`DirectBody`] binds a host leaf function to a prototype for
//! generated code to call, and [`DirectBody64`] one the host itself runs.
//! [`Invocation`] is the call itself, over AMD64 registers and memory.
use adv_cpu::body::{BodyContext, BodyResult};

use super::{GuestPtr64, Handle64, Usize64};

pub mod direct;
mod invocation;
pub use direct::DirectBody64;
pub use invocation::Invocation;

/// Bytes a caller reserves below the stack arguments for the callee to spill
/// the register arguments, however many there are.
pub const HOME_SPACE: u32 = 0x20;
const RETURN_ADDRESS: u32 = 8;
const REGISTER_POSITIONS: u32 = 4;

/// Integer registers, numbered as instructions encode them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Gpr {
    Rax,
    Rcx,
    Rdx,
    Rbx,
    Rsp,
    Rbp,
    Rsi,
    Rdi,
    R8,
    R9,
    R10,
    R11,
    R12,
    R13,
    R14,
    R15,
}

/// An SSE register, XMM0 to XMM15.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Xmm(pub u8);

const ARGUMENT_GPRS: [Gpr; 4] = [Gpr::Rcx, Gpr::Rdx, Gpr::R8, Gpr::R9];

/// A set of registers, bit N standing for the register numbered N.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegisterMask {
    pub gpr: u16,
    pub xmm: u16,
}

impl RegisterMask {
    pub const fn has_gpr(self, register: Gpr) -> bool {
        self.gpr & (1 << register as u8) != 0
    }
    pub const fn has_xmm(self, register: Xmm) -> bool {
        self.xmm & (1 << register.0) != 0
    }
}

/// Registers a callee preserves: RBX, RBP, RDI, RSI, R12 to R15 and all of
/// XMM6 to XMM15. RSP is not listed; the return itself restores it.
pub const NONVOLATILE: RegisterMask = RegisterMask {
    gpr: 1 << Gpr::Rbx as u8
        | 1 << Gpr::Rbp as u8
        | 1 << Gpr::Rsi as u8
        | 1 << Gpr::Rdi as u8
        | 0xf << Gpr::R12 as u8,
    xmm: 0xffc0,
};

/// What decides where a value travels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Integers up to 64 bits, pointers and handles.
    Integer,
    F32,
    F64,
    /// `__m128` and its integer and double forms.
    Vector,
    /// A plain C structure or union of this many bytes: no user-provided
    /// constructor, destructor or copy assignment, no base class or virtual
    /// function, and no private, protected or reference member.
    Aggregate(u32),
    /// Any other C++ class of this many bytes whose copy constructor is
    /// trivial. Arguments travel as for [`Self::Aggregate`], but a function
    /// returns it through the hidden pointer whatever its size.
    Object(u32),
    /// A C++ class without a trivial copy constructor. Its address travels,
    /// as an argument and as a result, whatever its size.
    NonTrivialCopy,
}

/// Aggregates of these sizes travel as integers of the same size.
const fn register_sized(bytes: u32) -> bool {
    matches!(bytes, 1 | 2 | 4 | 8)
}

impl Class {
    /// Whether an argument is passed as the address of a copy the caller makes,
    /// in the integer register or stack slot of its position. Copies of
    /// vectors and aggregates are 16-byte aligned.
    pub const fn by_reference(self) -> bool {
        match self {
            Self::Vector | Self::NonTrivialCopy => true,
            Self::Aggregate(bytes) | Self::Object(bytes) => !register_sized(bytes),
            _ => false,
        }
    }
    const fn floating(self) -> bool {
        matches!(self, Self::F32 | Self::F64)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Callee {
    /// A free or static member function.
    Function,
    /// A C++ or COM method, whose first parameter is `this`. Methods return
    /// aggregates of every size through the hidden pointer.
    Method,
}

/// Where a result travels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Return {
    Void,
    Rax,
    Xmm0,
    /// Written through a pointer the caller passes, which the callee returns
    /// in RAX. It takes the first position, or the one after `this`.
    Hidden,
}

impl Return {
    pub const fn of(callee: Callee, class: Option<Class>) -> Self {
        match class {
            None => Self::Void,
            Some(Class::Integer) => Self::Rax,
            Some(Class::F32 | Class::F64 | Class::Vector) => Self::Xmm0,
            Some(Class::Aggregate(bytes)) => {
                if matches!(callee, Callee::Function) && register_sized(bytes) {
                    Self::Rax
                } else {
                    Self::Hidden
                }
            }
            Some(Class::Object(_) | Class::NonTrivialCopy) => Self::Hidden,
        }
    }
    /// The position the hidden return pointer takes.
    const fn hidden_position(self, callee: Callee) -> Option<u32> {
        match (self, callee) {
            (Self::Hidden, Callee::Function) => Some(0),
            (Self::Hidden, Callee::Method) => Some(1),
            _ => None,
        }
    }
}

/// Where one argument travels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Gpr(Gpr),
    Xmm(Xmm),
    /// A floating-point value a variadic call passes in both registers.
    Both(Xmm, Gpr),
    /// Offset from RSP at function entry.
    Stack(u32),
}

impl Slot {
    const fn at(position: u32, floating: bool, variadic: bool) -> Self {
        if position >= REGISTER_POSITIONS {
            return Self::Stack(RETURN_ADDRESS + HOME_SPACE + 8 * (position - REGISTER_POSITIONS));
        }
        let gpr = ARGUMENT_GPRS[position as usize];
        let xmm = Xmm(position as u8);
        match (floating, variadic) {
            (false, _) => Self::Gpr(gpr),
            (true, false) => Self::Xmm(xmm),
            (true, true) => Self::Both(xmm, gpr),
        }
    }
}

/// A function's shape. A method lists `this` as its first parameter.
#[derive(Clone, Copy, Debug)]
pub struct Prototype<'a> {
    pub callee: Callee,
    pub result: Option<Class>,
    pub parameters: &'a [Class],
    pub variadic: bool,
}

impl Prototype<'_> {
    pub const fn returns(&self) -> Return {
        Return::of(self.callee, self.result)
    }
    const fn hidden_position(&self) -> Option<u32> {
        self.returns().hidden_position(self.callee)
    }
    /// Positions in use, counting the hidden return pointer.
    pub const fn positions(&self) -> u32 {
        self.parameters.len() as u32 + self.hidden_position().is_some() as u32
    }
    /// Where the value at `position` travels, the hidden return pointer included.
    pub const fn slot(&self, position: u32) -> Option<Slot> {
        if position >= self.positions() {
            return None;
        }
        let index = match self.hidden_position() {
            Some(hidden) if position == hidden => {
                return Some(Slot::at(position, false, false));
            }
            Some(hidden) if position > hidden => position - 1,
            _ => position,
        };
        let floating = self.parameters[index as usize].floating();
        Some(Slot::at(position, floating, self.variadic))
    }
}

/// A value that fits one position.
pub trait Scalar: Copy {
    const CLASS: Class;
    /// Bits above the value's own width are undefined in registers and slots.
    fn from_bits(bits: u64) -> Self;
    fn into_bits(self) -> u64;
}

macro_rules! scalar {
    ($ty:ty, $class:ident, $from:expr, $into:expr) => {
        impl Scalar for $ty {
            const CLASS: Class = Class::$class;
            fn from_bits(bits: u64) -> Self {
                ($from)(bits)
            }
            fn into_bits(self) -> u64 {
                ($into)(self)
            }
        }
    };
}
scalar!(u32, Integer, |v| v as u32, u64::from);
scalar!(i32, Integer, |v| v as i32, |v| u64::from(v as u32));
scalar!(u64, Integer, |v| v, |v| v);
scalar!(i64, Integer, |v| v as i64, |v| v as u64);
scalar!(f32, F32, |v| f32::from_bits(v as u32), |v: f32| u64::from(
    v.to_bits()
));
scalar!(f64, F64, f64::from_bits, f64::to_bits);
scalar!(Handle64, Integer, Handle64, |v: Handle64| v.0);
scalar!(Usize64, Integer, Usize64, |v: Usize64| v.0);
impl<T> Scalar for GuestPtr64<T> {
    const CLASS: Class = Class::Integer;
    fn from_bits(bits: u64) -> Self {
        Self::new(bits)
    }
    fn into_bits(self) -> u64 {
        self.addr()
    }
}

/// The registers and stack of a guest at function entry.
pub trait Frame {
    type Fault;
    fn gpr(&self, register: Gpr) -> u64;
    /// The low half of the register, which holds any scalar.
    fn xmm(&self, register: Xmm) -> u64;
    /// The eight bytes at `offset` from RSP.
    fn stack(&self, offset: u32) -> Result<u64, Self::Fault>;
    /// The bits `slot` holds. Of [`Slot::Both`], a caller must fill only the
    /// integer copy once it is past a variadic function's named parameters.
    fn slot(&self, slot: Slot) -> Result<u64, Self::Fault> {
        match slot {
            Slot::Gpr(gpr) | Slot::Both(_, gpr) => Ok(self.gpr(gpr)),
            Slot::Xmm(xmm) => Ok(self.xmm(xmm)),
            Slot::Stack(offset) => self.stack(offset),
        }
    }
}

/// An aggregate argument: its value when it fits a register, else the address
/// of the caller's copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByValue<T> {
    Value(T),
    Reference(GuestPtr64<T>),
}

/// Parameter cursor over a call the guest made.
pub struct Arguments<'a, F> {
    frame: &'a F,
    position: u32,
    hidden: Option<u32>,
    ellipsis: bool,
}

impl<'a, F: Frame> Arguments<'a, F> {
    pub fn new(frame: &'a F, callee: Callee, result: Option<Class>) -> Self {
        Self {
            frame,
            position: 0,
            hidden: Return::of(callee, result).hidden_position(callee),
            ellipsis: false,
        }
    }

    /// Where to write a [`Return::Hidden`] result; also the value to return.
    pub fn hidden_return<T>(&self) -> Option<GuestPtr64<T>> {
        let register = ARGUMENT_GPRS[self.hidden? as usize];
        Some(GuestPtr64::new(self.frame.gpr(register)))
    }

    /// The named parameters are done. A variadic callee takes floating-point
    /// values after them from the integer registers.
    pub fn ellipsis(&mut self) {
        self.ellipsis = true;
    }

    fn bits(&mut self, floating: bool) -> Result<u64, F::Fault> {
        if self.hidden == Some(self.position) {
            self.position += 1;
        }
        let slot = Slot::at(self.position, floating, self.ellipsis);
        let bits = self.frame.slot(slot)?;
        self.position += 1;
        Ok(bits)
    }

    #[allow(
        clippy::should_implement_trait,
        reason = "each argument can have a different decoded type"
    )]
    pub fn next<T: Scalar>(&mut self) -> Result<T, F::Fault> {
        self.bits(T::CLASS.floating()).map(T::from_bits)
    }

    /// Take a [`Class::Aggregate`] or [`Class::Object`]. A
    /// [`Class::NonTrivialCopy`] is always a [`GuestPtr64`] to take with
    /// [`Self::next`].
    pub fn aggregate<T: bytemuck::Pod>(&mut self) -> Result<ByValue<T>, F::Fault> {
        let size = core::mem::size_of::<T>();
        let bits = self.bits(false)?;
        Ok(if Class::Aggregate(size as u32).by_reference() {
            ByValue::Reference(GuestPtr64::new(bits))
        } else {
            ByValue::Value(bytemuck::pod_read_unaligned(&bits.to_le_bytes()[..size]))
        })
    }
}

/// A result in the register that carries it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReturnValue {
    Rax(u64),
    Xmm0(u128),
}

impl ReturnValue {
    /// A function that returned [`Return::Hidden`] passes the pointer here.
    pub fn scalar<T: Scalar>(value: T) -> Self {
        if T::CLASS.floating() {
            Self::Xmm0(u128::from(value.into_bits()))
        } else {
            Self::Rax(value.into_bits())
        }
    }
    /// A free function's [`Class::Aggregate`] result, when it fits RAX.
    pub fn aggregate<T: bytemuck::Pod>(value: T) -> Option<Self> {
        let bytes = bytemuck::bytes_of(&value);
        register_sized(bytes.len() as u32).then(|| {
            let mut bits = [0; 8];
            bits[..bytes.len()].copy_from_slice(bytes);
            Self::Rax(u64::from_le_bytes(bits))
        })
    }
}

/// The arguments of a call the host makes. Push them in position order, with
/// the hidden return pointer and by-reference copies as [`GuestPtr64`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outgoing {
    variadic: bool,
    position: u32,
    /// Values for RCX, RDX, R8 and R9.
    pub gpr: [u64; 4],
    /// Low halves of XMM0 to XMM3.
    pub xmm: [u64; 4],
    /// Stack arguments in ascending order, above the home space.
    pub stack: Vec<u64>,
}

impl Outgoing {
    pub fn new(variadic: bool) -> Self {
        Self {
            variadic,
            ..Self::default()
        }
    }

    /// C promotes a `float` after the ellipsis, so pass it as `f64`.
    pub fn push<T: Scalar>(&mut self, value: T) -> &mut Self {
        let bits = value.into_bits();
        let index = self.position as usize;
        match Slot::at(self.position, T::CLASS.floating(), self.variadic) {
            Slot::Gpr(_) => self.gpr[index] = bits,
            Slot::Xmm(_) => self.xmm[index] = bits,
            Slot::Both(..) => {
                self.gpr[index] = bits;
                self.xmm[index] = bits;
            }
            Slot::Stack(_) => self.stack.push(bits),
        }
        self.position += 1;
        self
    }

    /// Bytes to reserve below a 16-byte aligned RSP, which stays aligned for
    /// the call instruction: the home space and the stack arguments.
    pub fn stack_bytes(&self) -> u32 {
        (HOME_SPACE + 8 * self.stack.len() as u32).next_multiple_of(16)
    }
}

/// Where a 64-bit direct body takes an input from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    /// An argument's register or stack slot; the low half of an SSE register.
    Argument(Slot),
    /// A value fixed when the function binds.
    Const(u64),
    /// GS base (the current thread's TEB).
    Teb,
}

/// A 64-bit body as generated code calls it: the context, then seven inputs.
/// `BodyResult::value` holds the bits for RAX or the low half of XMM0;
/// `BodyResult::extra` keeps its slow and yield flags.
pub type BodyFn =
    unsafe extern "C" fn(*const BodyContext, u64, u64, u64, u64, u64, u64, u64) -> BodyResult;

/// The 64-bit counterpart of [`adv_cpu::body::DirectBody`]. The caller pops
/// the arguments, so a binding has no pop count.
#[derive(Clone, Copy, Debug)]
pub struct DirectBody {
    pub call: BodyFn,
    /// Packed inputs followed by `None` padding.
    pub inputs: [Option<Input>; 7],
    pub output: Return,
    /// As in [`adv_cpu::body::DirectBody::fp_clean`].
    pub fp_clean: bool,
}

impl DirectBody {
    /// Bind `call` to take every position of `prototype` in order, the hidden
    /// return pointer included. `None` if they exceed the inputs, or if a
    /// variadic list or a vector result has no input or output to travel in.
    pub const fn bind(call: BodyFn, prototype: &Prototype<'_>, fp_clean: bool) -> Option<Self> {
        let Some(inputs) = place(prototype) else {
            return None;
        };
        Some(Self {
            call,
            inputs,
            output: prototype.returns(),
            fp_clean,
        })
    }

    /// Append an input that is not an argument.
    pub const fn with(mut self, input: Input) -> Option<Self> {
        if append(&mut self.inputs, input) {
            Some(self)
        } else {
            None
        }
    }
}

/// Inputs that take every position of `prototype` in order.
const fn place(prototype: &Prototype<'_>) -> Option<[Option<Input>; 7]> {
    if prototype.variadic || matches!(prototype.result, Some(Class::Vector)) {
        return None;
    }
    let mut inputs = [None; 7];
    let mut position = 0;
    while let Some(slot) = prototype.slot(position) {
        if !append(&mut inputs, Input::Argument(slot)) {
            return None;
        }
        position += 1;
    }
    Some(inputs)
}

/// Fill the first free input, if one is left.
const fn append(inputs: &mut [Option<Input>; 7], input: Input) -> bool {
    let mut index = 0;
    while index < inputs.len() {
        if inputs[index].is_none() {
            inputs[index] = Some(input);
            return true;
        }
        index += 1;
    }
    false
}

#[cfg(test)]
mod tests;
