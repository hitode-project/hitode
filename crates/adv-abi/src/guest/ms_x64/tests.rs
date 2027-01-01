//! Placement rules from Microsoft's x64 calling convention documentation.
use super::*;
use Class::{Aggregate, F32, F64, Integer, NonTrivialCopy, Object, Vector};

fn slots(prototype: Prototype<'_>) -> Vec<Slot> {
    (0..prototype.positions())
        .map(|position| prototype.slot(position).unwrap())
        .collect()
}

fn function<'a>(result: Option<Class>, parameters: &'a [Class]) -> Prototype<'a> {
    Prototype {
        callee: Callee::Function,
        result,
        parameters,
        variadic: false,
    }
}

/// A call as the callee sees it.
struct Entry(Outgoing);
#[derive(Debug, PartialEq)]
struct Missing(u32);
impl Frame for Entry {
    type Fault = Missing;
    fn gpr(&self, register: Gpr) -> u64 {
        self.0.gpr[ARGUMENT_GPRS.iter().position(|&r| r == register).unwrap()]
    }
    fn xmm(&self, register: Xmm) -> u64 {
        self.0.xmm[usize::from(register.0)]
    }
    fn stack(&self, offset: u32) -> Result<u64, Missing> {
        let index = (offset - RETURN_ADDRESS - HOME_SPACE) / 8;
        let value = self.0.stack.get(index as usize);
        value.copied().ok_or(Missing(offset))
    }
}

#[test]
fn positions_select_registers_by_class_and_never_compact() {
    let mixed = [Integer, F64, Integer, F32, F64, Integer];
    assert_eq!(
        slots(function(None, &mixed)),
        [
            Slot::Gpr(Gpr::Rcx),
            Slot::Xmm(Xmm(1)),
            Slot::Gpr(Gpr::R8),
            Slot::Xmm(Xmm(3)),
            Slot::Stack(0x28),
            Slot::Stack(0x30),
        ]
    );
    assert_eq!(function(None, &mixed).slot(6), None);
    let swapped = [F32, Integer, F64, Integer];
    assert_eq!(
        slots(function(None, &swapped)),
        [
            Slot::Xmm(Xmm(0)),
            Slot::Gpr(Gpr::Rdx),
            Slot::Xmm(Xmm(2)),
            Slot::Gpr(Gpr::R9),
        ]
    );
}

#[test]
fn aggregates_travel_as_integers_only_at_register_sizes() {
    for bytes in [1, 2, 4, 8] {
        assert!(!Aggregate(bytes).by_reference());
        assert_eq!(function(Some(Aggregate(bytes)), &[]).returns(), Return::Rax);
    }
    for bytes in [3, 5, 6, 7, 9, 12, 16, 64] {
        assert!(Aggregate(bytes).by_reference());
        assert_eq!(
            function(Some(Aggregate(bytes)), &[]).returns(),
            Return::Hidden
        );
    }
    assert!(Vector.by_reference());
    assert_eq!(
        slots(function(None, &[Vector, Aggregate(16), Aggregate(8)])),
        [Slot::Gpr(Gpr::Rcx), Slot::Gpr(Gpr::Rdx), Slot::Gpr(Gpr::R8)]
    );
    for (result, expected) in [
        (None, Return::Void),
        (Some(Integer), Return::Rax),
        (Some(F32), Return::Xmm0),
        (Some(F64), Return::Xmm0),
        (Some(Vector), Return::Xmm0),
    ] {
        assert_eq!(function(result, &[]).returns(), expected);
    }
}

#[test]
fn hidden_return_pointer_shifts_later_positions() {
    let parameters = [Integer, F64, Integer, Integer];
    let mut prototype = function(Some(Aggregate(16)), &parameters);
    assert_eq!(
        slots(prototype),
        [
            Slot::Gpr(Gpr::Rcx),
            Slot::Gpr(Gpr::Rdx),
            Slot::Xmm(Xmm(2)),
            Slot::Gpr(Gpr::R9),
            Slot::Stack(0x28),
        ]
    );
    // A method keeps `this` first, and returns even small structures this way,
    // as ID3D12DescriptorHeap::GetCPUDescriptorHandleForHeapStart does.
    prototype.callee = Callee::Method;
    prototype.result = Some(Aggregate(8));
    assert_eq!(prototype.returns(), Return::Hidden);
    assert_eq!(slots(prototype)[2], Slot::Xmm(Xmm(2)));

    let mut call = Outgoing::new(false);
    call.push(GuestPtr64::<u8>::new(0x7000))
        .push(GuestPtr64::<u64>::new(0x9000))
        .push(1.5f64)
        .push(3u32)
        .push(4u32);
    let entry = Entry(call);
    let mut arguments = Arguments::new(&entry, prototype.callee, prototype.result);
    assert_eq!(
        arguments.hidden_return::<u64>(),
        Some(GuestPtr64::new(0x9000))
    );
    assert_eq!(arguments.next(), Ok(GuestPtr64::<u8>::new(0x7000)));
    assert_eq!(arguments.next(), Ok(1.5f64));
    assert_eq!((arguments.next(), arguments.next()), (Ok(3u32), Ok(4u32)));

    // A free function takes the pointer first.
    let mut arguments = Arguments::new(&entry, Callee::Function, Some(Aggregate(12)));
    assert_eq!(
        arguments.hidden_return::<u8>(),
        Some(GuestPtr64::new(0x7000))
    );
    assert_eq!(arguments.next(), Ok(0x9000u64));
    let mut arguments = Arguments::new(&entry, Callee::Function, Some(Aggregate(8)));
    assert_eq!(arguments.hidden_return::<u8>(), None);
    assert_eq!(arguments.next(), Ok(0x7000u64));
}

