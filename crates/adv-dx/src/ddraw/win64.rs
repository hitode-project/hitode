//! DirectDraw for 64-bit callers.
//!
//! The Win32 handlers answer every method through the
//! [`bridge`](crate::win64::bridge), which translates the descriptions and the
//! enumeration callbacks. As in the registry, the methods of all versions of an
//! interface go by the name of the newest.
use super::{ComState, INVALID_OBJECT, front::State};
use crate::win64::bridge::{Count, Front, Parameter, Passed, Rule, Storage};
use crate::win64::{
    Call, Loan, SURFACES, describe_surface, holds_surfaces, lend, mapped, reclaim, retain_surfaces,
};
use adv_abi::Env;
use adv_abi::guest::GuestPtr64;
use adv_cpu::backend::GuestExt;
use adv_device::surface::SurfaceStore;

pub(crate) const WIN64: Front = Front {
    module: "ddraw.dll",
    faces: &[
        ("IDirectDraw7", None),
        ("IDirectDrawSurface7", None),
        ("IDirectDrawClipper", None),
    ],
    exports: &[
        "DirectDrawCreate",
        "DirectDrawCreateClipper",
        "DirectDrawCreateEx",
        "DirectDrawEnumerateA",
        "DirectDrawEnumerateExA",
        "DirectDrawEnumerateExW",
        "DirectDrawEnumerateW",
    ],
    undocumented: &[
        ("GetSurfaceFromDC", &["HDC", "IDirectDrawSurface7*", "HDC*"]),
        ("IDirectDraw::SetDisplayMode", &["u32", "u32", "u32"]),
        #[cfg(feature = "gpu")]
        ("IDirectDrawPalette::QueryInterface", &["Guid*", "void**"]),
        #[cfg(feature = "gpu")]
        ("IDirectDrawPalette::AddRef", &[]),
        #[cfg(feature = "gpu")]
        ("IDirectDrawPalette::Release", &[]),
        #[cfg(feature = "gpu")]
        ("IDirectDrawPalette::GetCaps", &["u32*"]),
        #[cfg(feature = "gpu")]
        (
            "IDirectDrawPalette::GetEntries",
            &["u32", "u32", "u32", "PALETTEENTRY*"],
        ),
        #[cfg(feature = "gpu")]
        (
            "IDirectDrawPalette::Initialize",
            &["IDirectDraw7", "u32", "PALETTEENTRY*"],
        ),
        #[cfg(feature = "gpu")]
        (
            "IDirectDrawPalette::SetEntries",
            &["u32", "u32", "u32", "PALETTEENTRY*"],
        ),
    ],
    rule,
    refusal: |_, _| INVALID_OBJECT,
    storage,
};

const SURFACE: &[Passed] = &[
    Passed::Interface,
    Passed::SurfaceDescription,
    Passed::Context,
];

