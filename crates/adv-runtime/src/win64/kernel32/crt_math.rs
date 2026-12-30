//! Builtin Win64 CRT math, PRNG, and integer helper thunks (`EXEC-AMD64-48`).

use super::*;

fn read_xmm_f64(state: &ScalarState, idx: usize) -> f64 {
    f64::from_le_bytes(state.xmm[idx][..8].try_into().unwrap())
}

fn read_xmm_f32(state: &ScalarState, idx: usize) -> f32 {
    f32::from_le_bytes(state.xmm[idx][..4].try_into().unwrap())
}

fn write_xmm_f64(state: &mut ScalarState, val: f64) {
    state.xmm[0] = [0; 16];
    state.xmm[0][..8].copy_from_slice(&val.to_le_bytes());
}

fn write_xmm_f32(state: &mut ScalarState, val: f32) {
    state.xmm[0] = [0; 16];
    state.xmm[0][..4].copy_from_slice(&val.to_le_bytes());
}

fn crt_ldexp(mut x: f64, mut exp: i32) -> f64 {
    if x == 0.0 || !x.is_finite() || exp == 0 {
        return x;
    }
    while exp > 1022 {
        x *= f64::from_bits(0x7fd0_0000_0000_0000); // 2^1022
        if !x.is_finite() {
            return x;
        }
        exp -= 1022;
    }
    while exp < -1022 {
        x *= f64::from_bits(0x0010_0000_0000_0000); // 2^-1022
        if x == 0.0 {
            return x;
        }
        exp += 1022;
    }
    let scale = f64::from_bits(((exp + 1023) as u64) << 52);
    x * scale
}

fn crt_frexp(x: f64) -> (f64, i32) {
    if x == 0.0 || !x.is_finite() {
        return (x, 0);
    }
    let bits = x.to_bits();
    let sign = bits & (1u64 << 63);
    let biased = ((bits >> 52) & 0x7ff) as i32;
    if biased == 0 {
        // Subnormal: scale up by 2^64, then normalize.
        let scaled = x * f64::from_bits((1023 + 64) << 52);
        let (m, e) = crt_frexp(scaled);
        return (m, e - 64);
    }
    let exp = biased - 1022;
    let mant_bits = sign | (1022u64 << 52) | (bits & 0x000f_ffff_ffff_ffff);
    (f64::from_bits(mant_bits), exp)
}