#[test]
fn small_cpp_objects_return_through_the_hidden_pointer() {
    for result in [Object(4), NonTrivialCopy] {
        let prototype = function(Some(result), &[F64]);
        assert_eq!(prototype.returns(), Return::Hidden);
        assert_eq!(
            slots(prototype),
            [Slot::Gpr(Gpr::Rcx), Slot::Xmm(Xmm(1))],
            "{result:?}"
        );
    }
    let plain = function(Some(Aggregate(4)), &[F64]);
    assert_eq!(plain.returns(), Return::Rax);
    assert_eq!(slots(plain), [Slot::Xmm(Xmm(0))]);

    let mut call = Outgoing::new(false);
    call.push(GuestPtr64::<u32>::new(0x9000)).push(1.5f64);
    let entry = Entry(call);
    let mut arguments = Arguments::new(&entry, Callee::Function, Some(Object(4)));
    assert_eq!(
        arguments.hidden_return::<u32>(),
        Some(GuestPtr64::new(0x9000))
    );
    assert_eq!(arguments.next(), Ok(1.5f64));

    // As arguments, only a nontrivial copy constructor forces the address.
    assert!(!Object(4).by_reference());
    assert!(Object(12).by_reference());
    assert!(NonTrivialCopy.by_reference());
}

#[test]
fn calls_round_trip_through_registers_and_stack() {
    let mut call = Outgoing::new(false);
    call.push(-2i32)
        .push(2.5f32)
        .push(Handle64(u64::MAX))
        .push(-0.0f64)
        .push(Usize64(1 << 40))
        .push(0.25f32);
    call.push(-3i64);
    assert_eq!(call.gpr, [0xffff_fffe, 0, u64::MAX, 0]);
    assert_eq!(call.stack.len(), 3);
    assert_eq!(call.stack_bytes(), 0x40, "0x38 rounded to alignment");
    assert_eq!(Outgoing::new(false).stack_bytes(), HOME_SPACE);
    let entry = Entry(call);
    let mut arguments = Arguments::new(&entry, Callee::Function, None);
    assert_eq!(arguments.next(), Ok(-2i32));
    assert_eq!(arguments.next(), Ok(2.5f32));
    assert_eq!(arguments.next(), Ok(Handle64(u64::MAX)));
    assert_eq!(
        arguments.next::<f64>().map(f64::to_bits),
        Ok((-0.0f64).to_bits())
    );
    assert_eq!(arguments.next(), Ok(Usize64(1 << 40)));
    assert_eq!(arguments.next(), Ok(0.25f32));
    assert_eq!(arguments.next(), Ok(-3i64));
    assert_eq!(arguments.next::<u64>(), Err(Missing(0x40)));
}

#[test]
fn narrow_arguments_ignore_undefined_upper_bits() {
    let mut call = Outgoing::new(false);
    call.push(0xdead_beef_8000_4001u64)
        .push(0xdead_beef_0000_0007u64);
    call.gpr[2] = 0xffff_ffff_0403_0201;
    call.gpr[3] = 0x5000;
    let entry = Entry(call);
    let mut arguments = Arguments::new(&entry, Callee::Function, None);
    assert_eq!(arguments.next(), Ok(0x8000_4001u32 as i32));
    assert_eq!(arguments.next(), Ok(7u32));
    assert_eq!(arguments.aggregate(), Ok(ByValue::Value([1u8, 2, 3, 4])));
    assert_eq!(
        arguments.aggregate::<[u32; 4]>(),
        Ok(ByValue::Reference(GuestPtr64::new(0x5000)))
    );
}