fn rule(face: &str, method: &str, index: usize) -> Option<Rule> {
    use Count::*;
    use Parameter::{Callback, Context, Opaque};
    use Rule::*;
    Some(match (face, method, index) {
        ("", "DirectDrawEnumerateA", 0) => Exactly(Callback(&[
            Passed::Guid,
            Passed::Text,
            Passed::Text,
            Passed::Context,
        ])),
        ("", "DirectDrawEnumerateW", 0) => Exactly(Callback(&[
            Passed::Guid,
            Passed::WideText,
            Passed::WideText,
            Passed::Context,
        ])),
        ("", "DirectDrawEnumerateExA", 0) => Exactly(Callback(&[
            Passed::Guid,
            Passed::Text,
            Passed::Text,
            Passed::Context,
            Passed::Handle,
        ])),
        ("", "DirectDrawEnumerateExW", 0) => Exactly(Callback(&[
            Passed::Guid,
            Passed::WideText,
            Passed::WideText,
            Passed::Context,
            Passed::Handle,
        ])),
        ("", method, 1) if method.starts_with("DirectDrawEnumerate") => Exactly(Context),
        // Besides an address, the GUID can be a small DDCREATE constant.
        ("", "DirectDrawCreate" | "DirectDrawCreateEx", 0) => Exactly(Parameter::Selector),
        ("IDirectDraw7", "Initialize", 1) => Exactly(Parameter::Selector),
        ("IDirectDraw7", "EnumDisplayModes" | "EnumSurfaces", 3) => Exactly(Context),
        ("IDirectDraw7", "EnumDisplayModes", 4) => {
            Exactly(Callback(&[Passed::SurfaceDescription, Passed::Context]))
        }
        ("IDirectDraw7", "EnumSurfaces", 4) => Exactly(Callback(SURFACE)),
        ("IDirectDraw7", "GetFourCCCodes", 2) => Array(At(1)),
        ("IDirectDraw7", "CreatePalette", 2) => Array(Fixed(256)),
        ("IDirectDraw7", "GetCaps", 1) => Array(Measured(|call, a| own_size(call, a[1]))),
        ("IDirectDraw7", "GetCaps", 2) => Array(Measured(|call, a| own_size(call, a[2]))),
        ("IDirectDraw7", "GetAvailableVidMem", 1) => Array(Measured(caps)),
        ("IDirectDrawSurface7", "GetCaps", 1) => Array(Measured(caps)),
        ("IDirectDrawSurface7", "GetAttachedSurface", 1) => Array(Measured(caps)),
        ("IDirectDrawSurface7", "EnumAttachedSurfaces", 1) => Exactly(Context),
        ("IDirectDrawSurface7", "EnumAttachedSurfaces", 2) => Exactly(Callback(SURFACE)),
        ("IDirectDrawSurface7", "EnumOverlayZOrders", 2) => Exactly(Context),
        ("IDirectDrawSurface7", "EnumOverlayZOrders", 3) => Exactly(Callback(SURFACE)),
        // Neither batches nor overlays are supported.
        ("IDirectDrawSurface7", "BltBatch", 1) => Exactly(Opaque),
        ("IDirectDrawSurface7", "UpdateOverlay", 5) => Exactly(Opaque),
        ("IDirectDrawSurface7", "Unlock", 1) => Exactly(Parameter::Depends(unlocked)),
        ("IDirectDrawSurface7", "SetPrivateData", 2) => Exactly(Parameter::PrivateValue),
        ("IDirectDrawSurface7", "SetPrivateData", 3) => Exactly(Parameter::PrivateSize),
        ("IDirectDrawSurface7", "GetPrivateData", 2) => Exactly(Parameter::StoredData),
        ("IDirectDrawSurface7", "GetPrivateData", 3) => Exactly(Parameter::StoredSize),
        ("IDirectDrawClipper", "GetClipList", 2) => Array(At(3)),
        ("IDirectDrawClipper", "SetClipList", 1) => Array(Measured(region)),
        ("IDirectDrawPalette", "GetEntries", 4) => Array(Argument(3)),
        ("IDirectDrawPalette", "SetEntries", 4) => Array(Argument(3)),
        ("IDirectDrawPalette", "Initialize", 3) => Exactly(Opaque),
        _ => return None,
    })
}

/// The bytes of a record that starts with their number, which itself is there
/// whatever it says.
fn own_size(call: &mut Call<'_>, at: u64) -> Option<u64> {
    let size = call.read(GuestPtr64::<u32>::new(at)).unwrap_or(0);
    Some(size.max(4).into())
}

/// The DWORDs of a `DDSCAPS2`, or of the `DDSCAPS` older interfaces take.
fn caps(call: &mut Call<'_>, arguments: &[u64]) -> Option<u64> {
    Some(if is_old(call, arguments) { 1 } else { 4 })
}

/// Whether a call is made on an interface older than version 4.
fn is_old(call: &mut Call<'_>, arguments: &[u64]) -> bool {
    let env = call.env();
    let pointer = arguments[0] as u32;
    let draw = &env.ext.get::<State>().draw;
    let object = draw
        .com
        .and_then(|com| com.get::<ComState>(&env.sys.objects, pointer.into()));
    object.is_some_and(|object| object.version(pointer) < 4)
}

/// What ends a lock: the pixels it gave out, or since version 4 the rectangle it
/// was for.
fn unlocked(call: &mut Call<'_>, arguments: &[u64]) -> Parameter {
    if !is_old(call, arguments) {
        return Parameter::record(16);
    }
    // Surfaces can share pixels of the caller's, each with an address of its own
    // for them.
    let env = &call.env();
    let own = locked(env, arguments[0] as u32).map(|(_, loan)| loan.at);
    match own.filter(|&at| mapped(env, at) == arguments[1]) {
        Some(at) => Parameter::Known(at),
        None => Parameter::Storage,
    }
}

