use super::*;
use crate::record::List;
use adv_abi::types::D3D11_BOX;
use bindings::{groups, owned, state, state_mut};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub(in crate::d3d11) struct Recording {
    list: List<Operation>,
    mappings: BTreeMap<u32, Mapping>,
    queries: BTreeSet<u32>,
    open_queries: BTreeSet<u32>,
    pub references: BTreeSet<u32>,
}

enum Operation {
    Call(Command),
    Update {
        resource: u32,
        subresource: u32,
        area: Option<D3D11_BOX>,
        bytes: Vec<u8>,
    },
    ResetCounters(Vec<(u32, u32)>),
    Write {
        resource: u32,
        subresource: u32,
        bytes: Vec<u8>,
    },
}

struct Mapping {
    storage: map::Storage,
    mapped: Option<u32>,
    /// Whether the list has contents of the storage, which a map can add to.
    recorded: bool,
}

struct Command {
    method: &'static str,
    arguments: Box<[u32]>,
    data: Vec<(usize, Vec<u8>)>,
    state: Option<Snapshot>,
}

pub(in crate::d3d11::glue::context) fn record(
    env: &mut Env<'_>,
    method: &'static str,
) -> Result<(), Error> {
    if method == "flush" {
        return Ok(());
    }
    let context = env.arg(0);
    let function = env.sys.thunks.get(env.thunk).f;
    let arguments: Vec<u32> = (0..u32::from(function.conv.argc()))
        .map(|i| env.arg(i))
        .collect();
    env.with_service_env(|env| {
        if method == "update_resource" {
            return record_update_win32(env, context, &arguments);
        }
        let mut data = Vec::new();
        let mut capture = |slot: usize, bytes: u32| -> Result<(), Error> {
            let pointer = arguments[slot];
            if pointer != 0 && bytes != 0 {
                data.push((slot, array(env, pointer, bytes)?));
            }
            Ok(())
        };
        match method {
            "copy_region" => capture(8, size_of::<D3D11_BOX>() as u32)?,
            "clear_color" | "clear_uav_uint" | "clear_uav_float" => capture(2, 16)?,
            "clear_view" => {
                capture(2, 16)?;
                let bytes = arguments[4]
                    .checked_mul(size_of::<RECT>() as u32)
                    .ok_or(Error::InvalidArgument)?;
                capture(3, bytes)?;
            }
            _ => (),
        }
        record_args(env, context, method, arguments, data)
    })
}

fn record_update_win32(
    env: &mut ServiceEnv<'_>,
    context: u32,
    arguments: &[u32],
) -> Result<(), Error> {
    let resource_ptr = arguments[1];
    let subresource = arguments[2];
    let area = (arguments[3] != 0)
        .then(|| read::<D3D11_BOX>(env, arguments[3]))
        .transpose()?;
    let Some(update) = gpu::Update::new(env, context, (resource_ptr, subresource), area)? else {
        return Ok(());
    };
    let [row, rows, slices] = update.layout();
    let row_pitch = if rows == 1 {
        row
    } else {
        u64::from(arguments[5])
    };
    let slice_pitch = if slices == 1 {
        row_pitch.saturating_mul(rows - 1).saturating_add(row)
    } else {
        u64::from(arguments[6])
    };
    let mut bytes = vec![0u8; (row * rows * slices) as usize];
    for z in 0..slices {
        for y in 0..rows {
            let src = u64::from(arguments[4])
                .checked_add(z * slice_pitch + y * row_pitch)
                .ok_or(Error::InvalidArgument)?;
            let dst = ((z * rows + y) * row) as usize;
            read_bytes_into(env, src, &mut bytes[dst..dst + row as usize])?;
        }
    }
    record_update(env, context, (resource_ptr, subresource), area, bytes)
}

