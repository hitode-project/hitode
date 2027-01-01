//! Pinned Wine zlib ABIs, shared by its embedded copies.
use adv_cpu::body::{EAX, Input, Mem, Ret, Stop};
use adv_machine::Conv;

pub(super) fn bodies() -> Vec<super::Body> {
    let mut bodies: Vec<_> = [
        "cabinet.dll",
        "dbghelp.dll",
        "opcservices.dll",
        "user32.dll",
        "wininet.dll",
        "windowscodecs.dll",
    ]
    .into_iter()
    .map(|module| super::Body {
        name: format!("{module}!adler32_z").into(),
        conv: Conv::Cdecl { argc: 3 },
        body: None,
        handler: super::resume_original,
        direct: Some(ADLER32),
    })
    .collect();
    bodies.extend(
        [
            "cabinet.dll",
            "dbghelp.dll",
            "opcservices.dll",
            "user32.dll",
            "wininet.dll",
            "windowscodecs.dll",
        ]
        .map(|module| super::Body {
            name: format!("{module}!zmemcpy").into(),
            conv: Conv::Cdecl { argc: 3 },
            body: None,
            handler: super::resume_original,
            direct: Some(ZMEMCPY),
        }),
    );
    bodies.extend(
        [
            "dbghelp.dll",
            "user32.dll",
            "wininet.dll",
            "windowscodecs.dll",
        ]
        .map(|module| super::Body {
            name: format!("{module}!inflate_fast").into(),
            conv: Conv::Cdecl { argc: 2 },
            body: None,
            handler: super::resume_original,
            direct: Some(adv_cpu::body::Body {
                bind: Some(inputs),
                ..INFLATE_FAST
            }),
        }),
    );
    bodies.push(super::Body {
        name: STATIC_INFLATE_FAST.into(),
        conv: Conv::Cdecl { argc: 2 },
        body: None,
        handler: super::resume_original,
        direct: Some(STATIC_INFLATE),
    });
    bodies
}

/// The body of `inflate_fast` from a zlib a game links statically. The caller
/// of [`super::bind_static`] identifies the copy and its [`InflateLayout`].
pub const STATIC_INFLATE_FAST: &str = "zlib-static!inflate_fast";

/// When a copy of `inflate_fast` reports a distance as too far back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TooFar {
    /// Past the window's valid bytes, if the word this far into the state,
    /// its `sane` field, is not zero.
    Sane(u32),
    /// Past the window's valid bytes.
    Have,
    /// Past the window's size.
    Window,
}

/// What differs between zlib versions in the state `inflate_fast` uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InflateLayout {
    /// How many bytes `wsize` and the fields after it lie below their offsets
    /// in zlib 1.2.9 and later: a multiple of 4, at most 12.
    pub shift: u32,
    /// The modes after a block's end and after an error, below 1 << 14.
    pub end_of_block: u32,
    pub bad_data: u32,
    pub too_far: TooFar,
}

impl InflateLayout {
    /// Wine's pinned version.
    pub(super) const WINE: Self = Self {
        shift: 0,
        end_of_block: 16191,
        bad_data: 16209,
        too_far: TooFar::Sane(7108),
    };

    /// zlib 1.2.9 put a pointer to the stream before the mode.
    pub const fn mode(self) -> u32 {
        if self.shift == 0 { 4 } else { 0 }
    }

    /// Where the state keeps dynamic tables.
    pub const fn codes(self) -> u32 {
        1332 - self.shift
    }

    /// Entries of the longest dynamic literal table.
    pub const fn literals(self) -> u32 {
        match self.too_far {
            // Some builds raise the root table's index by a bit or more.
            TooFar::Sane(at) if at > self.codes() + 4 * (852 + 592) => {
                (at - self.codes()) / 4 - 592
            }
            _ => 852,
        }
    }