impl Kernel32Host {
    pub(super) fn dispatch_crt_math(
        &mut self,
        thunk: Thunk,
        state: &mut ScalarState,
        memory: &mut GuestAddressSpace,
        a1: u64,
        a2: u64,
    ) -> io::Result<u64> {
        match thunk {
            Thunk::CrtSin => write_xmm_f64(state, read_xmm_f64(state, 0).sin()),
            Thunk::CrtCos => write_xmm_f64(state, read_xmm_f64(state, 0).cos()),
            Thunk::CrtTan => write_xmm_f64(state, read_xmm_f64(state, 0).tan()),
            Thunk::CrtAsin => write_xmm_f64(state, read_xmm_f64(state, 0).asin()),
            Thunk::CrtAcos => write_xmm_f64(state, read_xmm_f64(state, 0).acos()),
            Thunk::CrtAtan => write_xmm_f64(state, read_xmm_f64(state, 0).atan()),
            Thunk::CrtAtan2 => {
                write_xmm_f64(state, read_xmm_f64(state, 0).atan2(read_xmm_f64(state, 1)));
            }
            Thunk::CrtSinh => write_xmm_f64(state, read_xmm_f64(state, 0).sinh()),
            Thunk::CrtCosh => write_xmm_f64(state, read_xmm_f64(state, 0).cosh()),
            Thunk::CrtTanh => write_xmm_f64(state, read_xmm_f64(state, 0).tanh()),
            Thunk::CrtSqrt => write_xmm_f64(state, read_xmm_f64(state, 0).sqrt()),
            Thunk::CrtPow => {
                write_xmm_f64(state, read_xmm_f64(state, 0).powf(read_xmm_f64(state, 1)));
            }
            Thunk::CrtExp => write_xmm_f64(state, read_xmm_f64(state, 0).exp()),
            Thunk::CrtLog => write_xmm_f64(state, read_xmm_f64(state, 0).ln()),
            Thunk::CrtLog10 => write_xmm_f64(state, read_xmm_f64(state, 0).log10()),
            Thunk::CrtLog2 => write_xmm_f64(state, read_xmm_f64(state, 0).log2()),
            Thunk::CrtFloor => write_xmm_f64(state, read_xmm_f64(state, 0).floor()),
            Thunk::CrtCeil => write_xmm_f64(state, read_xmm_f64(state, 0).ceil()),
            Thunk::CrtRound => write_xmm_f64(state, read_xmm_f64(state, 0).round()),
            Thunk::CrtTrunc => write_xmm_f64(state, read_xmm_f64(state, 0).trunc()),
            Thunk::CrtFabs => write_xmm_f64(state, read_xmm_f64(state, 0).abs()),
            Thunk::CrtFmod => {
                let x = read_xmm_f64(state, 0);
                let y = read_xmm_f64(state, 1);
                write_xmm_f64(state, x % y);
            }
            Thunk::CrtHypot => {
                write_xmm_f64(state, read_xmm_f64(state, 0).hypot(read_xmm_f64(state, 1)));
            }
            Thunk::CrtLdexp => {
                let x = read_xmm_f64(state, 0);
                let exp = a2 as i32;
                write_xmm_f64(state, crt_ldexp(x, exp));
            }
            Thunk::CrtFrexp => {
                let x = read_xmm_f64(state, 0);
                let (mant, exp) = crt_frexp(x);
                if a2 != 0 {
                    write_u32(memory, a2, exp as u32)?;
                }
                write_xmm_f64(state, mant);
            }
            Thunk::CrtModf => {
                let x = read_xmm_f64(state, 0);
                let ip = x.trunc();
                if a2 != 0 {
                    write_u64(memory, a2, ip.to_bits())?;
                }
                let frac = if x.is_infinite() {
                    0.0_f64.copysign(x)
                } else {
                    x - ip
                };
                write_xmm_f64(state, frac);
            }
            Thunk::CrtSinf => write_xmm_f32(state, read_xmm_f32(state, 0).sin()),
            Thunk::CrtCosf => write_xmm_f32(state, read_xmm_f32(state, 0).cos()),
            Thunk::CrtTanf => write_xmm_f32(state, read_xmm_f32(state, 0).tan()),
            Thunk::CrtSqrtf => write_xmm_f32(state, read_xmm_f32(state, 0).sqrt()),
            Thunk::CrtPowf => {
                write_xmm_f32(state, read_xmm_f32(state, 0).powf(read_xmm_f32(state, 1)));
            }
            Thunk::CrtExpf => write_xmm_f32(state, read_xmm_f32(state, 0).exp()),
            Thunk::CrtLogf => write_xmm_f32(state, read_xmm_f32(state, 0).ln()),
            Thunk::CrtLog10f => write_xmm_f32(state, read_xmm_f32(state, 0).log10()),
            Thunk::CrtFloorf => write_xmm_f32(state, read_xmm_f32(state, 0).floor()),
            Thunk::CrtCeilf => write_xmm_f32(state, read_xmm_f32(state, 0).ceil()),
            Thunk::CrtFabsf => write_xmm_f32(state, read_xmm_f32(state, 0).abs()),
            Thunk::CrtFmodf => {
                let x = read_xmm_f32(state, 0);
                let y = read_xmm_f32(state, 1);
                write_xmm_f32(state, x % y);
            }
            Thunk::CrtAtan2f => {
                write_xmm_f32(state, read_xmm_f32(state, 0).atan2(read_xmm_f32(state, 1)));
            }
            Thunk::CrtAbs => return Ok(u64::from((a1 as i32).wrapping_abs() as u32)),
            Thunk::CrtLlabs => return Ok((a1 as i64).wrapping_abs() as u64),
            Thunk::CrtDiv => {
                let num = a1 as i32;
                let den = a2 as i32;
                if den == 0 {
                    return Ok(0);
                }
                let quot = num.wrapping_div(den) as u32;
                let rem = num.wrapping_rem(den) as u32;
                return Ok((u64::from(rem) << 32) | u64::from(quot));
            }
            Thunk::CrtSrand => {
                self.crt_rand_state = a1 as u32;
                return Ok(0);
            }
            Thunk::CrtRand => {
                self.crt_rand_state = self
                    .crt_rand_state
                    .wrapping_mul(214_013)
                    .wrapping_add(2_531_011);
                return Ok(u64::from((self.crt_rand_state >> 16) & 0x7fff));
            }
            _ => unreachable!(),
        }
        Ok(0)
    }
}