/// Record a deferred-context command with pre-decoded arguments and captured
/// pointer payloads.
pub(in crate::d3d11::glue::context) fn record_args(
    env: &mut ServiceEnv<'_>,
    context: u32,
    method: &'static str,
    arguments: Vec<u32>,
    data: Vec<(usize, Vec<u8>)>,
) -> Result<(), Error> {
    if method == "flush" {
        return Ok(());
    }
    let mut command = Command {
        method,
        arguments: arguments.into(),
        data,
        state: None,
    };
    let mut references = BTreeSet::new();
    let objects: &[usize] = match method {
        "copy_region" => &[1, 6],
        "copy_resource" => &[1, 2],
        "resolve" | "copy_structure_count" => &[1, 3],
        "clear_color"
        | "clear_uav_uint"
        | "clear_uav_float"
        | "clear_view"
        | "clear_depth"
        | "generate_mips"
        | "begin_query"
        | "end_query"
        | "set_min_lod"
        | "draw_indirect"
        | "draw_indexed_indirect"
        | "dispatch_indirect" => &[1],
        _ => &[],
    };
    for &slot in objects {
        let pointer = command.arguments[slot];
        owned(env, context, pointer).ok_or(Error::InvalidArgument)?;
        references.insert(pointer);
    }
    if matches!(method, "begin_query" | "end_query") {
        let pointer = command.arguments[1];
        let query = owned(env, context, pointer)
            .and_then(Object::query)
            .ok_or(Error::InvalidArgument)?;
        let begin = method == "begin_query";
        let range = !matches!(
            query.kind,
            crate::d3d11::object::query::Kind::Event | crate::d3d11::object::query::Kind::Timestamp
        );
        let recording = recording_mut(env, context);
        recording.queries.insert(pointer);
        if begin && range {
            recording.open_queries.insert(pointer);
        } else if !begin {
            recording.open_queries.remove(&pointer);
        }
    }
    if method.starts_with("draw") || method.starts_with("dispatch") {
        command.state = Some(state(env, context)?.snapshot());
    }
    retain(env, context, references)?;
    recording_mut(env, context)
        .list
        .push(Operation::Call(command));
    Ok(())
}

/// Record an `UpdateSubresource` with packed pixels read already.
pub(in crate::d3d11::glue::context) fn record_update(
    env: &mut ServiceEnv<'_>,
    context: u32,
    (resource, subresource): (u32, u32),
    area: Option<D3D11_BOX>,
    bytes: Vec<u8>,
) -> Result<(), Error> {
    retain_binding(env, context, resource)?;
    recording_mut(env, context).list.push(Operation::Update {
        resource,
        subresource,
        area,
        bytes,
    });
    Ok(())
}

impl Command {
    fn payload<T: Pod>(&self, slot: usize) -> Option<T> {
        self.data
            .iter()
            .find(|(s, _)| *s == slot)
            .map(|(_, bytes)| bytemuck::pod_read_unaligned(bytes))
    }

