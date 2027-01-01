//! `IDirectXVideoProcessor::VideoProcessBlt` over the Direct3D 9 surfaces of
//! a video service. The interface itself is Wine's `dxva2`.
use super::*;

const E_INVALIDARG: u32 = 0x8007_0057;
/// The caller's `DXVA2_VideoProcessBltParams` and `DXVA2_VideoSample` (i386).
const TARGET_RECT: u32 = 8;
const BACKGROUND: u32 = 36;
const SAMPLE_SIZE: u32 = 128;
const SAMPLE_SURFACE: u32 = 20;
const SAMPLE_SOURCE: u32 = 24;
const SAMPLE_DESTINATION: u32 = 40;
const POINT_FILTER: i32 = 1;

// DXVA2_VideoProcProgressiveDevice, in Windows GUID byte order.
const PROGRESSIVE: [u8; 16] = [
    0xc9, 0xa0, 0x54, 0x5a, 0xec, 0xc7, 0xd9, 0x4b, 0x8e, 0xde, 0xf3, 0xc7, 0x5d, 0xc4, 0x39, 0x3b,
];

/// The first four DWORDs of DXVA2_VideoDesc end in the input D3DFORMAT.
fn supports_input(env: &Env<'_>, desc: u32) -> Option<()> {
    let [width, height, _, format] = GuestPtr::<[u32; 4]>::new(desc).read(env.cpu).ok()?;
    let gpu = env.ext.get::<State>().gpu.as_ref()?;
    (format::planar_420(format)
        && format::length(format, width, height).is_some()
        && format::storage(gpu, format, format::Usage::Plain).is_some())
    .then_some(())
}

fn return_list(env: &mut Env<'_>, count: u32, output: u32, bytes: Vec<u8>) -> Outcome {
    crate::dshow::task::copy(env, bytes, move |env, block| {
        if env.cpu.write_u32(count, u32::from(block != 0)).is_err() {
            return crate::dshow::task::free(env, block, |_| Outcome::Return(E_INVALIDARG));
        }
        crate::dshow::task::hand_over(env, block, output, |_, hr| Outcome::Return(hr))
    })
}

pub fn video_processor_guids(env: &mut Env<'_>) -> Option<Outcome> {
    supports_input(env, env.arg(1))?;
    Some(return_list(
        env,
        env.arg(2),
        env.arg(3),
        PROGRESSIVE.to_vec(),
    ))
}

pub fn video_processor_targets(env: &mut Env<'_>) -> Option<Outcome> {
    supports_input(env, env.arg(2))?;
    let guid = GuestPtr::<[u8; 16]>::new(env.arg(1)).read(env.cpu).ok()?;
    if guid != PROGRESSIVE {
        return None;
    }
    Some(return_list(
        env,
        env.arg(3),
        env.arg(4),
        22u32.to_le_bytes().to_vec(),
    ))
}

/// A blit in progress. Each step may wait for the GPU.
struct Blit {
    device: u32,
    target: u32,
    /// The part of the target that is drawn.
    area: RECT,
    /// Source surface, source rectangle and destination rectangle.
    samples: std::vec::IntoIter<(u32, RECT, RECT)>,
}

/// `VideoProcessBlt(this, target, params, samples, count, complete)`, or
/// `None` when a surface is not of this front or the arguments do not read.
pub fn process(env: &mut Env<'_>) -> Option<Outcome> {
    let target = env.arg(1);
    let params = env.arg(2);
    let samples = env.arg(3);
    let count = env.arg(4);
    let device = env.with_service_env(|env| device_of(env, target))?;
    let area = GuestPtr::<RECT>::new(params.checked_add(TARGET_RECT)?)
        .read(env.cpu)
        .ok()?;
    let [cr, cb, y, alpha] = GuestPtr::<[u16; 4]>::new(params.checked_add(BACKGROUND)?)
        .read(env.cpu)
        .ok()?;
    if alpha != 0xffff {
        return Some(Outcome::Return(E_INVALIDARG));
    }
    let mut parts = Vec::new();
    for index in 0..count {
        let sample = samples.checked_add(index.checked_mul(SAMPLE_SIZE)?)?;
        let rect = |env: &Env<'_>, at| {
            GuestPtr::<RECT>::new(sample.checked_add(at)?)
                .read(env.cpu)
                .ok()
        };
        let surface = env.cpu.read_u32(sample.checked_add(SAMPLE_SURFACE)?).ok()?;
        let source = rect(env, SAMPLE_SOURCE)?;
        let destination = rect(env, SAMPLE_DESTINATION)?;
        env.with_service_env(|env| device_of(env, surface))?;
        if intersects(area, destination) {
            parts.push((surface, source, destination));
        }
    }
    let blit = Blit {
        device,
        target,
        area,
        samples: parts.into_iter(),
    };
    Some(crate::run_service_with(env, move |env| {
        let filled = super::stretch::fill(
            env,
            blit.device,
            blit.target,
            Some(area),
            background(y, cb, cr),
        );
        draw(env, filled, blit)
    }))
}

/// Draws the remaining samples after `outcome`. A step that fails leaves its
/// area as it was and has reported why; the blit goes on, as Wine's does.
fn draw(env: &mut ServiceEnv<'_>, mut outcome: ServiceOutcome, mut blit: Blit) -> ServiceOutcome {
    loop {
        match outcome {
            ServiceOutcome::Return(_) => {}
            ServiceOutcome::Block {
                wait,
                then,
                allow_time_skip,
            } => {
                return ServiceOutcome::Block {
                    wait,
                    allow_time_skip,
                    then: Box::new(move |env, resume| {
                        let outcome = then(env, resume);
                        draw(env, outcome, blit)
                    }),
                };
            }
            other => return other,
        }
        let Some((source, from, to)) = blit.samples.next() else {
            return ServiceOutcome::Return(0);
        };
        outcome = super::stretch::copy(
            env,
            blit.device,
            (source, Some(from)),
            (blit.target, Some(to)),
            POINT_FILTER,
            super::stretch::Scaler::Video(blit.area),
        );
    }
}

fn device_of(env: &ServiceEnv<'_>, surface: u32) -> Option<u32> {
    let owner = resources::resource(env, surface)
        .filter(|resource| resource.kind == resources::Kind::Surface)?
        .device;
    match com(env).get_identity(&env.services.objects, owner) {
        Some(Payload::Device(device)) => Some(device.pointer),
        _ => None,
    }
}

fn intersects(a: RECT, b: RECT) -> bool {
    a.left.max(b.left) < a.right.min(b.right) && a.top.max(b.top) < a.bottom.min(b.bottom)
}

/// The XRGB color of a studio-range YCbCr background, whose components are in
/// the high bytes.
fn background(y: u16, cb: u16, cr: u16) -> u32 {
    let y = 255.0 * (f32::from(y >> 8) - 16.0) / 219.0;
    let cb = 255.0 * (f32::from(cb >> 8) - 128.0) / 224.0;
    let cr = 255.0 * (f32::from(cr >> 8) - 128.0) / 224.0;
    // The conversion saturates, so out-of-range colors stay in gamut.
    let byte = |value: f32| u32::from(value as u8);
    0xff00_0000
        | byte(y + 1.402 * cr) << 16
        | byte(y - 0.344 * cb - 0.714 * cr) << 8
        | byte(y + 1.772 * cb)
}

#[cfg(test)]
mod tests;
