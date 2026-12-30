//! The device, resource and interface methods whose Win32 handlers answer
//! 64-bit callers through the [`bridge`](crate::win64::bridge).
use super::super::presentation::{RegionHeader, region_length};
use super::super::{
    INVALID, OUT_OF_MEMORY, buffers, dc, declaration, fixed, format, resources, shaders,
};
use crate::win64::bridge::{Count, Front, Parameter, Rule, Storage, bytes};
use crate::win64::{Call, Loan, lend, reclaim};
use adv_abi::Env;
use adv_abi::guest::GuestPtr64;
use adv_cpu::backend::GuestExt;

pub(crate) const WIN64: Front = Front {
    module: "d3d9.dll",
    faces: &[
        ("IDirect3D9", None),
        ("IDirect3D9Ex", Some("IDirect3D9")),
        ("IDirect3DDevice9", None),
        ("IDirect3DDevice9Ex", Some("IDirect3DDevice9")),
        ("IDirect3DResource9", Some("IUnknown")),
        ("IDirect3DBaseTexture9", Some("IUnknown")),
        ("IDirect3DTexture9", None),
        ("IDirect3DSurface9", None),
        ("IDirect3DVertexBuffer9", None),
        ("IDirect3DIndexBuffer9", None),
        ("IDirect3DVertexDeclaration9", None),
        ("IDirect3DVertexShader9", None),
        ("IDirect3DPixelShader9", None),
        ("IDirect3DQuery9", None),
        ("IDirect3DStateBlock9", None),
        ("IDirect3DSwapChain9", None),
        ("IDirect3DSwapChain9Ex", Some("IDirect3DSwapChain9")),
    ],
    exports: &["Direct3DCreate9", "Direct3DCreate9Ex"],
    undocumented: &[("DebugSetMute", &[])],
    rule,
    refusal: |_, _| INVALID,
    storage,
};

/// More than any shader has.
const TOKENS: u64 = 0x10_0000;

fn rule(face: &str, method: &str, index: usize) -> Option<Rule> {
    use Count::*;
    use Rule::*;
    Some(match (method, index) {
        ("SetPrivateData", 2) => Exactly(Parameter::PrivateValue),
        ("SetPrivateData", 3) => Exactly(Parameter::PrivateSize),
        ("GetPrivateData", 2) => Exactly(Parameter::StoredData),
        ("GetPrivateData", 3) => Exactly(Parameter::StoredSize),
        ("GetFunction", 1) => Array(Measured(function)),
        ("GetDeclaration", 1) => Array(Measured(elements)),
        ("GetData", 1) if face == "IDirect3DQuery9" => Array(Argument(2)),
        ("RegisterSoftwareDevice", 1) => Exactly(Parameter::Opaque),
        ("Clear", 2) => Array(Argument(1)),
        ("GetPaletteEntries", 2) => Array(Fixed(256)),
        ("SetPaletteEntries", 2) => Array(Fixed(256)),
        ("CreateVertexShader" | "CreatePixelShader", 1) => Array(Fixed(TOKENS)),
        ("CreateVertexDeclaration", 1) => Array(Fixed(declaration::MAX_ELEMENTS as u64)),
        ("DrawRectPatch", 2) => Array(Fixed(4)),
        ("DrawTriPatch", 2) => Array(Fixed(3)),
        ("DrawPrimitiveUP", 3) => Array(Measured(vertices)),
        ("DrawIndexedPrimitiveUP", 5) => Array(Measured(indices)),
        ("DrawIndexedPrimitiveUP", 7) => Array(Measured(indexed_vertices)),
        ("SetConvolutionMonoKernel", 3) => Array(Argument(1)),
        ("SetConvolutionMonoKernel", 4) => Array(Argument(2)),
        ("Present" | "PresentEx", 4) => Array(Measured(region)),
        ("CheckResourceResidency", 1) => Array(Argument(2)),
        _ => return None,
    })
}

/// The bytes of the region a present names as changed, or of a header the
/// handler refuses.
fn region(call: &mut Call<'_>, arguments: &[u64]) -> Option<u64> {
    let header = GuestPtr64::<RegionHeader>::new(arguments[4]);
    let length = call
        .read(header)
        .ok()
        .and_then(|header| region_length(header).ok());
    Some(length.unwrap_or(32).into())
}

/// Vertices or indices of a draw. The handler refuses the others, or draws
/// nothing without reading them.
fn length(kind: u64, primitives: u64) -> u64 {
    fixed::primitive_length(kind as i32, primitives as u32).map_or(0, u64::from)
}

/// `DrawPrimitiveUP(this, kind, primitives, vertices, stride)`, in bytes. The
/// handler reads the last vertex through its last attribute.
fn vertices(_: &mut Call<'_>, arguments: &[u64]) -> Option<u64> {
    bytes(length(arguments[1], arguments[2]), arguments[4])
}

/// `DrawIndexedPrimitiveUP(this, kind, minimum, vertices, primitives, indices,
/// format, data, stride)`: the bytes of its indices.
fn indices(_: &mut Call<'_>, arguments: &[u64]) -> Option<u64> {
    let width = if arguments[6] == 101 { 2 } else { 4 };
    Some(length(arguments[1], arguments[4]) * width)
}