/// Locks lend the caller the pixels until the unlock, or until something else
/// ends the surface: any method can release the last reference to one.
fn storage(face: &str, method: &str) -> Storage {
    match (face, method) {
        ("IDirectDrawSurface7", "Lock") => Storage {
            before: None,
            after: Some(|env, answer| match answer {
                0 => lock(env),
                refused => refused,
            }),
        },
        ("IDirectDrawSurface7", "Unlock") => Storage {
            before: Some(|env| {
                if let Some((_, loan)) = locked(env, env.arg(0)) {
                    // Memory the caller took from itself is its own to miss.
                    let _ = reclaim(env, loan.at, loan.length);
                }
            }),
            // An unlock that fails leaves the lock, and so the loan.
            after: Some(|env, answer| {
                if let Some((_, loan)) = locked(env, env.arg(0)) {
                    let _ = lend(env, loan);
                }
                answer
            }),
        },
        ("IDirectDrawSurface7", "SetSurfaceDesc") => Storage {
            before: Some(|env| {
                let draw = &env.ext.get::<State>().draw;
                let surface = draw
                    .surface_id(&env.sys.objects, env.arg(0))
                    .and_then(|id| env.ext.get::<SurfaceStore>().get(id));
                let size = surface.map(|surface| (surface.height, surface.pitch));
                describe_surface(env.ext, size.unwrap_or_default());
            }),
            after: Some(|env, answer| {
                describe_surface(env.ext, (0, 0));
                forget_unused(env);
                answer
            }),
        },
        ("", _) => Storage::default(),
        _ => Storage {
            before: None,
            after: Some(|env, answer| {
                forget_unused(env);
                answer
            }),
        },
    }
}

/// `Lock(this, area, description, flags, event)`.
fn lock(env: &mut Env<'_>) -> u32 {
    const OUT_OF_MEMORY: u32 = 0x8007_000e;
    const PIXELS: u32 = 36;
    let Some((surface, loan)) = locked(env, env.arg(0)) else {
        return INVALID_OBJECT;
    };
    if lend(env, loan).is_ok() {
        return 0;
    }
    // The caller gets no address, so it has no lock either.
    let _ = env.cpu.write_u32(env.arg(2) + PIXELS, 0);
    if let Some(surface) = env.ext.get_mut::<SurfaceStore>().get_mut(surface) {
        surface.locked = None;
    }
    OUT_OF_MEMORY
}

/// The surface `this` is of, and the pixels it is locked at.
fn locked(env: &Env<'_>, this: u32) -> Option<(u32, Loan)> {
    let draw = &env.ext.get::<State>().draw;
    let id = draw.surface_id(&env.sys.objects, this)?;
    let surface = env.ext.get::<SurfaceStore>().get(id)?;
    let (area, readonly) = surface.locked?;
    let row = surface.format.row_bytes(area.w);
    let loan = Loan {
        owner: SURFACES,
        at: surface.row(area.x, area.y) as u32,
        length: area.h.checked_sub(1)? * surface.pitch + row,
        read: true,
        written: !readonly,
    };
    Some((id, loan))
}

/// Take back the pixels of surfaces that are gone, or have others now.
fn forget_unused(env: &mut Env<'_>) {
    if !holds_surfaces(env.ext) {
        return;
    }
    let mut used = Vec::new();
    let mut locked = Vec::new();
    let store = env.ext.get::<SurfaceStore>();
    let ids = env.ext.get::<State>().draw.surface_objects.keys();
    for surface in ids.filter_map(|&id| store.get(id)) {
        let start = surface.row(0, 0) as u32;
        let area = start..=start.saturating_add(surface.pitch * surface.height);
        if surface.locked.is_some() {
            locked.push(area.clone());
        }
        used.push(area);
    }
    let within = |areas: &[std::ops::RangeInclusive<u32>], at: u32| {
        areas.iter().any(|area| area.contains(&at))
    };
    retain_surfaces(
        env.ext,
        |pixels| within(&used, pixels),
        |at| within(&locked, at),
    );
}

/// The bytes of a region: its header and as many rectangles as that says.
fn region(call: &mut Call<'_>, arguments: &[u64]) -> Option<u64> {
    let rectangles = GuestPtr64::<u32>::new(arguments[1]).offset(2)?;
    Some(32 + 16 * u64::from(call.read(rectangles).unwrap_or(0)))
}

#[cfg(test)]
mod tests;
