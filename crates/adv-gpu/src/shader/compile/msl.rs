//! Metal lowering shared by the offline compiler and the Apple backend.
use super::compile_error;
use crate::pipeline::{Binding, BindingKind, Stages};
use crate::{Error, Result};
use naga::back::msl;
#[cfg(all(feature = "backend", target_vendor = "apple"))]
use std::collections::HashMap;

pub(crate) struct Options {
    pub version: (u8, u8),
    pub textures: u32,
    pub compact: bool,
    pub argument_buffers: bool,
    pub bounds: naga::proc::BoundsCheckPolicies,
    pub zero_initialize_workgroup_memory: bool,
    pub force_loop_bounding: bool,
    pub emit_int_div_checks: bool,
}
pub(crate) struct Metal {
    pub source: String,
    /// MSL function names, in entry point order.
    #[cfg(any(test, feature = "precompile"))]
    pub names: Vec<String>,
    /// Bytes of each entry's threadgroup arguments, which naga declares
    /// without indices in global variable order; encoders set the lengths.
    pub threadgroup: Vec<Vec<u32>>,
    #[cfg(all(feature = "backend", target_vendor = "apple"))]
    pub entries: Vec<MetalEntry>,
}
#[cfg(all(feature = "backend", target_vendor = "apple"))]
pub(crate) struct MetalEntry {
    pub name: String,
    pub used: Used,
    pub sizes: Option<Box<[Option<u8>]>>,
    pub remap: Option<Remap>,
}

/// The byte-size table occupies the last Metal buffer argument.
pub(crate) const SIZES: usize = 30;