    /// Two body inputs that [`Self::unpack`] reads back.
    pub const fn pack(self) -> [u32; 2] {
        let (rule, sane) = match self.too_far {
            TooFar::Sane(at) => (0, at),
            TooFar::Have => (1, 0),
            TooFar::Window => (2, 0),
        };
        [
            (self.shift / 4) | (rule << 2) | (self.end_of_block << 4) | (self.bad_data << 18),
            sane,
        ]
    }

    pub(super) const fn unpack([packed, sane]: [u32; 2]) -> Self {
        Self {
            shift: (packed & 3) * 4,
            end_of_block: (packed >> 4) & 0x3fff,
            bad_data: packed >> 18,
            too_far: match (packed >> 2) & 3 {
                0 => TooFar::Sane(sane),
                1 => TooFar::Have,
                _ => TooFar::Window,
            },
        }
    }
}

// spec: NAT-BODY-10
pub(super) fn adler32<M: Mem, const SIMD: bool>(
    mem: &mut M,
    [seed, input, len, ..]: [u32; 7],
) -> Result<Ret, Stop> {
    const BASE: u32 = 65521;
    // zlib checks the one-byte case before its null-buffer initializer.
    if input == 0 && len != 1 {
        return Ok(1u32.into());
    }
    let bytes = if len == 0 {
        &[][..]
    } else {
        let pointer = mem.input(input, len)?;
        // SAFETY: the complete input was checked.
        unsafe { std::slice::from_raw_parts(pointer, len as usize) }
    };
    let (mut a, mut b) = (seed & 0xffff, seed >> 16);
    if len == 1 {
        a += u32::from(bytes[0]);
        if a >= BASE {
            a -= BASE;
        }
        b += a;
        if b >= BASE {
            b -= BASE;
        }
    } else if len < 16 {
        for &byte in bytes {
            a += u32::from(byte);
            b += a;
        }
        if a >= BASE {
            a -= BASE;
        }
        b %= BASE;
    } else {
        // 5552 is zlib's bound before the 32-bit accumulators can overflow.
        // Independent sums within each group expose byte-lane parallelism.
        for block in bytes.chunks(5552) {
            let (groups, tail) = block.as_chunks::<16>();
            for group in groups {
                let (mut sum, mut weighted) = (0, 0);
                #[cfg(target_arch = "aarch64")]
                if SIMD {
                    use std::arch::aarch64::*;
                    // SAFETY: every group contains sixteen checked bytes;
                    // NEON is mandatory on the AArch64 product targets.
                    unsafe {
                        let bytes = vld1q_u8(group.as_ptr());
                        let weights = vld1q_u8(
                            [16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1].as_ptr(),
                        );
                        sum = u32::from(vaddlvq_u8(bytes));
                        weighted = vaddlvq_u16(vmull_u8(vget_low_u8(bytes), vget_low_u8(weights)))
                            + vaddlvq_u16(vmull_high_u8(bytes, weights));
                    }
                } else {
                    for (i, &byte) in group.iter().enumerate() {
                        sum += u32::from(byte);
                        weighted += u32::from(byte) * (16 - i as u32);
                    }
                }
                #[cfg(not(target_arch = "aarch64"))]
                for (i, &byte) in group.iter().enumerate() {
                    sum += u32::from(byte);
                    weighted += u32::from(byte) * (16 - i as u32);
                }
                b += 16 * a + weighted;
                a += sum;
            }
            for &byte in tail {
                a += u32::from(byte);
                b += a;
            }
            a %= BASE;
            b %= BASE;
        }
    }
    Ok((a | (b << 16)).into())
}

const ARGS: &[Input] = &[Input::Stack(0), Input::Stack(1), Input::Stack(2)];
adv_cpu::body!(ADLER32 = adler32::<_, true>, inputs: ARGS, outputs: EAX, pop: 0);
adv_cpu::body!(ZMEMCPY = zmemcpy, inputs: ARGS, outputs: 0, pop: 0);
adv_cpu::body!(INFLATE_FAST = inflate_fast::<_, false>, inputs: &[Input::Stack(0), Input::Stack(1)], outputs: EAX, pop: 0);
// The caller of a static copy may know which registers that copy leaves alone.
adv_cpu::body!(STATIC_INFLATE = static_inflate_fast, inputs: &[Input::Stack(0), Input::Stack(1)], outputs: 0, pop: 0);