/// The same draw's vertices up to the last it may name. The handler reads those
/// between the first and the last its indices do.
fn indexed_vertices(_: &mut Call<'_>, arguments: &[u64]) -> Option<u64> {
    bytes(arguments[2] + arguments[3], arguments[8])
}

/// The bytes a function takes, whatever room its caller claims.
fn function(call: &mut Call<'_>, arguments: &[u64]) -> Option<u64> {
    let env = call.env();
    let shader = shaders::shader(&env, arguments[0] as u32);
    Some(shader.map_or(0, |shader| shader.parsed.bytecode().len() as u64 * 4))
}

/// The elements a declaration has, whatever room its caller claims.
fn elements(call: &mut Call<'_>, arguments: &[u64]) -> Option<u64> {
    let env = call.env();
    let declaration = declaration::declaration(&env, arguments[0] as u32);
    Some(declaration.map_or(0, |declaration| declaration.elements.len() as u64))
}

/// Locks lend the caller what they are of. An unlock that fails leaves the lock,
/// and so the loan. That of a buffer cannot fail.
fn storage(_: &str, method: &str) -> Storage {
    let unlocks = |env: &mut Env<'_>| {
        // Locks of a buffer do not tell of what they are, so all their loans last
        // as long as the last of them.
        if buffers::buffer(env, env.arg(0)).is_some_and(|buffer| buffer.locks > 1) {
            return;
        }
        if let Some(loan) = locked(env) {
            // Memory the caller took from itself is its own to miss.
            let _ = reclaim(env, loan.at, loan.length);
        }
    };
    match method {
        "Lock" => Storage {
            before: None,
            after: Some(|env, answer| match answer {
                0 => lock_buffer(env),
                refused => refused,
            }),
        },
        "LockRect" => Storage {
            before: None,
            after: Some(|env, answer| match answer {
                0 => lock_area(env),
                refused => refused,
            }),
        },
        "Unlock" | "UnlockRect" => Storage {
            before: Some(unlocks),
            after: Some(|env, answer| {
                if buffers::buffer(env, env.arg(0)).is_none()
                    && let Some(loan) = locked(env)
                {
                    let _ = lend(env, loan);
                }
                answer
            }),
        },
        _ => Storage::default(),
    }
}

/// `Lock(this, offset, size, data, flags)` of a buffer.
fn lock_buffer(env: &mut Env<'_>) -> u32 {
    let [this, offset, size, output, flags] = std::array::from_fn(|index| env.arg(index as u32));
    let Some(buffer) = buffers::buffer(env, this) else {
        return INVALID;
    };
    let loan = Loan {
        owner: buffer.storage,
        at: buffer.storage + offset,
        length: if size == 0 { buffer.len - offset } else { size },
        read: flags & DISCARD == 0,
        written: flags & READ_ONLY == 0,
    };
    if lend(env, loan).is_ok() {
        return 0;
    }
    // The caller gets no address, so it has no lock either.
    let _ = env.cpu.write_u32(output, 0);
    buffers::drop_lock(env, this);
    OUT_OF_MEMORY
}

/// `LockRect` of a surface or, with the level before the output, of a texture.
fn lock_area(env: &mut Env<'_>) -> u32 {
    let Some(loan) = locked(env) else {
        return INVALID;
    };
    if lend(env, loan).is_ok() {
        return 0;
    }
    let (this, second) = (env.arg(0), env.arg(1));
    let texture = resources::resource(env, this)
        .is_some_and(|resource| resource.kind == resources::Kind::Texture);
    let output = if texture { env.arg(2) } else { second };
    let _ = env.cpu.write(output, &[0; 8]);
    resources::drop_lock(env, this, second);
    OUT_OF_MEMORY
}

const DISCARD: u32 = 0x2000;
const READ_ONLY: u32 = 0x10;

/// The storage the buffer, surface or texture level a method is called on is
/// locked at. That a device context draws to is the machine's, not the caller's.
fn locked(env: &Env<'_>) -> Option<Loan> {
    let this = env.arg(0);
    if let Some(buffer) = buffers::buffer(env, this) {
        let loan = Loan {
            owner: buffer.storage,
            at: buffer.storage,
            length: buffer.len,
            read: true,
            written: true,
        };
        return (buffer.locks != 0).then_some(loan);
    }
    let (resource, level) = match resources::container_level(env, this) {
        Some((container, level)) => (resources::resource(env, container)?, Some(level)),
        None => (resources::resource(env, this)?, None),
    };
    if dc::leased(env, resource) {
        return None;
    }
    let texture = resource.kind == resources::Kind::Texture;
    let (lock, desc, offset) = match level.or_else(|| texture.then(|| env.arg(1))) {
        Some(level) => {
            let level = resource.public_levels().get(level as usize)?;
            (level.lock, level.desc, level.offset)
        }
        None => (resource.lock, resource.desc, 0),
    };
    let lock = lock.filter(|lock| lock.ready)?;
    let area = lock.rectangle;
    let pitch = format::pitch(desc.Format, desc.Width)?;
    let start = format::offset(desc.Format, pitch, area.x, area.y)?;
    Some(Loan {
        owner: resource.storage,
        at: resource.storage + offset + start,
        length: format::span(desc.Format, pitch, area.w, area.h)?,
        read: lock.flags & DISCARD == 0,
        written: lock.flags & READ_ONLY == 0,
    })
}
