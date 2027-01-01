//! What admission grants and refuses, on loops whose accesses are known.
use super::{
    Leased64,
    admission::{Entry64, Slice64},
    leased,
};
use crate::translate::front::amd64::{Instruction, decode};
use crate::translate::opt::ir::Op;
use std::ops::Range;

const CODE: u64 = 0x1_4000_0000;
const DATA: u64 = 0x2_0000_0000;
const WINDOW: Range<u64> = DATA..DATA + 0x10_0000;
const RSP: u64 = DATA + 0x8000;

/// The form of a loop. Its last byte, a branch displacement, goes back.
fn form(code: &[u8]) -> Option<Leased64> {
    let mut code = code.to_vec();
    let end = code.len() - 1;
    code[end] = (code.len() as u8).wrapping_neg();
    let mut insns: Vec<Instruction> = Vec::new();
    let mut at = 0;
    while at < code.len() {
        insns.push(decode(&code[at..], CODE + at as u64));
        at += insns.last().unwrap().len();
    }
    leased(&insns, 64)
}

fn admit(form: &Leased64, set: &[(usize, u64)]) -> Option<Slice64> {
    admit_in(form, set, WINDOW, 1 << 20)
}

fn admit_in(
    form: &Leased64,
    set: &[(usize, u64)],
    window: Range<u64>,
    fuel: u64,
) -> Option<Slice64> {
    let mut regs = [0; 16];
    regs[4] = RSP;
    regs[5] = RSP + 64;
    for &(r, value) in set {
        regs[r] = value;
    }
    let entry = Entry64 {
        regs: &regs,
        fs_base: 0,
        gs_base: 0,
        window,
        // Each quadword of memory holds a pointer to its successor.
        read: &|at, _| Some(at + 8),
    };
    form.admission.admit(&entry, fuel, u64::MAX)
}

/// Loads and stores in the loop itself.
fn accesses(form: &Leased64) -> usize {
    let blocks = &form.func.blocks[1..];
    let ops = blocks.iter().flat_map(|b| &b.insts);
    ops.filter(|(_, op)| matches!(op, Op::Load { .. } | Op::Store { .. }))
        .count()
}

/// mov eax, [rsi + rcx * 4]; `step`; cmp rcx, rbx; jb
fn indexed(step: &[u8]) -> Leased64 {
    let load = &[0x8b, 0x04, 0x8e];
    form(&[load, step, &[0x48, 0x39, 0xd9, 0x72, 0]].concat()).unwrap()
}

// spec: A64-MEM-14
#[test]
fn a_slice_holds_exactly_the_bytes_of_its_iterations() {
    // inc rcx
    let up = indexed(&[0x48, 0xff, 0xc1]);
    let slice = admit(&up, &[(6, DATA), (1, 3), (3, 10)]).unwrap();
    assert_eq!((slice.trips, slice.fuel), (7, 28));
    assert_eq!(slice.grants, [(DATA + 12..DATA + 40, false)]);
    // The fuel ends a slice before the loop does.
    let slice = admit_in(&up, &[(6, DATA), (1, 3), (3, 10)], WINDOW, 11).unwrap();
    assert_eq!((slice.trips, slice.fuel), (2, 8));
    assert_eq!(slice.grants, [(DATA + 12..DATA + 20, false)]);
    assert!(admit_in(&up, &[(6, DATA), (3, 10)], WINDOW, 3).is_none());

    // mov [rdi], eax; sub rdi, 4; dec ecx; jnz
    let down = form(&[0x89, 0x07, 0x48, 0x83, 0xef, 4, 0xff, 0xc9, 0x75, 0]).unwrap();
    let slice = admit(&down, &[(7, DATA + 0x100), (1, 5)]).unwrap();
    assert_eq!(slice.trips, 5);
    assert_eq!(slice.grants, [(DATA + 0xf0..DATA + 0x104, true)]);
    // A dword counter ignores the upper half of its register.
    let slice = admit(&down, &[(7, DATA + 0x100), (1, 5 | 7 << 32)]).unwrap();
    assert_eq!(slice.trips, 5);
}

// spec: A64-MEM-14
#[test]
fn repeated_operands_in_a_table_address_share_their_linear_form() {
    let mut code = vec![0x48, 0x89, 0xd8]; // mov rax,rbx
    code.extend([0x48, 0x01, 0xc0].repeat(32)); // add rax,rax
    code.extend([0x8b, 0x14, 0x06, 0xff, 0xc9, 0x75, 0]); // mov edx,[rsi+rax]; dec ecx; jne
    let form = form(&code).unwrap();
    let slice = admit(&form, &[(1, 8), (3, 1), (6, DATA - (1 << 32))]).unwrap();
    assert_eq!(slice.grants, [(DATA..DATA + 4, false)]);
}

