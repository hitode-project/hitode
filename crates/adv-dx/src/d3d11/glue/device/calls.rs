//! Device semantics beneath their entries.
//!
//! An entry decodes its convention's arguments and moves the caller's memory;
//! each call here takes decoded values and returns the object it made. Creators
//! run inside [`output`], which publishes the object to its caller.
use super::*;

/// What a creation request settled on before anything was made for it.
pub struct Selection {
    pub level: FeatureLevel,
    /// Non-zero when the caller only asked which level it would get.
    pub status: u32,
    report: Arc<Report>,
    adapter: crate::dxgi::caps::Adapter,
}

/// A device and its immediate context, each holding the caller's reference.
pub struct Created {
    pub device: u32,
    pub context: u32,
}

/// Decode `D3D_DRIVER_TYPE`, which is settled before the level array is read.
pub fn driver(env: &ServiceEnv<'_>, raw: u32) -> Result<Driver, Error> {
    if env.ext.get::<State>().force_d3d9 {
        return Err(crate::d3d11::caps::Error::Unsupported.into());
    }
    Ok(match raw {
        0 => Driver::Unknown,
        1 => Driver::Hardware,
        2 => Driver::Reference,
        3 => Driver::Null,
        4 => Driver::Software,
        5 => Driver::Warp,
        _ => return Err(Error::InvalidArgument),
    })
}

/// Choose a level and adapter. `core` applies D3D10CoreCreateDevice's rules.
pub fn select(
    env: &ServiceEnv<'_>,
    adapter: u32,
    request: DeviceRequest<'_>,
    core: bool,
) -> Result<Selection, Error> {
    let devices = &env.ext.get::<State>().devices;
    let maximum = devices
        .reports
        .iter()
        .rev()
        .flatten()
        .next()
        .map(|report| report.level);
    let choice = if core {
        request.choose_core(maximum)?
    } else {
        request.choose(maximum)?
    };
    let report = devices.reports[choice.level.column()]
        .clone()
        .ok_or(crate::d3d11::caps::Error::Unsupported)?;
    let adapter = match choice.adapter {
        DeviceAdapter::Explicit => crate::dxgi::adapter_kind(env, adapter)?,
        DeviceAdapter::Hardware => crate::dxgi::caps::Adapter::Hardware,
        DeviceAdapter::Software => crate::dxgi::caps::Adapter::Software,
        DeviceAdapter::Null => crate::dxgi::caps::Adapter::Null,
    };
    Ok(Selection {
        level: choice.level,
        status: choice.status,
        report,
        adapter,
    })
}

pub fn create(
    env: &mut ServiceEnv<'_>,
    selection: Selection,
    flags: u32,
) -> Result<Created, Error> {
    let device = alloc(env, FACE.0)?;
    let table = table(env);
    if let Err(error) = table.attach_device(&mut env.services.objects, device, selection.report) {
        free(env, device);
        return Err(error.into());
    }
    let context = (|| {
        dxgi::attach_device_face(env, device, selection.adapter)?;
        attach_multithread(env, device, flags)?;
        if flags & d3d10::CREATE_FLAGS != 0 {
            d3d10::attach_device(env, device)?;
        }
        attach_context(env, device, flags)
    })();
    match context {
        Ok(context) => Ok(Created { device, context }),
        Err(error) => {
            drop_reference(env, device);
            Err(error)
        }
    }
}

/// Release a reference its caller never received. No guest code has reached
/// what dies with it, so the one interface that can hold, a device's adapter,
/// is released here and not by a guest call.
pub fn drop_reference(env: &mut ServiceEnv<'_>, pointer: u32) {
    let released = table(env).release(&mut env.services.objects, pointer);
    let (adapters, interfaces64) = reclaim(env, released);
    debug_assert!(interfaces64.is_empty());
    for adapter in adapters {
        crate::dxgi::release_device_adapter(env, adapter);
    }
}

fn attach_context(env: &mut ServiceEnv<'_>, device: u32, flags: u32) -> Result<u32, Error> {
    let table = table(env);
    let context = alloc(env, context::FACE.0)?;
    if let Err(error) = table.attach_context(&mut env.services.objects, context, device) {
        free(env, context);
        return Err(error.into());
    }
    if let Err(error) = table.retain_bound(&mut env.services.objects, context) {
        drop_reference(env, context);
        return Err(error.into());
    }
    let state = ops::object_mut(env, table, device)?
        .device_state_mut()
        .unwrap();
    state.immediate = context;
    state.flags = flags;
    Ok(context)
}

