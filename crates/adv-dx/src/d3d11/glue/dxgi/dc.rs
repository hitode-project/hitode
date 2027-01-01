use super::*;
use crate::d3d11::desc::Misc;
use crate::interop::{DcSurface, MemoryDc};
use adv_device::surface::{Access, PixelFormat};

pub(in crate::d3d11::glue) fn get_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    discard: bool,
    finish: impl FnOnce(&mut ServiceEnv<'_>, Result<u32, Error>) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    let result = (|| {
        let provider = *env
            .ext
            .try_get::<MemoryDc>()
            .ok_or(dxgi::Error::Unavailable)?;
        let (pointer, resource) = surface(env, this)?;
        let table = table(env);
        if *table
            .get_mut(&mut env.services.objects, pointer)
            .unwrap()
            .dc()
            .unwrap()
            != 0
        {
            return Err(dxgi::Error::InvalidCall.into());
        }
        let backing = gpu::backing(env, pointer, resource)?;
        let text = gpu::shadow_text(env, pointer, 0);
        let storage = table
            .get_mut(&mut env.services.objects, pointer)
            .unwrap()
            .mapping()
            .unwrap();
        let base = storage.pointer();
        let access = if discard { Access::Write } else { Access::Read };
        let mapped = storage.cpu_access(0, access, |layout, slice, parts| {
            if !discard {
                let _ = gpu::download(
                    env.ext,
                    env.vm.mem_mut(),
                    &backing,
                    resource,
                    0,
                    gpu::Shadow {
                        base,
                        layout,
                        slice,
                        text,
                    },
                    parts,
                )?;
            }
            Ok::<_, Error>(())
        })?;
        let image = dc_surface(resource, base, mapped.row_pitch);
        table.add_ref(&mut env.services.objects, pointer)?;
        *table
            .get_mut(&mut env.services.objects, pointer)
            .unwrap()
            .dc()
            .unwrap() = u32::MAX;
        Ok((provider, pointer, image))
    })();
    match result {
        Ok((provider, pointer, image)) => (provider.create)(
            env,
            image,
            Box::new(move |env, result| {
                let table = table(env);
                let lease = table
                    .get_mut(&mut env.services.objects, pointer)
                    .unwrap()
                    .dc()
                    .unwrap();
                match result {
                    Ok(dc) => {
                        *lease = dc;
                        finish(env, Ok(dc))
                    }
                    Err(_) => {
                        *lease = 0;
                        let mut released = table.release(&mut env.services.objects, pointer);
                        released.references = dxgi::Error::OutOfMemory.hresult();
                        retire(env, released)
                    }
                }
            }),
        ),
        Err(error) => ServiceOutcome::Return(Error::hresult(error)),
    }
}

pub(super) fn get(env: &mut Env<'_>) -> Outcome {
    let (this, discard, out) = (env.arg(0), env.arg(1) != 0, env.arg(2));
    crate::run_service_with(env, |env| {
        if env.ext.try_get::<MemoryDc>().is_none() {
            return ServiceOutcome::Return(dxgi::Error::Unavailable.hresult());
        }
        if let Err(error) = write(env, out, 0u32) {
            return ServiceOutcome::Return(error.hresult());
        }
        get_op(env, this, discard, move |env, result| {
            call(result.and_then(|dc| write(env, out, dc)))
        })
    })
}

pub(in crate::d3d11::glue) fn release_op(env: &mut ServiceEnv<'_>, this: u32) -> ServiceOutcome {
    let result = (|| {
        let provider = *env
            .ext
            .try_get::<MemoryDc>()
            .ok_or(dxgi::Error::Unavailable)?;
        let (pointer, resource) = surface(env, this)?;
        let table = table(env);
        let object = table.get_mut(&mut env.services.objects, pointer).unwrap();
        let dc = *object.dc().unwrap();
        if matches!(dc, 0 | u32::MAX) {
            return Err(dxgi::Error::InvalidCall.into());
        }
        let storage = object.mapping().unwrap();
        let image = dc_surface(resource, storage.pointer(), storage.layout(0).row_pitch());
        Ok((provider, pointer, dc, resource, image))
    })();
    let (provider, pointer, dc, resource, image) = match result {
        Ok(parts) => parts,
        Err(error) => return ServiceOutcome::Return(Error::hresult(error)),
    };
    (provider.flush)(
        env,
        dc,
        image,
        Box::new(move |env, result| {
            // Another ReleaseDC may have completed while GdiFlush ran.
            let Some(lease) = table(env)
                .get_mut(&mut env.services.objects, pointer)
                .and_then(|object| object.dc())
                .filter(|lease| **lease == dc && result.is_ok())
            else {
                return ServiceOutcome::Return(dxgi::Error::InvalidCall.hresult());
            };
            *lease = u32::MAX;
            (provider.release)(
                env,
                dc,
                Box::new(move |env, result| {
                    let table = table(env);
                    *table
                        .get_mut(&mut env.services.objects, pointer)
                        .unwrap()
                        .dc()
                        .unwrap() = 0;
                    let result = result
                        .map_err(|_| Error::Dxgi(dxgi::Error::InvalidCall))
                        .and_then(|()| {
                            let backing = gpu::backing(env, pointer, resource)?;
                            let storage = table
                                .get_mut(&mut env.services.objects, pointer)
                                .unwrap()
                                .mapping()
                                .unwrap();
                            storage.cpu_access(0, Access::Write, |_, _, _| Ok::<_, Error>(()))?;
                            gpu::staging_access(env, pointer, resource, 0, &backing, Access::Read)
                        });
                    let mut released = table.release(&mut env.services.objects, pointer);
                    released.references = result.map_or_else(Error::hresult, |()| 0);
                    retire(env, released)
                }),
            )
        }),
    )
}

pub(super) fn release(env: &mut Env<'_>) -> Outcome {
    let this = env.arg(0);
    crate::run_service_with(env, |env| release_op(env, this))
}

fn surface(env: &ServiceEnv<'_>, this: u32) -> Result<(u32, Resource), Error> {
    let table = table(env);
    let pointer = table
        .canonical(&env.services.objects, this)
        .ok_or(Error::InvalidArgument)?;
    let resource = ops::object(env, table, pointer)?
        .resource()
        .ok_or(Error::InvalidArgument)?;
    if !resource.misc().contains(Misc::GDI_COMPATIBLE) {
        return Err(dxgi::Error::InvalidCall.into());
    }
    Ok((pointer, resource))
}

fn dc_surface(resource: Resource, pixels: u64, pitch: u32) -> DcSurface {
    let Resource::Texture(texture) = resource else {
        unreachable!()
    };
    let [width, height, _] = texture.extent(0);
    DcSurface {
        surface: None,
        pixels,
        width,
        height,
        pitch,
        format: PixelFormat::Bgra32,
    }
}