// spec: A64-MEM-14
#[test]
fn a_slice_ends_where_the_view_or_the_arithmetic_does() {
    let up = indexed(&[0x48, 0xff, 0xc1]);
    let end = WINDOW.end;
    let slice = admit(&up, &[(6, end - 10), (3, 100)]).unwrap();
    assert_eq!(slice.trips, 2);
    assert!(admit(&up, &[(6, end - 3), (3, 100)]).is_none());
    assert!(admit(&up, &[(6, DATA - 4), (3, 100)]).is_none());
    // The sum may wrap at 64 bits, as the guest's does, but a stream may not.
    let slice = admit(&up, &[(6, DATA), (1, u64::MAX - 1), (3, u64::MAX)]);
    assert!(slice.is_none());
    let slice = admit(&up, &[(6, DATA + 64), (1, u64::MAX - 3), (3, u64::MAX)]).unwrap();
    assert_eq!(slice.grants, [(DATA + 48..DATA + 60, false)]);
    let all = 0..u64::MAX;
    let slice = admit_in(&up, &[(6, u64::MAX - 9), (3, 100)], all, 1 << 20).unwrap();
    assert_eq!(slice.trips, 2);

    // A dword index is linear until it wraps: inc ecx
    let narrow = indexed(&[0xff, 0xc1]);
    let near = [(6, DATA), (1, u64::from(u32::MAX) - 1), (3, u64::MAX)];
    let huge = DATA..DATA + (8 << 32);
    let slice = admit_in(&narrow, &near, huge.clone(), 1 << 20).unwrap();
    assert_eq!(slice.trips, 2);
    // The first iteration would read the upper half of RCX.
    let dirty = [(6, DATA), (1, 1 << 32), (3, u64::MAX)];
    assert!(admit_in(&narrow, &dirty, huge, 1 << 20).is_none());

    // movsxd rdx, ecx; mov eax, [rsi + rdx * 4]; dec ecx; jns
    let signed = &[0x48, 0x63, 0xd1, 0x8b, 0x04, 0x96, 0xff, 0xc9, 0x79, 0];
    let signed = form(signed).unwrap();
    let slice = admit(&signed, &[(6, DATA + 64), (1, 3)]).unwrap();
    assert_eq!(slice.trips, 4);
    assert_eq!(slice.grants, [(DATA + 64..DATA + 80, false)]);
    let slice = admit(&signed, &[(6, DATA + 64), (1, u64::from(u32::MAX))]).unwrap();
    assert_eq!(slice.grants, [(DATA + 60..DATA + 64, false)]);
}

// spec: A64-OPT-3
#[test]
fn frame_bytes_of_any_width_leave_the_loop() {
    // mov [rsp + 32], rax; mov [rsp + 36], ecx; mov rdx, [rsp + 32];
    // dec ecx; jnz
    let overlap = form(&[
        0x48, 0x89, 0x44, 0x24, 32, 0x89, 0x4c, 0x24, 36, 0x48, 0x8b, 0x54, 0x24, 32, 0xff, 0xc9,
        0x75, 0,
    ])
    .unwrap();
    assert_eq!(accesses(&overlap), 0);
    let slice = admit(&overlap, &[(1, 9)]).unwrap();
    assert_eq!(slice.trips, 9);
    let frame = RSP + 32..RSP + 40;
    assert!(
        slice
            .grants
            .iter()
            .all(|(g, _)| frame.contains(&g.start) && g.end <= frame.end)
    );
    assert!(slice.grants.iter().any(|&(_, write)| write));
    // push rax; pop rdx; dec ecx; jnz
    let push = form(&[0x50, 0x5a, 0xff, 0xc9, 0x75, 0]).unwrap();
    assert_eq!(accesses(&push), 0);
    // RSP returns, so nothing recovers it.
    assert_ne!(push.func.kept >> 4 & 1, 0);

    // mov eax, [rbp - 32]; add [rsp + 32], eax; dec ecx; jnz
    let both = form(&[0x8b, 0x45, 0xe0, 0x01, 0x44, 0x24, 32, 0xff, 0xc9, 0x75, 0]).unwrap();
    assert_eq!(accesses(&both), 0);
    assert!(admit(&both, &[(1, 9)]).is_some());
    assert!(admit(&both, &[(1, 9), (5, RSP + 72)]).is_none());
}