    fn payload_slice<T: Pod>(&self, slot: usize) -> Vec<T> {
        self.data
            .iter()
            .find(|(s, _)| *s == slot)
            .map(|(_, bytes)| {
                bytes
                    .chunks_exact(size_of::<T>())
                    .map(bytemuck::pod_read_unaligned)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn run(&self, env: &mut ServiceEnv<'_>, context: u32) -> Result<(), Error> {
        let previous = self.state.as_ref().map(|snapshot| {
            state_mut(env, context)
                .ok()
                .unwrap()
                .replace_groups(snapshot.clone())
        });
        let a = &self.arguments;
        let result = with_context(env, context, |env| match self.method {
            "draw" => gpu::draw_args(env, a[1], a[2]),
            "draw_indexed" => gpu::draw_indexed_args(env, a[1], a[2], a[3] as i32),
            "draw_instanced" => gpu::draw_instanced_args(env, a[1], a[2], a[3], a[4]),
            "draw_indexed_instanced" => {
                gpu::draw_indexed_instanced_args(env, a[1], a[2], a[3], a[4] as i32, a[5])
            }
            "draw_indirect" => gpu::draw_indirect_args(env, a[1], a[2]),
            "draw_indexed_indirect" => gpu::draw_indexed_indirect_args(env, a[1], a[2]),
            "draw_auto" => gpu::draw_auto_args(env),
            "dispatch" => gpu::dispatch_args(env, a[1], a[2], a[3]),
            "dispatch_indirect" => gpu::dispatch_indirect_args(env, a[1], a[2]),
            "copy_resource" => gpu::copy_resource_args(env, a[1], a[2]),
            "copy_region" => gpu::copy_region_args(
                env,
                a[1],
                a[2],
                [a[3], a[4], a[5]],
                a[6],
                a[7],
                self.payload::<D3D11_BOX>(8),
            ),
            "clear_color" => {
                let color = self.payload::<[f32; 4]>(2).unwrap_or([0.0; 4]);
                gpu::clear_color_args(env, a[1], color)
            }
            "clear_depth" => gpu::clear_depth_args(env, a[1], a[2], a[3], a[4]),
            "clear_uav_uint" => {
                let values = self.payload::<[u32; 4]>(2).unwrap_or([0; 4]);
                gpu::clear_uav_args(env, a[1], values, true)
            }
            "clear_uav_float" => {
                let values = self.payload::<[u32; 4]>(2).unwrap_or([0; 4]);
                gpu::clear_uav_args(env, a[1], values, false)
            }
            "clear_view" => {
                let color = self.payload::<[f32; 4]>(2).unwrap_or([0.0; 4]);
                let rects = self.payload_slice::<RECT>(3);
                gpu::clear_view_args(env, a[1], color, &rects)
            }
            "resolve" => gpu::resolve_args(env, a[1], a[2], a[3], a[4], a[5]),
            "generate_mips" => gpu::generate_mips_args(env, a[1]),
            "copy_structure_count" => gpu::copy_structure_count_args(env, a[1], a[2], a[3]),
            "begin_query" => gpu::begin_query_args(env, a[1]),
            "end_query" => gpu::end_query_args(env, a[1]),
            "set_min_lod" => bindings::set_min_lod(env, context, a[1], f32::from_bits(a[2])),
            _ => Err(Error::InvalidArgument),
        });
        if let Some(previous) = previous {
            state_mut(env, context)
                .ok()
                .unwrap()
                .replace_groups(previous);
        }
        result
    }
}

fn recording_mut<'a>(env: &'a mut ServiceEnv<'_>, context: u32) -> &'a mut Recording {
    table(env)
        .get_mut(&mut env.services.objects, context)
        .unwrap()
        .context_data_mut()
        .unwrap()
        .deferred
        .as_mut()
        .map(|list| &mut list.recording)
        .unwrap()
}

fn retain(env: &mut ServiceEnv<'_>, context: u32, references: BTreeSet<u32>) -> Result<(), Error> {
    for pointer in references {
        retain_binding(env, context, pointer)?;
    }
    Ok(())
}

pub(in crate::d3d11::glue::context) fn retain_binding(
    env: &mut ServiceEnv<'_>,
    context: u32,
    pointer: u32,
) -> Result<(), Error> {
    if !recording_mut(env, context).references.contains(&pointer) {
        table(env).retain_bound(&mut env.services.objects, pointer)?;
        recording_mut(env, context).references.insert(pointer);
    }
    Ok(())
}

pub(in crate::d3d11::glue::context) fn retain_current_bindings(
    env: &mut ServiceEnv<'_>,
    context: u32,
) -> Result<(), Error> {
    let mut references = BTreeSet::new();
    groups(env, context)?.for_each_binding(|pointer| {
        references.insert(pointer);
    });
    retain(env, context, references)
}

pub(in crate::d3d11::glue::context) fn replay(
    env: &mut ServiceEnv<'_>,
    context: u32,
    pointer: u32,
) -> Result<(), Error> {
    let list = owned(env, context, pointer)
        .unwrap()
        .command_list()
        .unwrap();
    if current(env, context).is_some() {
        let commands = list.recording.list.clone();
        let references = list.recording.references.clone();
        let queries = list.recording.queries.clone();
        if !recording_mut(env, context)
            .open_queries
            .is_disjoint(&queries)
        {
            return Ok(());
        }
        retain(env, context, references)?;
        let recording = recording_mut(env, context);
        recording.queries.extend(queries);
        recording.list.splice(&commands);
    } else {
        if list.recording.queries.iter().any(|&pointer| {
            owned(env, context, pointer)
                .and_then(Object::query)
                .is_some_and(|query| query.active.is_some())
        }) {
            return Ok(());
        }
        let commands = list.recording.list.clone();
        for operation in commands.iter() {
            match operation {
                Operation::Call(command) => command.run(env, context)?,
                Operation::Update {
                    resource,
                    subresource,
                    area,
                    bytes,
                } => {
                    gpu::update_packed(env, context, (*resource, *subresource), *area, bytes)?;
                }
                Operation::ResetCounters(counters) => {
                    gpu::reset_counter_values(env, context, counters.iter().copied())?
                }
                Operation::Write {
                    resource,
                    subresource,
                    bytes,
                } => {
                    gpu::write_dynamic(env, *resource, *subresource, bytes)?;
                }
            }
        }
    }
    Ok(())
}

pub(in crate::d3d11::glue::context) fn record_counters(
    env: &mut ServiceEnv<'_>,
    context: u32,
    counters: impl Iterator<Item = (u32, u32)>,
) -> Result<(), Error> {
    let counters: Vec<_> = counters
        .filter(|&(pointer, value)| {
            value != u32::MAX
                && owned(env, context, pointer)
                    .and_then(Object::view)
                    .is_some_and(|(_, view)| view.has_counter())
        })
        .collect();
    if !counters.is_empty() {
        let references = counters.iter().map(|(pointer, _)| *pointer).collect();
        retain(env, context, references)?;
        recording_mut(env, context)
            .list
            .push(Operation::ResetCounters(counters));
    }
    Ok(())
}

impl Recording {
    pub(in crate::d3d11) fn release_mappings(&mut self) -> impl Iterator<Item = u64> + use<> {
        std::mem::take(&mut self.mappings)
            .into_values()
            .map(|mapping| mapping.storage.allocation())
    }
}

pub(in crate::d3d11::glue::context) fn map_resource(
    env: &mut ServiceEnv<'_>,
    context: u32,
    pointer: u32,
    subresource: u32,
    mode: u32,
    flags: u32,
) -> Result<map::MappedSubresource, Error> {
    let resource = owned(env, context, pointer)
        .and_then(Object::resource)
        .ok_or(Error::InvalidArgument)?;
    if !matches!(
        map::Map::admit(resource, subresource, mode, flags)?,
        map::Map::Dynamic
    ) {
        return Err(Error::InvalidArgument);
    }
    if !recording_mut(env, context).mappings.contains_key(&pointer) {
        if mode != 4 {
            return Err(Error::InitialDiscardRequired);
        }
        let layouts = map::Layouts::new(resource, NonZeroU32::new(128).unwrap())
            .ok_or(ObjectError::Exhausted)?;
        let (address, reused) = alloc_storage(env, layouts.size()).ok_or(ObjectError::Exhausted)?;
        if reused {
            let _ = env.vm.mem_mut().fill(address, 0, layouts.size() as usize);
        }
        if let Err(error) = retain_binding(env, context, pointer) {
            free_storage(env, address);
            return Err(error);
        }
        recording_mut(env, context).mappings.insert(
            pointer,
            Mapping {
                storage: layouts.attach(address),
                mapped: None,
                recorded: false,
            },
        );
    }
    let mapping = recording_mut(env, context)
        .mappings
        .get_mut(&pointer)
        .unwrap();
    let mapped = mapping
        .storage
        .map(subresource, mode, flags, false, |_, _, _| Ok(()))?;
    mapping.mapped = Some(subresource);
    Ok(mapped)
}

pub(in crate::d3d11::glue::context) fn unmap_resource(
    env: &mut ServiceEnv<'_>,
    context: u32,
    pointer: u32,
    subresource: u32,
) -> Result<(), Error> {
    let resource = owned(env, context, pointer)
        .and_then(Object::resource)
        .ok_or(Error::InvalidArgument)?;
    let Some(mapping) = recording_mut(env, context).mappings.get_mut(&pointer) else {
        return Ok(());
    };
    if mapping.mapped != Some(subresource) {
        return Ok(());
    }
    mapping.mapped = None;
    let layout = mapping.storage.layout(subresource);
    let base = mapping.storage.pointer();
    let depth = match resource {
        Resource::Buffer(_) => 1,
        Resource::Texture(texture) => texture.extent(subresource % texture.levels())[2],
    };
    let len = (layout.depth_pitch() * depth) as usize;
    let mut bytes = vec![0u8; len];
    read_bytes_into(env, layout.slice(base, 0), &mut bytes)?;
    let recording = recording_mut(env, context);
    if let Some(mapping) = recording.mappings.get_mut(&pointer) {
        mapping.recorded = true;
    }
    recording.list.push(Operation::Write {
        resource: pointer,
        subresource,
        bytes,
    });
    Ok(())
}

pub(super) fn finish(env: &mut ServiceEnv<'_>, context: u32) -> Result<(), Error> {
    let pending: Vec<_> = recording_mut(env, context)
        .mappings
        .iter()
        .filter_map(|(&pointer, mapping)| mapping.mapped.map(|subresource| (pointer, subresource)))
        .collect();
    for (pointer, subresource) in pending {
        unmap_resource(env, context, pointer, subresource)?;
    }
    let queries = std::mem::take(&mut recording_mut(env, context).open_queries);
    for pointer in queries {
        recording_mut(env, context)
            .list
            .push(Operation::Call(Command {
                method: "end_query",
                arguments: Box::new([0, pointer]),
                data: Vec::new(),
                state: None,
            }));
    }
    let mappings = recording_mut(env, context).release_mappings();
    for addr in mappings {
        free_storage(env, addr);
    }
    Ok(())
}