#[test]
fn variadic_calls_duplicate_floats_for_the_integer_registers() {
    let parameters = [Integer, F64, F64, Integer, F64];
    let prototype = Prototype {
        variadic: true,
        ..function(Some(Integer), &parameters)
    };
    assert_eq!(
        slots(prototype),
        [
            Slot::Gpr(Gpr::Rcx),
            Slot::Both(Xmm(1), Gpr::Rdx),
            Slot::Both(Xmm(2), Gpr::R8),
            Slot::Gpr(Gpr::R9),
            Slot::Stack(0x28),
        ]
    );
    let mut call = Outgoing::new(true);
    call.push(0x1000u64)
        .push(1.0f64)
        .push(2.0f64)
        .push(3u32)
        .push(4.0f64);
    assert_eq!(call.gpr[1..3], call.xmm[1..3]);
    // Only the integer copy is guaranteed after the ellipsis.
    call.xmm[2] = 0;
    let entry = Entry(call);
    let mut arguments = Arguments::new(&entry, Callee::Function, prototype.result);
    assert_eq!(arguments.next(), Ok(0x1000u64));
    assert_eq!(arguments.next(), Ok(1.0f64));
    arguments.ellipsis();
    assert_eq!(arguments.next(), Ok(2.0f64));
    assert_eq!(arguments.next(), Ok(3u32));
    assert_eq!(arguments.next(), Ok(4.0f64));
}

#[test]
fn results_use_rax_or_xmm0() {
    assert_eq!(
        ReturnValue::scalar(0x8007_0057u32 as i32),
        ReturnValue::Rax(0x8007_0057),
        "an HRESULT stays 32 bits wide"
    );
    assert_eq!(
        ReturnValue::scalar(GuestPtr64::<u8>::new(1 << 40)),
        ReturnValue::Rax(1 << 40)
    );
    assert_eq!(ReturnValue::scalar(1.0f32), ReturnValue::Xmm0(0x3f80_0000));
    assert_eq!(
        ReturnValue::scalar(1.0f64),
        ReturnValue::Xmm0(0x3ff0_0000_0000_0000)
    );
    assert_eq!(
        ReturnValue::aggregate([1u16, 2]),
        Some(ReturnValue::Rax(0x0002_0001))
    );
    assert_eq!(ReturnValue::aggregate([0u32; 3]), None);
}

#[test]
fn nonvolatile_registers_match_the_documented_set() {
    let kept = [
        Gpr::Rbx,
        Gpr::Rbp,
        Gpr::Rdi,
        Gpr::Rsi,
        Gpr::R12,
        Gpr::R13,
        Gpr::R14,
        Gpr::R15,
    ];
    let lost = [
        Gpr::Rax,
        Gpr::Rcx,
        Gpr::Rdx,
        Gpr::R8,
        Gpr::R9,
        Gpr::R10,
        Gpr::R11,
    ];
    assert!(kept.iter().all(|&r| NONVOLATILE.has_gpr(r)));
    assert!(!lost.iter().any(|&r| NONVOLATILE.has_gpr(r)));
    assert_eq!(NONVOLATILE.gpr.count_ones(), 8);
    assert!((0..16).all(|n| NONVOLATILE.has_xmm(Xmm(n)) == (n >= 6)));
}

#[test]
fn direct_bodies_bind_every_position_in_order() {
    unsafe extern "C" fn sum(
        _: *const BodyContext,
        this: u64,
        output: u64,
        scale: u64,
        teb: u64,
        _: u64,
        _: u64,
        _: u64,
    ) -> BodyResult {
        BodyResult {
            value: this + output + f64::from_bits(scale) as u64 + teb,
            extra: 0,
        }
    }
    const PROTOTYPE: Prototype<'_> = Prototype {
        callee: Callee::Method,
        result: Some(Aggregate(8)),
        parameters: &[Integer, F64],
        variadic: false,
    };
    const BODY: DirectBody = DirectBody::bind(sum, &PROTOTYPE, false)
        .unwrap()
        .with(Input::Teb)
        .unwrap();
    assert_eq!(BODY.output, Return::Hidden);
    assert_eq!(
        BODY.inputs,
        [
            Some(Input::Argument(Slot::Gpr(Gpr::Rcx))),
            Some(Input::Argument(Slot::Gpr(Gpr::Rdx))),
            Some(Input::Argument(Slot::Xmm(Xmm(2)))),
            Some(Input::Teb),
            None,
            None,
            None,
        ]
    );
    // SAFETY: the body does not use its context.
    let result = unsafe { (BODY.call)(core::ptr::null(), 100, 20, 3f64.to_bits(), 4, 0, 0, 0) };
    assert_eq!(result.value, 127);

    let seven = function(None, &[Integer; 7]);
    let full = DirectBody::bind(sum, &seven, true).unwrap();
    assert_eq!(full.inputs[6], Some(Input::Argument(Slot::Stack(0x38))));
    assert!(full.with(Input::Const(1)).is_none());
    assert!(DirectBody::bind(sum, &function(None, &[Integer; 8]), true).is_none());
    assert!(DirectBody::bind(sum, &function(Some(Vector), &[]), true).is_none());
    let variadic = Prototype {
        variadic: true,
        ..seven
    };
    assert!(DirectBody::bind(sum, &variadic, true).is_none());
}