fn attach_multithread(env: &mut ServiceEnv<'_>, device: u32, flags: u32) -> Result<(), Error> {
    use adv_abi::gfx_iids::{IID_ID3D10MULTITHREAD, IID_ID3D11MULTITHREAD};
    let iids = [IID_ID3D11MULTITHREAD, IID_ID3D10MULTITHREAD];
    attach_face(env, device, MULTITHREAD.0, &iids)?;
    let handle = env.services.objects.insert(adv_machine::Object::Mutex {
        owner: None,
        recursion: 0,
    });
    if handle == 0 {
        return Err(ObjectError::Exhausted.into());
    }
    let state = table(env)
        .get_mut(&mut env.services.objects, device)
        .unwrap()
        .device_state_mut()
        .unwrap();
    state.thread_lock = handle;
    state.multithreaded = flags & 1 == 0;
    Ok(())
}

pub fn report<'a>(env: &'a ServiceEnv<'_>, device: u32) -> Result<&'a Report, Error> {
    ops::object(env, table(env), device)?
        .report()
        .ok_or(Error::InvalidArgument)
}

pub fn state<'a>(
    env: &'a ServiceEnv<'_>,
    device: u32,
) -> Result<&'a crate::d3d11::object::Device, Error> {
    ops::object(env, table(env), device)?
        .device_state()
        .ok_or(Error::InvalidArgument)
}

fn state_mut<'a>(
    env: &'a mut ServiceEnv<'_>,
    device: u32,
) -> Result<&'a mut crate::d3d11::object::Device, Error> {
    ops::object_mut(env, table(env), device)?
        .device_state_mut()
        .ok_or(Error::InvalidArgument)
}

/// How a caller laid out one subresource of initial data.
pub struct Source {
    row: u32,
    rows: u32,
    depth: u32,
    pitch: u32,
    slice: u32,
    /// Bytes the caller must provide.
    pub bytes: u32,
}

impl Source {
    pub fn new(
        resource: Resource,
        subresource: u32,
        row_pitch: u32,
        slice_pitch: u32,
    ) -> Result<Self, Error> {
        let (row, rows, depth) = match resource {
            Resource::Buffer(buffer) => (buffer.size(), 1, 1),
            Resource::Texture(texture) => {
                let [width, height, depth] = texture.extent(subresource % texture.levels());
                let format = texture.format();
                (
                    width.div_ceil(u32::from(format.alignment[0]))
                        * u32::from(format.aligned_unit_bytes),
                    height.div_ceil(u32::from(format.alignment[1])),
                    depth,
                )
            }
        };
        let pitch = if rows == 1 { row } else { row_pitch };
        let last_row = pitch
            .checked_mul(rows - 1)
            .and_then(|bytes| bytes.checked_add(row))
            .ok_or(Error::InvalidArgument)?;
        let slice = if depth == 1 { last_row } else { slice_pitch };
        if pitch < row || slice < last_row {
            return Err(Error::InvalidArgument);
        }
        let bytes = slice
            .checked_mul(depth - 1)
            .and_then(|bytes| bytes.checked_add(last_row))
            .ok_or(Error::InvalidArgument)?;
        Ok(Self {
            row,
            rows,
            depth,
            pitch,
            slice,
            bytes,
        })
    }

    /// Drop the caller's padding from the [`bytes`](Self::bytes) it provided.
    pub fn pack(&self, source: &[u8]) -> Vec<u8> {
        let row = self.row as usize;
        let mut packed = Vec::with_capacity(row * self.rows as usize * self.depth as usize);
        for z in 0..self.depth {
            for y in 0..self.rows {
                let start = (z * self.slice + y * self.pitch) as usize;
                packed.extend_from_slice(&source[start..start + row]);
            }
        }
        packed
    }
}