// spec: A64-OPT-3
#[test]
fn a_store_that_may_reach_held_bytes_is_refused() {
    // add [rsp + 8], eax; mov [rdi + rcx * 4], eax; dec rcx; jnz
    let frame = form(&[
        0x01, 0x44, 0x24, 8, 0x89, 0x04, 0x8f, 0x48, 0xff, 0xc9, 0x75, 0,
    ])
    .unwrap();
    assert_eq!(accesses(&frame), 1);
    // The stores end at rdi + 4 + 4 * 8.
    let at = |rdi| admit(&frame, &[(1, 8), (7, rdi)]);
    assert!(at(RSP + 8).is_some());
    assert!(at(RSP + 7).is_none());
    assert!(at(RSP + 8 - 36).is_some());
    assert!(at(RSP + 8 - 35).is_none());

    // mov eax, [rdx + 16]; mov [rdi + rcx * 4], eax; dec rcx; jnz
    let invariant = form(&[0x8b, 0x42, 16, 0x89, 0x04, 0x8f, 0x48, 0xff, 0xc9, 0x75, 0]).unwrap();
    assert_eq!(accesses(&invariant), 1);
    let at = |rdi| admit(&invariant, &[(1, 8), (2, DATA + 0x100), (7, rdi)]);
    assert!(at(DATA + 0x114 - 4).is_some());
    assert!(at(DATA + 0x113 - 4).is_none());
    assert!(at(DATA + 0x110 - 36).is_some());
    assert!(at(DATA + 0x111 - 36).is_none());

    // mov eax, [rdx]; add eax, 1; mov [rdx], eax: the store always does.
    let updated = form(&[0x8b, 0x02, 0x83, 0xc0, 1, 0x89, 0x02, 0xff, 0xc9, 0x75, 0]).unwrap();
    assert_eq!(accesses(&updated), 2);
    assert!(admit(&updated, &[(1, 8), (2, DATA)]).is_some());
}

// spec: A64-OPT-3
#[test]
fn a_store_may_lie_between_two_held_cells() {
    // add [rsp + 8], eax; add [rsp + 24], eax; mov [rdi + rcx * 4], eax;
    // dec rcx; jnz
    let frame = form(&[
        0x01, 0x44, 0x24, 8, 0x01, 0x44, 0x24, 24, 0x89, 0x04, 0x8f, 0x48, 0xff, 0xc9, 0x75, 0,
    ])
    .unwrap();
    assert_eq!(accesses(&frame), 1);
    // Two stores cover eight bytes from rdi + 4.
    let at = |start: u64| admit(&frame, &[(1, 2), (7, start - 4)]);
    for (start, admitted) in [
        (RSP, true),
        (RSP + 1, false),
        (RSP + 11, false),
        (RSP + 12, true),
        (RSP + 16, true),
        (RSP + 17, false),
        (RSP + 27, false),
        (RSP + 28, true),
    ] {
        assert_eq!(at(start).is_some(), admitted, "{:x}", start - RSP);
    }

    // mov eax, [rsp + 8]; mov [rsp + 16], eax; mov [rdi + rcx * 4], eax;
    // dec rcx; jnz: only the second cell is written, and the load of the
    // first must not see the store either.
    let once = form(&[
        0x8b, 0x44, 0x24, 8, 0x89, 0x44, 0x24, 16, 0x89, 0x04, 0x8f, 0x48, 0xff, 0xc9, 0x75, 0,
    ])
    .unwrap();
    let at = |start: u64| admit(&once, &[(1, 1), (7, start - 4)]).is_some();
    for (start, admitted) in [(4, true), (5, false), (11, false), (12, true), (13, false)] {
        assert_eq!(at(RSP + start), admitted, "{start}");
    }
}

// spec: A64-OPT-3
#[test]
fn a_pointer_may_come_from_the_frame_but_not_from_the_loop() {
    // mov rax, [rsp + 24]; mov edx, [rax + rcx * 4]; dec rcx; jnz
    let slot = form(&[
        0x48, 0x8b, 0x44, 0x24, 24, 0x8b, 0x14, 0x88, 0x48, 0xff, 0xc9, 0x75, 0,
    ])
    .unwrap();
    let slice = admit(&slot, &[(1, 4)]).unwrap();
    // The slot holds its successor's address.
    let array = RSP + 32;
    assert_eq!(accesses(&slot), 1);
    assert!(slice.grants.contains(&(RSP + 24..RSP + 32, false)));
    assert!(slice.grants.contains(&(array + 4..array + 20, false)));
    // mov rax, [rax]; dec rcx; jnz
    assert!(form(&[0x48, 0x8b, 0x00, 0x48, 0xff, 0xc9, 0x75, 0]).is_none());
}

