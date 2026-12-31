//! How each parameter of a bridged method is carried across.
//!
//! The ABI metadata gives a parameter's type, which settles most of them: a
//! value, an interface, or a pointer to one known record. What a type cannot say
//! comes from the front's [`Rule`]s: how long an array is, and what a `void`
//! pointer leads to.
use super::shape::{self, Field, Shape};
use super::{Call, LONGEST_NAME};
use adv_abi::Env;
use adv_abi::guest::GuestPtr64;
use adv_abi::signature::{self, AbiKind};
use std::collections::HashMap;
use std::sync::OnceLock;

/// The methods and exports of one module its Win32 handlers answer.
pub(crate) struct Front {
    pub module: &'static str,
    /// Interfaces, each with the one whose names its inherited methods are
    /// registered under, if that is another.
    pub faces: &'static [(&'static str, Option<&'static str>)],
    pub exports: &'static [&'static str],
    /// Methods the metadata lacks: their names and parameter types.
    pub undocumented: &'static [(&'static str, &'static [&'static str])],
    /// The exception for a parameter, by interface (empty for an export),
    /// method and position, `this` being the first.
    pub rule: fn(&str, &str, usize) -> Option<Rule>,
    /// What a method answers that is called on no interface of its own, by
    /// interface and method. One that counts references answers zero.
    pub refusal: fn(&str, &str) -> u32,
    /// What a method does with storage its caller sees, by interface and method.
    pub storage: fn(&str, &str) -> Storage,
}

