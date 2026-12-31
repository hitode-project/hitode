//! MS x64 ↔ System V AMD64 calls. Read all sources from the incoming
//! state before writing destinations (register moves can form cycles). Both
//! ABIs return integer scalars in RAX and floating scalars in XMM0.

mod bridge;
pub use bridge::Call;
mod host;
pub use crate::libc::EAI_NONAME;
pub use crate::pthread::Rwlock;
pub use host::{Host, file_name, gethostname, host_not_found, stpcpy, wcstoumbs};
mod printf;
pub use printf::{asprintf, snprintf, string};

/// An asynchronous dispatcher interrupting Unix code must leave these bytes
/// immediately below the interrupted RSP intact. A synchronous call may use them.
pub const RED_ZONE: u64 = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    ToUnix,
    ToWindows,
}

/// System V class after merging fields within one eightbyte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Eightbyte {
    NoClass,
    Integer,
    Sse,
}

/// One entry per argument, after C variadic promotions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class<'a> {
    Integer,
    Sse,
    /// Supply the merged classes in address order, including padding.
    /// An empty slice denotes a MEMORY argument (e.g. unaligned fields).
    Aggregate {
        size: u32,
        alignment: u8,
        eightbytes: &'a [Eightbyte],
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Location {
    /// A NO_CLASS eightbyte keeps its position but needs no transfer.
    Padding,
    Rax,
    Rdi,
    Rsi,
    Rcx,
    Rdx,
    R8,
    R9,
    Xmm(u8),
    /// Byte offset from the corresponding ABI's entry RSP (return address at 0).
    Stack(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Passing {
    /// One register or the start of a contiguous stack argument.
    Direct(Location),
    Split([Location; 2]),
    /// Read the incoming Windows pointer, or write the address of the
    /// outgoing aligned copy into the Windows argument slot.
    Indirect {
        pointer: Location,
        copy: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Argument {
    pub size: u32,
    pub from: Passing,
    pub to: Passing,
    /// Windows variadic calls mirror floating-point bits in the positional GPR.
    pub mirror: Option<Location>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThreadBases {
    pub gs_teb: u64,
    pub fs_tls: u64,
}

#[derive(Debug)]
pub struct Plan {
    pub arguments: Vec<Argument>,
    pub callee_rsp: u64,
    /// Lowest address the caller must make available, including the red zone.
    pub stack_limit: u64,
    /// Save before any argument moves, restore on return. Addresses are absolute.
    pub saves: Vec<(Location, u64)>,
    pub al: Option<u8>,
    /// Both bases remain installed through the call and its callbacks.
    pub bases: ThreadBases,
    result: Option<AggregateReturn>,
}

#[derive(Clone, Copy, Default)]
struct SysV {
    integer: usize,
    vector: u8,
    stack: u64,
}

impl SysV {
    fn register(&mut self, part: Eightbyte) -> Option<Location> {
        use Location::*;
        const GPRS: [Location; 6] = [Rdi, Rsi, Rdx, Rcx, R8, R9];
        match part {
            Eightbyte::NoClass => Some(Padding),
            Eightbyte::Integer => {
                let reg = *GPRS.get(self.integer)?;
                self.integer += 1;
                Some(reg)
            }
            Eightbyte::Sse if self.vector < 8 => {
                let reg = Xmm(self.vector);
                self.vector += 1;
                Some(reg)
            }
            Eightbyte::Sse => None,
        }
    }

    fn assign(&mut self, parts: &[Eightbyte], size: u32, alignment: u8) -> Option<Passing> {
        let slots = size.div_ceil(8);
        if size == 0
            || !alignment.is_power_of_two()
            || alignment > 16
            || (!parts.is_empty() && parts.len() != slots as usize)
        {
            return None;
        }
        // Reserve both banks together. If either is short, the entire
        // aggregate goes on the stack and later arguments keep the registers.
        let mut trial = *self;
        let registers = match parts {
            [only] => trial.register(*only).map(Passing::Direct),
            [low, high] => trial
                .register(*low)
                .zip(trial.register(*high))
                .map(|(a, b)| Passing::Split([a, b])),
            _ => None,
        };
        if let Some(value) = registers {
            *self = trial;
            return Some(value);
        }
        let start = self
            .stack
            .checked_next_multiple_of(u64::from(alignment.max(8)))?;
        self.stack = start.checked_add(u64::from(slots) * 8)?;
        Some(Passing::Direct(Location::Stack(8 + start)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReturnPlace {
    Registers([Location; 2]),
    Hidden(Location),
}

#[derive(Debug)]
struct AggregateReturn {
    size: usize,
    caller: ReturnPlace,
    callee: ReturnPlace,
    scratch: Option<u64>,
}

fn aggregate_return(
    direction: Direction,
    size: u32,
    alignment: u8,
    parts: &[Eightbyte],
    top: &mut u64,
) -> Option<AggregateReturn> {
    use Location::*;
    use ReturnPlace::*;
    if size == 0
        || !alignment.is_power_of_two()
        || alignment > 16
        || (!parts.is_empty() && parts.len() != size.div_ceil(8) as usize)
    {
        return None;
    }
    let windows = if matches!(size, 1 | 2 | 4 | 8) {
        Registers([Rax, Padding])
    } else {
        Hidden(Rcx)
    };
    let unix = if size > 16 || parts.is_empty() {
        Hidden(Rdi)
    } else {
        let mut regs = [Padding; 2];
        let mut integers = [Rax, Rdx].into_iter();
        let mut vectors = [Xmm(0), Xmm(1)].into_iter();
        for (reg, class) in regs.iter_mut().zip(parts) {
            *reg = match class {
                Eightbyte::Integer => integers.next()?,
                Eightbyte::Sse => vectors.next()?,
                Eightbyte::NoClass => Padding,
            };
        }
        Registers(regs)
    };
    let (caller, callee) = match direction {
        Direction::ToUnix => (windows, unix),
        Direction::ToWindows => (unix, windows),
    };
    // When both ABIs use memory, pass the caller's destination through.
    let scratch = if matches!((caller, callee), (Registers(_), Hidden(_))) {
        *top = top.checked_sub(u64::from(size))? & !15;
        Some(*top)
    } else {
        None
    };
    Some(AggregateReturn {
        size: size as usize,
        caller,
        callee,
        scratch,
    })
}

/// Plan a call at a bridge entry, with its caller's return address at `rsp`.
/// Returns None for an invalid aggregate layout or insufficient stack space.
pub fn plan(
    direction: Direction,
    signature: &[Class<'_>],
    variadic: bool,
    rsp: u64,
    bases: ThreadBases,
) -> Option<Plan> {
    plan_with_result(direction, signature, variadic, rsp, bases, Class::Integer)
}

fn plan_with_result(
    direction: Direction,
    signature: &[Class<'_>],
    variadic: bool,
    rsp: u64,
    bases: ThreadBases,
    result: Class<'_>,
) -> Option<Plan> {
    use Location::*;
    const MS: [Location; 4] = [Rcx, Rdx, R8, R9];
    let mut sysv = SysV::default();
    let mut top = rsp & !15;
    let mut first_ms = 0;
    let result = if let Class::Aggregate {
        size,
        alignment,
        eightbytes,
    } = result
    {
        let result = aggregate_return(direction, size, alignment, eightbytes, &mut top)?;
        for place in [result.caller, result.callee] {
            match place {
                ReturnPlace::Hidden(Rdi) => sysv.integer = 1,
                ReturnPlace::Hidden(Rcx) => first_ms = 1,
                _ => {}
            }
        }
        Some(result)
    } else {
        None
    };
    let mut arguments = Vec::with_capacity(signature.len());
    for (index, &class) in signature.iter().enumerate() {
        let (size, alignment, parts) = match class {
            Class::Integer => (8, 8, &[Eightbyte::Integer][..]),
            Class::Sse => (8, 8, &[Eightbyte::Sse][..]),
            Class::Aggregate {
                size,
                alignment,
                eightbytes,
            } => (size, alignment, eightbytes),
        };
        let unix = sysv.assign(parts, size, alignment)?;
        let index = index + first_ms;
        let slot = MS
            .get(index)
            .copied()
            .unwrap_or(Stack(8 + index as u64 * 8));
        let windows = if class == Class::Sse && index < MS.len() {
            Passing::Direct(Xmm(index as u8))
        } else if matches!(size, 1 | 2 | 4 | 8) {
            Passing::Direct(slot)
        } else {
            let copy = if direction == Direction::ToWindows {
                top = top.checked_sub(u64::from(size))? & !15;
                Some(top)
            } else {
                None
            };
            Passing::Indirect {
                pointer: slot,
                copy,
            }
        };
        let (from, to) = match direction {
            Direction::ToUnix => (windows, unix),
            Direction::ToWindows => (unix, windows),
        };
        let mirror = (variadic
            && direction == Direction::ToWindows
            && matches!(to, Passing::Direct(Xmm(_))))
        .then_some(slot);
        arguments.push(Argument {
            size,
            from,
            to,
            mirror,
        });
    }
    let mut saves = Vec::new();
    let (outgoing, red_zone, al) = match direction {
        Direction::ToUnix => {
            // These Windows nonvolatiles are caller-saved on Unix.
            top = top.checked_sub(16 + 10 * 16)?;
            saves.push((Rdi, top));
            saves.push((Rsi, top + 8));
            for i in 0..10 {
                saves.push((Xmm(6 + i), top + 16 + u64::from(i) * 16));
            }
            (sysv.stack, RED_ZONE, variadic.then_some(sysv.vector))
        }
        // Windows requires four home slots even for a call with no arguments.
        Direction::ToWindows => ((signature.len() + first_ms).max(4) as u64 * 8, 0, None),
    };
    let callee_rsp = (top.checked_sub(outgoing)? & !15).checked_sub(8)?;
    Some(Plan {
        arguments,
        result,
        callee_rsp,
        stack_limit: callee_rsp.checked_sub(red_zone)?,
        saves,
        al,
        bases,
    })
}

#[cfg(test)]
mod tests {
    use super::{Class::*, Direction::*, Location::*, Passing::*, *};

    const BASES: ThreadBases = ThreadBases {
        gs_teb: 0x7fff_0000,
        fs_tls: 0x5_0000_4000,
    };
    const RSP: u64 = 0x2_0000_1008;

    // spec: WINE-SYS-9
    #[test]
    fn hidden_return_pointers_shift_only_their_own_abi() {
        let pair = Aggregate {
            size: 16,
            alignment: 8,
            eightbytes: &[Eightbyte::Sse, Eightbyte::Integer],
        };
        let sig = [Integer; 4];
        let out = plan_with_result(ToUnix, &sig, false, RSP, BASES, pair).unwrap();
        assert_eq!(out.arguments[0].from, Direct(Rdx));
        assert_eq!(out.arguments[0].to, Direct(Rdi));
        assert_eq!(out.arguments[3].from, Direct(Stack(40)));
        assert_eq!(
            out.result.unwrap().callee,
            ReturnPlace::Registers([Xmm(0), Rax])
        );
        let large = Aggregate {
            size: 24,
            alignment: 8,
            eightbytes: &[],
        };
        let back = plan_with_result(ToWindows, &sig, false, RSP, BASES, large).unwrap();
        assert_eq!(back.arguments[0].from, Direct(Rsi));
        assert_eq!(back.arguments[0].to, Direct(Rdx));
        assert_eq!(back.arguments[3].to, Direct(Stack(40)));
        assert!(back.callee_rsp + 48 <= RSP);
    }

    // spec: WINE-SYS-9
    #[test]
    fn positions_and_independent_register_banks_round_trip() {
        let signature = [
            Sse, Integer, Sse, Integer, Integer, Integer, Integer, Integer, Integer,
        ];
        let unix = plan(ToUnix, &signature, true, RSP, BASES).unwrap();
        let windows = plan(ToWindows, &signature, true, RSP, BASES).unwrap();
        let ms = [
            Xmm(0),
            Rdx,
            Xmm(2),
            R9,
            Stack(40),
            Stack(48),
            Stack(56),
            Stack(64),
            Stack(72),
        ];
        let sysv = [Xmm(0), Rdi, Xmm(1), Rsi, Rdx, Rcx, R8, R9, Stack(8)];
        for (i, (&win, &sys)) in ms.iter().zip(&sysv).enumerate() {
            assert_eq!(
                (unix.arguments[i].from, unix.arguments[i].to),
                (Direct(win), Direct(sys))
            );
            assert_eq!(
                (windows.arguments[i].from, windows.arguments[i].to),
                (Direct(sys), Direct(win))
            );
            assert_eq!(unix.arguments[i].mirror, None);
            assert_eq!(
                windows.arguments[i].mirror,
                match i {
                    0 => Some(Rcx),
                    2 => Some(R8),
                    _ => None,
                }
            );
        }
        assert_eq!(unix.al, Some(2));
        assert_eq!(windows.al, None);
        assert!(windows.saves.is_empty());
        assert!(windows.callee_rsp + 80 <= RSP);
        for call in [unix, windows] {
            assert_eq!(call.bases, BASES);
            assert_eq!((call.callee_rsp + 8) % 16, 0);
        }
    }

    // spec: WINE-SYS-9
    #[test]
    fn spills_keep_source_order_and_do_not_overlap_saved_registers() {
        let mut args = vec![Sse; 9];
        args.extend([Integer; 7]);
        args.push(Sse);
        let call = plan(ToUnix, &args, true, RSP, BASES).unwrap();
        assert_eq!(call.arguments[7].to, Direct(Xmm(7)));
        assert_eq!(call.arguments[8].to, Direct(Stack(8)));
        assert_eq!(call.arguments[9].to, Direct(Rdi));
        assert_eq!(call.arguments[15].to, Direct(Stack(16)));
        assert_eq!(call.arguments[16].to, Direct(Stack(24)));
        assert_eq!(call.al, Some(8));
        assert_eq!(call.stack_limit + 128, call.callee_rsp);
        assert_eq!(call.saves.len(), 12);
        let start = call.saves[0].1;
        assert!(call.callee_rsp + 32 <= start);
        assert_eq!(call.saves[..2], [(Rdi, start), (Rsi, start + 8)]);
        for i in 0..10 {
            assert_eq!(
                call.saves[i + 2],
                (Xmm(i as u8 + 6), start + 16 * (i as u64 + 1))
            );
        }
        assert!(start + 176 <= RSP);
    }

    // spec: WINE-SYS-9
    #[test]
    fn fixed_calls_and_empty_variadics() {
        let windows = plan(ToWindows, &[Sse], false, RSP, BASES).unwrap();
        assert_eq!(windows.arguments[0].mirror, None);
        assert_eq!(windows.stack_limit, windows.callee_rsp);
        assert!(windows.callee_rsp + 40 <= RSP);
        assert_eq!(plan(ToUnix, &[Sse], false, RSP, BASES).unwrap().al, None);
        assert_eq!(plan(ToUnix, &[], true, RSP, BASES).unwrap().al, Some(0));
        assert!(plan(ToUnix, &[], false, 256, BASES).is_none());
        assert!(plan(ToWindows, &[], false, 32, BASES).is_none());
    }

    const MIXED: Class<'static> = Aggregate {
        size: 16,
        alignment: 8,
        eightbytes: &[Eightbyte::Sse, Eightbyte::Integer],
    };

    // spec: WINE-SYS-9
    #[test]
    fn windows_indirect_aggregate_splits_and_reassembles_as_one_argument() {
        let signature = [MIXED, Sse, Integer, Integer, MIXED];
        let unix = plan(ToUnix, &signature, true, RSP, BASES).unwrap();
        assert_eq!(
            unix.arguments[0].from,
            Indirect {
                pointer: Rcx,
                copy: None
            }
        );
        assert_eq!(unix.arguments[0].to, Split([Xmm(0), Rdi]));
        assert_eq!(unix.arguments[1].from, Direct(Xmm(1)));
        assert_eq!(unix.arguments[1].to, Direct(Xmm(1)));
        assert_eq!(unix.arguments[2].to, Direct(Rsi));
        assert_eq!(
            unix.arguments[4].from,
            Indirect {
                pointer: Stack(40),
                copy: None
            }
        );
        assert_eq!(unix.arguments[4].to, Split([Xmm(2), Rcx]));
        assert_eq!(unix.al, Some(3));

        let win = plan(ToWindows, &signature, true, RSP, BASES).unwrap();
        assert_eq!(win.arguments[0].from, Split([Xmm(0), Rdi]));
        assert_eq!(win.arguments[0].mirror, None);
        assert_eq!(win.arguments[1].mirror, Some(Rdx));
        let first = (RSP & !15) - 16;
        assert_eq!(
            win.arguments[0].to,
            Indirect {
                pointer: Rcx,
                copy: Some(first)
            }
        );
        assert_eq!(
            win.arguments[4].to,
            Indirect {
                pointer: Stack(40),
                copy: Some(first - 16)
            }
        );
        assert!(win.callee_rsp + 48 <= first - 16);
    }

    // spec: WINE-SYS-9
    #[test]
    fn aggregate_padding_keeps_its_position_without_using_registers() {
        let padded = Aggregate {
            size: 16,
            alignment: 16,
            eightbytes: &[Eightbyte::Sse, Eightbyte::NoClass],
        };
        let signature = [padded, Sse, Integer];
        let unix = plan(ToUnix, &signature, true, RSP, BASES).unwrap();
        assert_eq!(unix.arguments[0].to, Split([Xmm(0), Padding]));
        assert_eq!(unix.arguments[1].to, Direct(Xmm(1)));
        assert_eq!(unix.arguments[2].to, Direct(Rdi));
        assert_eq!(unix.al, Some(2));
        let windows = plan(ToWindows, &signature, true, RSP, BASES).unwrap();
        assert_eq!(windows.arguments[0].from, Split([Xmm(0), Padding]));
        assert_eq!(windows.arguments[1].from, Direct(Xmm(1)));
        assert_eq!(windows.arguments[2].from, Direct(Rdi));
    }

    // spec: WINE-SYS-9
    #[test]
    fn aggregate_spill_preserves_both_register_banks_and_stack_alignment() {
        let mut signature = vec![Integer; 7];
        signature.extend([
            Aggregate {
                size: 16,
                alignment: 16,
                eightbytes: &[Eightbyte::Sse, Eightbyte::Integer],
            },
            Sse,
            Integer,
        ]);
        let unix = plan(ToUnix, &signature, true, RSP, BASES).unwrap();
        assert_eq!(unix.arguments[6].to, Direct(Stack(8)));
        assert_eq!(unix.arguments[7].to, Direct(Stack(24)));
        assert_eq!(unix.arguments[8].to, Direct(Xmm(0)));
        assert_eq!(unix.arguments[9].to, Direct(Stack(40)));
        assert_eq!(unix.al, Some(1));
        let mut signature = vec![Sse; 8];
        signature.extend([MIXED, Integer]);
        let unix = plan(ToUnix, &signature, true, RSP, BASES).unwrap();
        assert_eq!(unix.arguments[8].to, Direct(Stack(8)));
        assert_eq!(unix.arguments[9].to, Direct(Rdi));
        assert_eq!(unix.al, Some(8));
    }

    // spec: WINE-SYS-9
    #[test]
    fn large_aggregate_is_a_contiguous_copy_and_consumes_no_unix_registers() {
        let large = Aggregate {
            size: 24,
            alignment: 8,
            eightbytes: &[Eightbyte::Integer; 3],
        };
        let call = plan(ToWindows, &[large, Integer], false, RSP, BASES).unwrap();
        assert_eq!(call.arguments[0].from, Direct(Stack(8)));
        assert_eq!(call.arguments[0].size, 24);
        assert_eq!(call.arguments[1].from, Direct(Rdi));
        assert_eq!(
            call.arguments[0].to,
            Indirect {
                pointer: Rcx,
                copy: Some((RSP & !15) - 32)
            }
        );
    }
}