// spec: A64-OPT-3, A64-MEM-7
#[test]
fn an_access_past_the_last_signed_offset_stays_in_memory() {
    const LAST: [u8; 4] = 0x7fff_fffcu32.to_le_bytes();
    const END: u64 = RSP + 0x8000_0000;
    let huge = DATA..END + 0x1000;
    let looped = |body: &[&[u8]]| form(&[&body.concat()[..], &[0xff, 0xc9, 0x75, 0]].concat());
    let admit = |form: &Leased64| admit_in(form, &[(1, 9)], huge.clone(), 1 << 20);

    // mov [rsp + 0x7ffffffc], eax
    let store = looped(&[&[0x89, 0x84, 0x24], &LAST]).unwrap();
    assert_eq!(accesses(&store), 1);
    let slice = admit(&store).unwrap();
    assert_eq!(slice.grants, [(END - 4..END, true)]);

    // add edx, [rsp + 0x7ffffffc]
    let load = looped(&[&[0x03, 0x94, 0x24], &LAST]).unwrap();
    let slice = admit(&load).unwrap();
    assert_eq!(slice.grants, [(END - 4..END, false)]);

    // A byte earlier, every byte has an offset: mov [rsp + 0x7ffffffb], eax
    let whole = looped(&[&[0x89, 0x84, 0x24, 0xfb], &LAST[1..]]).unwrap();
    assert_eq!(accesses(&whole), 0);
    let slice = admit(&whole).unwrap();
    assert!(slice.grants.contains(&(END - 5..END - 1, true)));

    // Accesses that share its bytes stay in memory as well, or the load
    // would miss the store: mov [rsp + 0x7ffffffc], ax;
    // add edx, [rsp + 0x7ffffffc]
    let mixed = looped(&[&[0x66, 0x89, 0x84, 0x24], &LAST, &[0x03, 0x94, 0x24], &LAST]);
    let mixed = mixed.unwrap();
    assert_eq!(accesses(&mixed), 2);
    assert!(admit(&mixed).is_some());
}

// spec: A64-OPT-3
#[test]
fn cells_far_apart_are_not_one_frame() {
    // add [rsp + n], eax for each n; dec ecx; jnz
    let frame = |offsets: [i32; 3]| {
        let mut insns: Vec<Instruction> = Vec::new();
        let mut at = CODE;
        let mut push = |bytes: &[u8]| {
            insns.push(decode(bytes, at));
            at += bytes.len() as u64;
        };
        for n in offsets {
            push(&[&[0x01, 0x84, 0x24][..], &n.to_le_bytes()].concat());
        }
        push(&[0xff, 0xc9]);
        push(&[0x75, (3 * 7 + 4u8).wrapping_neg()]);
        super::guarded(&insns, 64)
    };
    assert!(frame([8, 16, 24]).is_some());
    // The distance of these cells has no signed dword.
    assert!(frame([i32::MIN, 8, 0x7fff_fff0]).is_none());
}

// spec: A64-AMD64-2, A64-OPT-3
#[test]
fn a_byte_index_covers_the_whole_table_and_only_the_table() {
    // movzx eax,byte [rsi+rcx-1]; mov edx,[rbx+rax*4-8]; dec rcx; jne
    let code = [
        0x0f, 0xb6, 0x44, 0x0e, 0xff, 0x8b, 0x54, 0x83, 0xf8, 0x48, 0xff, 0xc9, 0x75, 0,
    ];
    let table = form(&code).unwrap();
    let at = |start| admit(&table, &[(6, DATA), (1, 731), (3, start + 8)]);
    let last = WINDOW.end - 1024;
    let slice = at(last).unwrap();
    assert_eq!(slice.trips, 731);
    assert_eq!(
        slice.grants,
        [(DATA..DATA + 731, false), (last..WINDOW.end, false)]
    );
    assert!(at(last + 1).is_none());
    assert!(at(DATA - 1).is_none());
    let wrapping = [(6, DATA), (1, 731), (3, u64::MAX - 511 + 8)];
    assert!(admit_in(&table, &wrapping, 0..u64::MAX, 1 << 20).is_none());

    // A word index and a 32-bit address sum do not have that range.
    let mut word = code;
    word[1] = 0xb7;
    assert!(form(&word).is_none());
    assert!(form(&[&code[..5], &[0x67], &code[5..]].concat()).is_none());

    // A delayed stack write may touch neither end of the table.
    let slot = form(&[&code[..9], &[0x01, 0x54, 0x24, 8], &code[9..]].concat()).unwrap();
    let at = |start| admit(&slot, &[(6, DATA), (1, 731), (3, start + 8)]);
    assert!(at(RSP + 8 - 1024).is_some());
    assert!(at(RSP + 9 - 1024).is_none());
    assert!(at(RSP + 11).is_none());
    assert!(at(RSP + 12).is_some());
}