// spec: NAT-BODY-1, NAT-BODY-17
fn zmemcpy<M: Mem>(mem: &mut M, [dst, src, len, ..]: [u32; 7]) -> Result<Ret, Stop> {
    if len != 0 {
        let [from, to] = mem.spans([(src, len, false), (dst, len, true)])?;
        if dst != src {
            let forward_overlap =
                u64::from(dst) > u64::from(src) && u64::from(dst) - u64::from(src) < u64::from(len);
            // SAFETY: both spans were checked; forward overlap repeats the
            // leading `dst - src` bytes just as Wine's `movsb` loop does.
            unsafe {
                if !forward_overlap {
                    std::ptr::copy(from, to, len as usize);
                } else {
                    let period = (dst - src) as usize;
                    if period == 1 {
                        std::ptr::write_bytes(to, from.read(), len as usize);
                    } else {
                        std::ptr::copy_nonoverlapping(from, to, period);
                        let mut done = period;
                        while done < len as usize {
                            let chunk = done.min(len as usize - done);
                            std::ptr::copy_nonoverlapping(to, to.add(done), chunk);
                            done += chunk;
                        }
                    }
                }
            }
        }
        mem.commit()?;
    }
    Ok(0u32.into())
}

// Error pointers belong to this module, including after relocation. Resolve
// them once when binding, then pass them as fixed direct-body inputs.
fn inputs(
    cpu: &dyn adv_cpu::backend::Guest,
    entry: u32,
    code: &[u8],
) -> Result<[Option<Input>; 7], String> {
    let mut messages = [0; 3];
    let texts = [
        b"invalid literal/length code\0".as_slice(),
        b"invalid distance code\0",
        b"invalid distance too far back\0",
    ];
    for instruction in
        iced_x86::Decoder::with_ip(32, code, u64::from(entry), iced_x86::DecoderOptions::NONE)
    {
        for operand in 0..instruction.op_count() {
            if instruction.op_kind(operand) == iced_x86::OpKind::Immediate32 {
                let pointer = instruction.immediate32();
                for (i, text) in texts.iter().enumerate() {
                    let mut bytes = [0; 32];
                    if cpu.read(pointer, &mut bytes[..text.len()]).is_ok()
                        && &bytes[..text.len()] == *text
                    {
                        messages[i] = pointer;
                    }
                }
            }
        }
    }
    if messages.contains(&0) {
        return Err("missing zlib error message operand".into());
    }
    Ok([
        Some(Input::Stack(0)),
        Some(Input::Stack(1)),
        Some(Input::Const(messages[0])),
        Some(Input::Const(messages[1])),
        Some(Input::Const(messages[2])),
        None,
        None,
    ])
}

// SAFETY: every helper accesses a byte or dword in a checked guest span.
unsafe fn word(bytes: *const u8, offset: usize) -> u32 {
    u32::from_le(unsafe { bytes.add(offset).cast::<u32>().read_unaligned() })
}
unsafe fn set(bytes: *mut u8, offset: usize, value: u32) {
    unsafe {
        bytes
            .add(offset)
            .cast::<u32>()
            .write_unaligned(value.to_le())
    };
}

#[inline]
fn overlaps(a: u32, alen: u32, b: u32, blen: u32) -> bool {
    alen != 0
        && blen != 0
        && u64::from(a) < u64::from(b) + u64::from(blen)
        && u64::from(b) < u64::from(a) + u64::from(alen)
}