/// The last ordinary buffer slot becomes the argument buffer on overflow.
pub(crate) const ARGUMENTS: usize = SIZES - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Location {
    Direct(u8),
    Argument(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Register {
    pub group: u32,
    pub slot: u32,
    pub buffer: bool,
}

#[cfg(all(feature = "backend", target_vendor = "apple"))]
pub(crate) struct Remap {
    pub registers: HashMap<Register, Location>,
    pub argument_writes: Box<[bool]>,
    pub sizes: Box<[Option<Location>]>,
}

struct Resource {
    binding: naga::ResourceBinding,
    register: Register,
    writable: bool,
}

/// Legacy indices also describe precompiled shaders. Modern shaders can reassign
/// the used buffers and spill sampled images that intersect the storage indices.
fn metal_locations(resources: &[Resource], options: &Options) -> Result<(Used, Vec<Location>)> {
    let mut used = Used::default();
    let direct = resources
        .iter()
        .map(|resource| {
            let Register {
                group,
                slot,
                buffer,
            } = resource.register;
            Ok(Location::Direct(
                used.add(group, slot, buffer, options.textures)? as u8,
            ))
        })
        .collect::<Result<Vec<_>>>();
    let fixed_images = resources
        .iter()
        .filter(|resource| resource.register.group == 3 && !resource.register.buffer)
        .enumerate()
        .all(|(ordinal, resource)| resource.register.slot as usize == ordinal);
    if !options.compact || (direct.is_ok() && fixed_images) {
        used.check_samplers()?;
        return Ok((used, direct?));
    }

    let images = resources
        .iter()
        .filter(|r| r.register.group == 3 && !r.register.buffer)
        .count();
    let Some(first_image) = 96u32.checked_sub(images as u32) else {
        return Err(Error::Invalid("Metal storage image table is full".into()));
    };
    let buffers = resources.iter().filter(|r| r.register.buffer).count();
    let image_collision = resources.iter().any(|r| {
        let Register { group, slot, .. } = r.register;
        group == 1 && (slot >= options.textures || (first_image..96).contains(&slot))
    });
    let spill = buffers > SIZES || image_collision;
    if spill && !options.argument_buffers {
        return Err(Error::Invalid(
            "Metal binding overflow requires Tier 2 argument buffers".into(),
        ));
    }

    let mut used = Used::default();
    let mut low_buffer = 0;
    let mut high_buffer = (SIZES - usize::from(spill)) as u32;
    let mut storage_image = 96;
    let mut locations = vec![Location::Direct(0); resources.len()];
    // Place constant buffers before storage buffers, which grow from the top.
    for (i, resource) in resources
        .iter()
        .enumerate()
        .filter(|(_, r)| r.register.group == 0)
        .chain(
            resources
                .iter()
                .enumerate()
                .filter(|(_, r)| r.register.group != 0),
        )
    {
        let Register {
            group,
            slot,
            buffer,
        } = resource.register;
        let index = match (group, buffer) {
            (0, true) if low_buffer < high_buffer => {
                let index = low_buffer;
                low_buffer += 1;
                Some(index)
            }
            (3, true) if low_buffer < high_buffer => {
                high_buffer -= 1;
                Some(high_buffer)
            }
            (0 | 3, true) => None,
            (3, false) => {
                storage_image -= 1;
                Some(storage_image)
            }
            (1, false) if slot >= options.textures || (first_image..96).contains(&slot) => None,
            _ => Some(slot),
        };
        locations[i] = match index {
            Some(index) => {
                match (group, buffer) {
                    (_, true) => used.buffers |= 1 << index,
                    (2, false) => used.samplers |= 1 << index,
                    _ => used.textures |= 1 << index,
                }
                Location::Direct(if group == 2 {
                    sampler_index(index)
                } else {
                    index
                } as u8)
            }
            None => Location::Argument(0),
        };
    }
    // Argument buffer ids must increase in the order the writer emits members.
    let mut id = 0;
    for location in &mut locations {
        if matches!(location, Location::Argument(_)) {
            *location = Location::Argument(id);
            id += 1;
        }
    }
    used.check_samplers()?;
    Ok((used, locations))
}

/// The one mapping from portable slots to Metal argument tables and indices.
/// Encoding calls this for admitted slots; shader creation checks the limits.
pub(crate) fn index(group: u32, slot: u32, buffer: bool) -> (usize, u32) {
    match (group, buffer) {
        (0, true) => (0, slot),
        (3, true) => (0, (SIZES as u32 - 1).wrapping_sub(slot)),
        (1, false) => (1, slot),
        (3, false) => (1, 95u32.wrapping_sub(slot)),
        (2, false) => (2, slot),
        _ => panic!("invalid Metal binding group"),
    }
}
pub(crate) fn stage_slot(stage: Stages, group: u32, slot: u32) -> u32 {
    if stage == Stages::VERTEX && group < 4 {
        let base = crate::pipeline::VERTEX_BINDING_BASES[group as usize];
        if slot >= base {
            return slot - base;
        }
    }
    slot
}

pub(crate) fn native(group: u32, slot: u32, buffer: bool, textures: u32) -> Result<(usize, u32)> {
    let limit = match (group, buffer) {
        (0 | 3, true) => SIZES as u32,
        (1, false) => textures,
        (3, false) => 96,
        (2, false) => 32,
        _ => return Err(Error::Invalid("Metal binding group".into())),
    };
    let (table, index) = index(group, slot, buffer);
    if index >= limit {
        return Err(Error::Invalid(format!(
            "Metal binding {group}:{slot} exceeds its table"
        )));
    }
    Ok((table, index))
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Used {
    pub buffers: u32,
    pub textures: u128,
    pub samplers: u32,
}
pub(crate) fn sampler_index(slot: u32) -> u32 {
    slot % 16
}
impl Used {
    pub fn check_samplers(self) -> Result<()> {
        if self.samplers as u16 & (self.samplers >> 16) as u16 != 0 {
            return Err(Error::Invalid(
                "sampler slots collide modulo 16 in one stage".into(),
            ));
        }
        Ok(())
    }
    pub fn add(&mut self, group: u32, slot: u32, buffer: bool, textures: u32) -> Result<u32> {
        let (table, index) = native(group, slot, buffer, textures)?;
        let fresh = match table {
            0 => {
                let fresh = self.buffers & 1 << index == 0;
                self.buffers |= 1 << index;
                fresh
            }
            1 => {
                let fresh = self.textures & 1 << index == 0;
                self.textures |= 1 << index;
                fresh
            }
            _ => {
                let fresh = self.samplers & 1 << index == 0;
                self.samplers |= 1 << index;
                fresh
            }
        };
        if !fresh {
            return Err(Error::Invalid(format!(
                "Metal binding {group}:{slot} shares index {index} with another kind"
            )));
        }
        Ok(if table == 2 {
            sampler_index(index)
        } else {
            index
        })
    }
    #[cfg(all(feature = "backend", target_vendor = "apple"))]
    pub fn contains(self, other: Used) -> bool {
        other.buffers & !self.buffers == 0
            && other.textures & !self.textures == 0
            && other.samplers & !self.samplers == 0
    }
}
pub(crate) fn binding_group(kind: BindingKind) -> (u32, bool) {
    match kind {
        BindingKind::UniformBuffer => (0, true),
        BindingKind::SampledImage { .. } => (1, false),
        BindingKind::Sampler { .. } => (2, false),
        BindingKind::StorageImage { .. } => (3, false),
        BindingKind::StorageBuffer { .. } => (3, true),
    }
}
pub(crate) fn metal(
    module: &naga::Module,
    info: &naga::valid::ModuleInfo,
    bindings: Option<&[Binding]>,
    options: Options,
) -> Result<Metal> {
    let mut msl_options = msl::Options {
        lang_version: options.version,
        fake_missing_bindings: false,
        bounds_check_policies: options.bounds,
        zero_initialize_workgroup_memory: options.zero_initialize_workgroup_memory,
        force_loop_bounding: options.force_loop_bounding,
        emit_int_div_checks: options.emit_int_div_checks,
        ..Default::default()
    };
    #[cfg(all(feature = "backend", target_vendor = "apple"))]
    let mut entries = Vec::new();
    let mut layouter = naga::proc::Layouter::default();
    layouter
        .update(module.to_ctx())
        .map_err(|e| compile_error("MSL", e))?;
    let mut threadgroup = Vec::new();
    for (i, ep) in module.entry_points.iter().enumerate() {
        let stage = match ep.stage {
            naga::ShaderStage::Vertex => Stages::VERTEX,
            naga::ShaderStage::Fragment => Stages::FRAGMENT,
            naga::ShaderStage::Compute => Stages::COMPUTE,
            _ => return Err(compile_error(&ep.name, "unsupported stage")),
        };
        let entry_info = info.get_entry_point(i);
        threadgroup.push(
            module
                .global_variables
                .iter()
                .filter(|&(handle, var)| {
                    var.space == naga::AddressSpace::WorkGroup && !entry_info[handle].is_empty()
                })
                .map(|(_, var)| layouter[var.ty].size.next_multiple_of(16))
                .collect(),
        );
        let mut resources = msl::EntryPointResources::default();
        let mut registers = Vec::new();
        let mut sizes = Vec::new();
        for (handle, var) in module.global_variables.iter() {
            if module.types[var.ty]
                .inner
                .needs_host_buffer_byte_size(&module.types)
            {
                sizes.push(if entry_info[handle].is_empty() {
                    None
                } else {
                    Some(
                        var.binding
                            .ok_or_else(|| compile_error(&ep.name, "unbound runtime array"))?,
                    )
                });
            }
            if entry_info[handle].is_empty() {
                continue;
            }
            let Some(binding) = var.binding else {
                continue;
            };
            let portable = match (binding.group, binding.binding) {
                (4, 0) => naga::ResourceBinding {
                    group: 1,
                    binding: 0,
                },
                (4, 1) => naga::ResourceBinding {
                    group: 2,
                    binding: 0,
                },
                _ => binding,
            };
            let buffer = match (portable.group, var.space, &module.types[var.ty].inner) {
                (0, naga::AddressSpace::Uniform, _)
                | (3, naga::AddressSpace::Storage { .. }, _) => true,
                (
                    1,
                    _,
                    naga::TypeInner::Image {
                        class: naga::ImageClass::Sampled { .. } | naga::ImageClass::Depth { .. },
                        ..
                    },
                )
                | (
                    3,
                    _,
                    naga::TypeInner::Image {
                        class: naga::ImageClass::Storage { .. },
                        ..
                    },
                )
                | (2, _, naga::TypeInner::Sampler { .. }) => false,
                _ => {
                    return Err(compile_error(
                        &ep.name,
                        "resource does not follow the binding convention",
                    ));
                }
            };
            if let Some(bindings) = bindings
                && binding.group != 4
                && !bindings.iter().any(|b| {
                    b.slot == binding.binding
                        && b.stages.contains(stage)
                        && binding_group(b.kind) == (binding.group, buffer)
                })
            {
                return Err(compile_error(
                    &ep.name,
                    format!("undeclared binding {}:{}", binding.group, binding.binding),
                ));
            }
            registers.push(Resource {
                binding,
                register: Register {
                    group: portable.group,
                    slot: stage_slot(stage, portable.group, portable.binding),
                    buffer,
                },
                writable: matches!(var.space, naga::AddressSpace::Storage { access }
                    if access.contains(naga::StorageAccess::STORE))
                    || entry_info[handle]
                        .intersects(naga::valid::GlobalUse::WRITE | naga::valid::GlobalUse::ATOMIC),
            });
        }
        let (used, locations) = metal_locations(&registers, &options)?;
        let mut remapped = false;
        for (resource, &location) in registers.iter().zip(&locations) {
            let Register {
                group,
                slot,
                buffer,
            } = resource.register;
            let mut target = msl::BindTarget {
                mutable: resource.writable,
                ..Default::default()
            };
            match location {
                Location::Argument(id) => {
                    resources.argument_buffer = Some(ARGUMENTS as u8);
                    target.argument_buffer_index = Some(id);
                    remapped = true;
                }
                Location::Direct(native) => {
                    let original = if group == 2 {
                        sampler_index(slot)
                    } else {
                        index(group, slot, buffer).1
                    };
                    remapped |= original != u32::from(native);
                    match (buffer, group) {
                        (true, _) => target.buffer = Some(native),
                        (false, 2) => {
                            target.sampler = Some(msl::BindSamplerTarget::Resource(native))
                        }
                        _ => target.texture = Some(native),
                    }
                }
            }
            resources.resources.insert(resource.binding, target);
        }
        if !sizes.is_empty() {
            resources.sizes_buffer = Some(SIZES as u8);
        }
        let reads_sizes = sizes.iter().any(Option::is_some);
        if reads_sizes && sizes.len() > SIZES && !options.compact {
            return Err(compile_error(&ep.name, "too many runtime arrays"));
        }
        remapped |= reads_sizes && sizes.len() > SIZES;
        #[cfg(not(all(feature = "backend", target_vendor = "apple")))]
        let _ = (used, remapped);
        #[cfg(all(feature = "backend", target_vendor = "apple"))]
        {
            let size_locations = || {
                sizes.iter().map(|binding| {
                    binding
                        .and_then(|binding| registers.iter().position(|r| r.binding == binding))
                        .map(|i| locations[i])
                })
            };
            let direct_sizes = reads_sizes
                && sizes.len() <= SIZES
                && size_locations()
                    .all(|location| !matches!(location, Some(Location::Argument(_))));
            entries.push(MetalEntry {
                name: String::new(),
                used,
                sizes: direct_sizes.then(|| {
                    size_locations()
                        .map(|location| match location {
                            Some(Location::Direct(index)) => Some(index),
                            _ => None,
                        })
                        .collect()
                }),
                remap: remapped.then(|| Remap {
                    registers: registers
                        .iter()
                        .zip(&locations)
                        .map(|(r, &location)| (r.register, location))
                        .collect(),
                    argument_writes: registers
                        .iter()
                        .zip(&locations)
                        .filter_map(|(r, location)| {
                            matches!(location, Location::Argument(_)).then_some(r.writable)
                        })
                        .collect(),
                    sizes: if direct_sizes || !reads_sizes {
                        Box::new([])
                    } else {
                        size_locations().collect()
                    },
                }),
            });
        }
        msl_options
            .per_entry_point_map
            .insert(ep.name.clone(), resources);
    }
    let pipeline = msl::PipelineOptions {
        allow_and_force_point_size: true,
        ..Default::default()
    };
    let (source, translation) = msl::write_string(module, info, &msl_options, &pipeline)
        .map_err(|e| compile_error("MSL", e))?;
    let names = translation
        .entry_point_names
        .into_iter()
        .enumerate()
        .map(|(i, name)| name.map_err(|e| compile_error(&module.entry_points[i].name, e)))
        .collect::<Result<Vec<_>>>()?;
    #[cfg(all(feature = "backend", target_vendor = "apple"))]
    for (entry, name) in entries.iter_mut().zip(&names) {
        entry.name = name.clone();
    }
    Ok(Metal {
        source,
        #[cfg(any(test, feature = "precompile"))]
        names,
        threadgroup,
        #[cfg(all(feature = "backend", target_vendor = "apple"))]
        entries,
    })
}