/// Create a resource holding packed `data`, one entry per subresource or none.
pub fn resource(
    env: &mut ServiceEnv<'_>,
    device: u32,
    resource: Resource,
    data: Vec<Vec<u8>>,
) -> Result<u32, Error> {
    let pointer = attach_resource(env, device, resource)?;
    let object = table(env)
        .get_mut(&mut env.services.objects, pointer)
        .unwrap();
    if let Some(storage) = object.mapping() {
        for (subresource, bytes) in data.iter().enumerate() {
            storage.initialize(subresource as u32, bytes, |address, data| {
                env.vm
                    .mem_mut()
                    .write(address, data)
                    .map_err(|_| Error::InvalidArgument)
            })?;
        }
    } else {
        object.set_initial_data(data);
    }
    Ok(pointer)
}

pub fn input_layout(
    env: &mut ServiceEnv<'_>,
    device: u32,
    layout: InputLayout,
) -> Result<u32, Error> {
    let pointer = alloc(env, "ID3D11InputLayout")?;
    if let Err(error) =
        table(env).attach_input_layout(&mut env.services.objects, pointer, device, layout)
    {
        free(env, pointer);
        return Err(error.into());
    }
    Ok(pointer)
}

/// The resource of `device` a view names, settled before its description is read.
pub fn viewed(env: &ServiceEnv<'_>, device: u32, resource: u32) -> Result<(u32, Resource), Error> {
    let resource = table(env)
        .canonical(&env.services.objects, resource)
        .ok_or(Error::InvalidArgument)?;
    let object = ops::object(env, table(env), resource)?;
    if object.device() != Some(device) {
        return Err(Error::InvalidArgument);
    }
    Ok((resource, object.resource().ok_or(Error::InvalidArgument)?))
}

pub fn validate_linkage(env: &ServiceEnv<'_>, device: u32, linkage: u32) -> Result<(), Error> {
    if linkage != 0
        && !table(env)
            .get(&env.services.objects, linkage)
            .is_some_and(|object| {
                object.device() == Some(device) && object.class_linkage().is_some()
            })
    {
        return Err(Error::InvalidArgument);
    }
    Ok(())
}

pub fn shader(
    env: &mut ServiceEnv<'_>,
    device: u32,
    face: &'static str,
    shader: Shader,
    linkage: u32,
) -> Result<u32, Error> {
    let pointer = alloc(env, face)?;
    if let Err(error) =
        table(env).attach_shader(&mut env.services.objects, pointer, device, shader, linkage)
    {
        free(env, pointer);
        return Err(error.into());
    }
    Ok(pointer)
}

pub fn query(
    env: &mut ServiceEnv<'_>,
    device: u32,
    face: &'static str,
    query: Query,
) -> Result<u32, Error> {
    let pointer = alloc(env, face)?;
    if let Err(error) = table(env).attach_query(&mut env.services.objects, pointer, device, query) {
        free(env, pointer);
        return Err(error.into());
    }
    Ok(pointer)
}

pub fn removed_reason(env: &mut ServiceEnv<'_>, device: u32) -> Result<(), Error> {
    state(env, device)?;
    #[cfg(feature = "gpu")]
    gpu::check(env.ext)?;
    Ok(())
}

pub fn set_exception_mode(env: &mut ServiceEnv<'_>, device: u32, flags: u32) -> Result<(), Error> {
    if flags & !1 != 0 {
        return Err(Error::InvalidArgument);
    }
    state_mut(env, device)?.exception_mode = flags;
    Ok(())
}

/// Take the lock an application holds across several calls.
pub fn enter(env: &ServiceEnv<'_>, device: u32) -> ServiceOutcome {
    match state(env, device) {
        Ok(state) => ServiceOutcome::block(
            adv_machine::Wait::Object {
                handle: state.thread_lock,
                deadline: None,
            },
            |_, _| ServiceOutcome::Return(0),
        ),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

pub fn leave(env: &mut ServiceEnv<'_>, device: u32) -> Result<(), Error> {
    let mutex = state(env, device)?.thread_lock;
    if matches!(env.services.objects.get(mutex), Some(adv_machine::Object::Mutex { owner: Some(owner), .. }) if *owner == env.context)
    {
        env.services.release_mutex(mutex);
    }
    Ok(())
}

/// Set whether the device locks itself, returning whether it did.
pub fn set_protected(env: &mut ServiceEnv<'_>, device: u32, value: bool) -> Result<bool, Error> {
    let state = state_mut(env, device)?;
    Ok(std::mem::replace(&mut state.multithreaded, value))
}

#[cfg(test)]
mod tests;