/// Games pass lengths that run past the mapping and rely on the stream's own
/// end, so a span this body cannot check goes back to the guest code, which
/// faults only where it reads (NAT-BODY-1).
// spec: NAT-BODY-11
pub fn static_inflate_fast<M: Mem>(mem: &mut M, args: [u32; 7]) -> Result<Ret, Stop> {
    inflate_fast::<_, true>(mem, args).map_err(|stop| match stop {
        Stop::Fault { .. } => Stop::Guest,
        stop => stop,
    })
}

/// `STATIC` takes the packed [`InflateLayout`] of a game's copy from the last
/// two inputs; otherwise the layout is Wine's.
// spec: NAT-BODY-11
#[inline]
fn inflate_fast<M: Mem, const STATIC: bool>(
    mem: &mut M,
    [
        stream,
        start,
        bad_length,
        bad_distance,
        too_far,
        packed,
        sane,
    ]: [u32; 7],
) -> Result<Ret, Stop> {
    let layout = if STATIC {
        InflateLayout::unpack([packed, sane])
    } else {
        InflateLayout::WINE
    };
    let header = mem.input(stream, 32)?;
    // SAFETY: the header contains each field.
    let (input, avail_in, output, avail_out, state) = unsafe {
        (
            word(header, 0),
            word(header, 4),
            word(header, 12),
            word(header, 16),
            word(header, 28),
        )
    };
    let shift = layout.shift as usize;
    let fields = mem.input(state, 96 - shift as u32)?;
    // Wine i386 z_stream and inflate_state layouts match the pinned DWARF.
    // SAFETY: all these fields belong to the checked state prefix.
    let (wsize, whave, wnext, window, mut hold, mut bits, lcode, dcode, lbits, dbits) = unsafe {
        (
            word(fields, 44 - shift),
            word(fields, 48 - shift),
            word(fields, 52 - shift),
            word(fields, 56 - shift),
            word(fields, 60 - shift),
            word(fields, 64 - shift),
            word(fields, 80 - shift),
            word(fields, 84 - shift),
            word(fields, 88 - shift),
            word(fields, 92 - shift),
        )
    };
    let prefix_len = start.wrapping_sub(avail_out);
    // Dynamic tables lie in the state. Fixed tables lie outside and have root
    // entries only.
    let tables_end = layout.codes() + 4 * (layout.literals() + 592);
    let table = |address: u32, root: u32, dynamic: u32| {
        if STATIC && address.wrapping_sub(state) >= tables_end {
            4 << (root & 15)
        } else {
            dynamic * 4
        }
    };
    let (lcode_len, dcode_len) = (
        table(lcode, lbits, layout.literals()),
        table(dcode, dbits, 592),
    );
    let (sane_at, sane_len) = match layout.too_far {
        TooFar::Sane(at) => (at, 4),
        TooFar::Have | TooFar::Window => (0, 0),
    };
    let (claimed_in, claimed_out) = (avail_in, avail_out);
    let (mut avail_in, mut avail_out) = (avail_in, avail_out);
    if STATIC {
        for (at, len) in [(input, &mut avail_in), (output, &mut avail_out)] {
            match mem.input(at, *len) {
                Ok(_) => {}
                Err(Stop::Fault { address, .. }) => *len = address.wrapping_sub(at),
                Err(stop) => return Err(stop),
            }
        }
        if avail_in < 6 || avail_out < 258 {
            return Err(Stop::Guest);
        }
    }
    let [
        source,
        literals,
        distances,
        history,
        prefix,
        dest,
        header,
        fields,
        sane,
    ] = mem.spans([
        (input, avail_in, false),
        (lcode, lcode_len, false),
        (dcode, dcode_len, false),
        (window, wsize, false),
        (output.wrapping_sub(prefix_len), prefix_len, false),
        (output, avail_out, true),
        (stream, 32, true),
        (state, 68 - shift as u32, true),
        (state.wrapping_add(sane_at), sane_len, false),
    ])?;
    let (mut read, mut written) = (0u32, 0u32);
    let (mut mode, mut message) = (None, 0);
    let lmask = (1u32 << lbits) - 1;
    let dmask = (1u32 << dbits) - 1;
    let dest_aliases = overlaps(output, avail_out, input, avail_in)
        || overlaps(output, avail_out, lcode, lcode_len)
        || overlaps(output, avail_out, dcode, dcode_len)
        || overlaps(output, avail_out, window, wsize)
        || overlaps(
            output,
            avail_out,
            output.wrapping_sub(prefix_len),
            prefix_len,
        )
        || overlaps(output, avail_out, stream, 32)
        || overlaps(output, avail_out, state, 96 - shift as u32)
        || overlaps(output, avail_out, state.wrapping_add(sane_at), sane_len);
    let fast_copy = !dest_aliases && wnext < wsize && avail_in >= 6;
    // Raw pointers deliberately retain live aliasing: output may overwrite
    // later input, table entries or sliding-window bytes, exactly as zlib does.
    // SAFETY: each accepted stream supplies the complete spans checked above;
    // at least six input and 258 output bytes remain at every iteration.
    unsafe {
        'decode: loop {
            if bits < 15 {
                if avail_in - read >= 2 {
                    hold = hold.wrapping_add(
                        u32::from(u16::from_le(
                            source.add(read as usize).cast::<u16>().read_unaligned(),
                        )) << bits,
                    );
                    read += 2;
                    bits += 16;
                } else {
                    hold = hold.wrapping_add(u32::from(source.add(read as usize).read()) << bits);
                    read += 1;
                    bits += 8;
                    hold = hold.wrapping_add(u32::from(source.add(read as usize).read()) << bits);
                    read += 1;
                    bits += 8;
                }
            }
            let mut here = literals.add((hold & lmask) as usize * 4);
            let mut op;
            let mut len;
            loop {
                let used = u32::from(here.add(1).read());
                hold >>= used;
                bits -= used;
                op = u32::from(here.read());
                len = u32::from(u16::from_le(here.add(2).cast::<u16>().read_unaligned()));
                if op == 0 {
                    dest.add(written as usize).write(len as u8);
                    written += 1;
                    break;
                } else if op & 16 != 0 {
                    op &= 15;
                    if bits < op {
                        hold =
                            hold.wrapping_add(u32::from(source.add(read as usize).read()) << bits);
                        read += 1;
                        bits += 8;
                    }
                    len += hold & ((1 << op) - 1);
                    hold >>= op;
                    bits -= op;
                    if bits < 15 {
                        if avail_in - read >= 2 {
                            hold = hold.wrapping_add(
                                u32::from(u16::from_le(
                                    source.add(read as usize).cast::<u16>().read_unaligned(),
                                )) << bits,
                            );
                            read += 2;
                            bits += 16;
                        } else {
                            hold = hold
                                .wrapping_add(u32::from(source.add(read as usize).read()) << bits);
                            read += 1;
                            bits += 8;
                            hold = hold
                                .wrapping_add(u32::from(source.add(read as usize).read()) << bits);
                            read += 1;
                            bits += 8;
                        }
                    }
                    here = distances.add((hold & dmask) as usize * 4);
                    let mut dist;
                    loop {
                        let used = u32::from(here.add(1).read());
                        hold >>= used;
                        bits -= used;
                        op = u32::from(here.read());
                        dist = u32::from(u16::from_le(here.add(2).cast::<u16>().read_unaligned()));
                        if op & 16 != 0 {
                            op &= 15;
                            while bits < op {
                                hold = hold.wrapping_add(
                                    u32::from(source.add(read as usize).read()) << bits,
                                );
                                read += 1;
                                bits += 8;
                            }
                            dist += hold & ((1 << op) - 1);
                            hold >>= op;
                            bits -= op;
                            break;
                        } else if op & 64 == 0 {
                            here = distances.add((dist + (hold & ((1 << op) - 1))) as usize * 4);
                        } else {
                            mode = Some(layout.bad_data);
                            message = bad_distance;
                            break 'decode;
                        }
                    }
                    let available = prefix_len + written;
                    let mut back = dist.saturating_sub(available);
                    if match layout.too_far {
                        TooFar::Sane(_) => back > whave && word(sane, 0) != 0,
                        TooFar::Have => back > whave,
                        TooFar::Window => back != 0 && dist > wsize,
                    } {
                        mode = Some(layout.bad_data);
                        message = too_far;
                        break 'decode;
                    }
                    if fast_copy && back <= wsize {
                        while back != 0 && len != 0 {
                            let at = if wnext >= back {
                                wnext - back
                            } else {
                                wsize + wnext - back
                            };
                            let chunk = len.min(back).min(wsize - at);
                            std::ptr::copy_nonoverlapping(
                                history.add(at as usize),
                                dest.add(written as usize),
                                chunk as usize,
                            );
                            back -= chunk;
                            written += chunk;
                            len -= chunk;
                        }
                        if len != 0 && dist > written {
                            let chunk = len.min(dist - written);
                            std::ptr::copy_nonoverlapping(
                                prefix.add((prefix_len + written - dist) as usize),
                                dest.add(written as usize),
                                chunk as usize,
                            );
                            written += chunk;
                            len -= chunk;
                        }
                        if len != 0 {
                            if dist >= len {
                                std::ptr::copy_nonoverlapping(
                                    dest.add((written - dist) as usize),
                                    dest.add(written as usize),
                                    len as usize,
                                );
                                written += len;
                            } else if dist == 1 {
                                let byte = dest.add((written - 1) as usize).read();
                                std::ptr::write_bytes(
                                    dest.add(written as usize),
                                    byte,
                                    len as usize,
                                );
                                written += len;
                            } else {
                                let mut step = dist;
                                std::ptr::copy_nonoverlapping(
                                    dest.add((written - dist) as usize),
                                    dest.add(written as usize),
                                    step as usize,
                                );
                                written += step;
                                len -= step;
                                while len != 0 {
                                    let chunk = len.min(step);
                                    std::ptr::copy_nonoverlapping(
                                        dest.add((written - step) as usize),
                                        dest.add(written as usize),
                                        chunk as usize,
                                    );
                                    written += chunk;
                                    len -= chunk;
                                    step *= 2;
                                }
                            }
                        }
                    } else {
                        while len != 0 {
                            let byte = if back != 0 {
                                let at = if wnext >= back {
                                    wnext - back
                                } else {
                                    wsize.wrapping_add(wnext).wrapping_sub(back)
                                };
                                back -= 1;
                                history.add(at as usize).read()
                            } else if dist > written {
                                prefix.add((prefix_len + written - dist) as usize).read()
                            } else {
                                dest.add((written - dist) as usize).read()
                            };
                            dest.add(written as usize).write(byte);
                            written += 1;
                            len -= 1;
                        }
                    }
                    break;
                } else if op & 64 == 0 {
                    here = literals.add((len + (hold & ((1 << op) - 1))) as usize * 4);
                } else {
                    if op & 32 != 0 {
                        mode = Some(layout.end_of_block);
                    } else {
                        mode = Some(layout.bad_data);
                        message = bad_length;
                    }
                    break 'decode;
                }
            }
            if read >= avail_in.wrapping_sub(5) || written >= avail_out.wrapping_sub(257) {
                break;
            }
        }
        read = read.wrapping_sub(bits >> 3);
        bits &= 7;
        hold &= (1 << bits) - 1;
        set(header, 0, input.wrapping_add(read));
        set(header, 4, claimed_in.wrapping_sub(read));
        set(header, 12, output.wrapping_add(written));
        set(header, 16, claimed_out.wrapping_sub(written));
        if let Some(mode) = mode {
            set(fields, layout.mode() as usize, mode);
        }
        if message != 0 {
            set(header, 24, message);
        }
        set(fields, 60 - shift, hold);
        set(fields, 64 - shift, bits);
    }
    mem.commit()?;
    Ok(0u32.into())
}