/// What a method that maps or unmaps storage does around its handler, to
/// [lend](crate::win64::lend) it and [reclaim](crate::win64::reclaim) it.
#[derive(Clone, Copy, Default)]
pub(crate) struct Storage {
    /// Runs before the handler, on its frame.
    pub before: Option<fn(&mut Env<'_>)>,
    /// Runs once the handler has answered, and answers for the call.
    pub after: Option<fn(&mut Env<'_>, u32) -> u32>,
}

impl Storage {
    /// Of a method that maps none.
    #[allow(dead_code)]
    pub fn none(_: &str, _: &str) -> Self {
        Self::default()
    }
}

/// What a front knows about a parameter beyond its type.
#[derive(Clone, Copy)]
pub(crate) enum Rule {
    Array(Count),
    Exactly(Parameter),
}

/// How many elements an array has at most. The method reads only what it wants
/// of them, so none are counted that it counts itself.
#[derive(Clone, Copy)]
pub(crate) enum Count {
    One,
    Fixed(u64),
    /// The value of another argument.
    Argument(u8),
    /// The DWORD another argument points to.
    At(u8),
    /// As many as a name has: the method stops at the first zero.
    Name,
    /// Computed from the arguments; `None` where no array is that long.
    Measured(fn(&mut Call<'_>, &[u64]) -> Option<u64>),
}

impl Count {
    /// The length for a call with `arguments`.
    pub(super) fn resolve(self, call: &mut Call<'_>, arguments: &[u64]) -> Option<u64> {
        match self {
            Self::One => Some(1),
            Self::Fixed(count) => Some(count),
            Self::Argument(index) => Some(arguments[usize::from(index)]),
            Self::At(index) => {
                let at = GuestPtr64::<u32>::new(arguments[usize::from(index)]);
                // A method that cannot read the count has no use for the array.
                Some(call.read(at).unwrap_or(0).into())
            }
            Self::Name => Some(LONGEST_NAME as u64),
            Self::Measured(measure) => measure(call, arguments),
        }
    }
}

/// The bytes of initial data subresource `index` takes, given its row and slice
/// pitch. The outer `None` ends the subresources.
pub(crate) type InitialData =
    fn(&mut Call<'_>, &[u64], u32, Option<(u32, u32)>) -> Option<Option<u32>>;

#[derive(Clone, Copy)]
#[allow(dead_code)]
pub(crate) enum Parameter {
    /// An integer of up to 32 bits, which the mask selects.
    Word(u32),
    /// Two Win32 words: an integer or a structure of eight bytes.
    Wide,
    Float,
    Size,
    Handle,
    Interface,
    /// Storage the caller got from a method, or pixels it gave one.
    Storage,
    /// Storage whose address the front has found already.
    Known(u32),
    /// An interface the guest implements, or null.
    Foreign,
    /// The same for a method that keeps a null pointer as if it were an
    /// interface, which then reads back as one.
    ForeignOrNull,
    /// An array of these elements.
    Block(Shape, Count),
    /// What the arguments make of it.
    Depends(fn(&mut Call<'_>, &[u64]) -> Parameter),
    /// A GUID, or one of the numbers up to 2 that stand for some.
    Selector,
    /// A pointer the method compares with null at most.
    Opaque,
    /// A value for the callback.
    Context,
    /// A guest function and what it is passed.
    Callback(&'static [Passed]),
    /// A value to store, then its size, then flags whose lowest bit says that
    /// it is an interface.
    PrivateValue,
    PrivateSize,
    /// The room for a stored value, and where the value goes.
    StoredSize,
    StoredData,
    /// `D3D10_SUBRESOURCE_DATA` for each subresource.
    Initial(InitialData),
}

impl Parameter {
    /// A record of `bytes` that both conventions share.
    pub fn record(bytes: u32) -> Self {
        Self::Block(Shape::Bytes(bytes), Count::One)
    }
}

/// An argument a method passes to a callback.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Passed {
    Interface,
    Handle,
    Context,
    Guid,
    Text,
    WideText,
    SurfaceDescription,
}

pub(super) struct Plan {
    pub module: &'static str,
    pub parameters: Vec<Parameter>,
    pub returns_handle: bool,
    /// The answer to a receiver that is no such interface, if there is one.
    pub refusal: Option<u32>,
    pub storage: Storage,
}

impl Plan {
    /// What the method's callback is passed.
    pub fn passed(&self) -> &'static [Passed] {
        let passed = self
            .parameters
            .iter()
            .find_map(|parameter| match parameter {
                Parameter::Callback(passed) => Some(*passed),
                _ => None,
            });
        passed.unwrap_or_default()
    }
}

/// The plan of the method or export `name`.
pub(super) fn find(name: &str) -> Option<&'static Plan> {
    plans().get(name)
}

#[cfg(test)]
pub(super) fn all() -> impl Iterator<Item = (&'static str, &'static Plan)> {
    plans().iter().map(|(name, plan)| (name.as_str(), plan))
}

fn plans() -> &'static HashMap<String, Plan> {
    static PLANS: OnceLock<HashMap<String, Plan>> = OnceLock::new();
    PLANS.get_or_init(|| {
        let mut plans = HashMap::new();
        for front in super::super::fronts() {
            let mut add = |name: String, parameters, returns_handle| {
                let method = name.split_once("::");
                let refusal = method.map(|(face, method)| match method {
                    "AddRef" | "Release" => 0,
                    _ => (front.refusal)(face, method),
                });
                let (face, method) = method.unwrap_or(("", &name));
                let storage = (front.storage)(face, method);
                let plan = Plan {
                    storage,
                    module: front.module,
                    parameters,
                    returns_handle,
                    refusal,
                };
                let former = plans.insert(name, plan);
                debug_assert!(former.is_none());
            };
            for signature in signature::com_signatures() {
                let mut faces = front.faces.iter();
                let Some((face, base)) = faces.find(|(face, _)| *face == signature.module) else {
                    continue;
                };
                let inherits = |base| signature::lookup_com(base, signature.name).is_some();
                if base.is_some_and(inherits) {
                    continue;
                }
                let name = format!("{face}::{}", signature.name);
                let handle = signature.return_kind == AbiKind::Handle;
                add(name, documented(front, face, signature), handle);
            }
            for export in front.exports {
                let signature = signature::lookup(front.module, export).unwrap();
                let handle = signature.return_kind == AbiKind::Handle;
                add(export.to_string(), documented(front, "", signature), handle);
            }
            for (name, types) in front.undocumented {
                let (face, method) = name.split_once("::").unwrap_or(("", name));
                let this = (!face.is_empty()).then_some("IUnknown");
                let types = this.into_iter().chain(types.iter().copied());
                let parameters = types
                    .enumerate()
                    .map(|(index, name)| parameter(front, (face, method, index), name, kind(name)));
                add(name.to_string(), parameters.collect(), false);
            }
        }
        plans
    })
}

fn documented(front: &Front, face: &str, signature: &signature::Signature) -> Vec<Parameter> {
    let parameters = signature.parameters.iter().enumerate();
    parameters
        .map(|(index, parameter)| {
            if index == 0 && !face.is_empty() {
                return Parameter::Interface;
            }
            let place = (face, signature.name, index);
            self::parameter(front, place, parameter.type_name, parameter.kind)
        })
        .collect()
}

/// The kind of an [undocumented](Front::undocumented) type.
fn kind(name: &str) -> AbiKind {
    match name {
        "u32" => AbiKind::U32,
        "f32" => AbiKind::F32,
        "HWND" | "HDC" | "HMODULE" => AbiKind::Handle,
        _ => AbiKind::Pointer,
    }
}

fn parameter(
    front: &Front,
    (face, method, index): (&str, &str, usize),
    type_name: &str,
    kind: AbiKind,
) -> Parameter {
    let rule = (front.rule)(face, method, index);
    if let Some(Rule::Exactly(parameter)) = rule {
        return parameter;
    }
    let count = match rule {
        Some(Rule::Array(count)) => Some(count),
        _ => None,
    };
    let block = |shape| Parameter::Block(shape, count.unwrap_or(Count::One));
    let name = type_name.rsplit('.').next().unwrap();
    match kind {
        AbiKind::U32 | AbiKind::I32 => match name {
            "usize" | "isize" => Parameter::Size,
            "u8" => Parameter::Word(0xff),
            "u16" | "WORD" => Parameter::Word(0xffff),
            _ => Parameter::Word(u32::MAX),
        },
        AbiKind::F32 => Parameter::Float,
        AbiKind::U64 | AbiKind::I64 | AbiKind::Aggregate => Parameter::Wide,
        AbiKind::Handle => Parameter::Handle,
        AbiKind::AnsiString | AbiKind::WideString => {
            let letter = if kind == AbiKind::AnsiString { 1 } else { 2 };
            Parameter::Block(Shape::Bytes(letter), count.unwrap_or(Count::Name))
        }
        _ => match name.strip_suffix('*') {
            None if shape::is_interface(name) => Parameter::Interface,
            Some("void*") => block(Shape::Record(&[Field::Pointer])),
            Some("void") if count.is_some() => block(Shape::Bytes(1)),
            Some(name) if let Some(shape) = shape::named(name) => block(shape),
            _ => unreachable!("{face}::{method} has an unknown {type_name} at {index}"),
        },
    }
}

/// `count` elements of `size` bytes.
#[cfg(feature = "gpu")]
#[allow(dead_code)]
pub(crate) fn bytes(count: u64, size: u64) -> Option<u64> {
    count.checked_mul(size)
}

/// The private data methods of Direct3D 10 and 11 objects, and in part DXGI's.
#[allow(dead_code)]
pub(crate) fn private_data(method: &str, index: usize) -> Option<Rule> {
    Some(match (method, index) {
        ("GetPrivateData", 2) => Rule::Exactly(Parameter::StoredSize),
        ("GetPrivateData", 3) => Rule::Exactly(Parameter::StoredData),
        ("SetPrivateData", 3) => Rule::Array(Count::Argument(2)),
        ("SetPrivateDataInterface", 2) => Rule::Exactly(Parameter::ForeignOrNull),
        _ => return None,
    })
}
