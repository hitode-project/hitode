//! Backend-free host compilation and the binding lowering shared by runtime shaders.
use crate::pipeline::{Binding, BindingKind, Stages};
use crate::{Error, Result};
use naga::back::msl;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

/// Portable host shader outputs. No device or driver is involved.
pub struct Precompiled {
    pub spirv: Vec<u32>,
    pub metal: String,
    pub identity: u64,
    /// Each entry point's WGSL name, Metal function name, workgroup size and
    /// threadgroup argument lengths ([`crate::shader::PrecompiledEntry`]).
    pub entries: Vec<(String, String, [u32; 3], Vec<u32>)>,
}

/// Options controlling code-generation safety polyfills for trusted host
/// shaders compiled via [`precompile_with`].
#[derive(Clone, Copy, Debug)]
pub struct PrecompileOptions {
    /// Emit workgroup-memory zero-initialization at entry-point start.
    /// Set `false` only when every workgroup variable is initialized before read.
    pub zero_initialize_workgroup_memory: bool,
    /// Inject artificial loop bounds into generated MSL loops.
    pub force_loop_bounding: bool,
    /// Wrap integer division and modulo with zero/overflow guards in MSL.
    pub emit_int_div_checks: bool,
}

impl Default for PrecompileOptions {
    fn default() -> Self {
        Self {
            zero_initialize_workgroup_memory: true,
            force_loop_bounding: true,
            emit_int_div_checks: true,
        }
    }
}

/// Compile a host shader using the GPU binding convention. Host stages admit
/// their buffer ranges before encoding, so their generated accesses are unchecked.
pub fn precompile(wgsl: &str, bindings: &[Binding]) -> Result<Precompiled> {
    precompile_with(wgsl, bindings, PrecompileOptions::default())
}

/// Like [`precompile`], with explicit MSL polyfill options for trusted host
/// compute kernels whose loops are statically bounded and whose workgroup
/// scratch memory is overwritten before any read.
pub fn precompile_with(
    wgsl: &str,
    bindings: &[Binding],
    precompile_opts: PrecompileOptions,
) -> Result<Precompiled> {
    let module = naga::front::wgsl::parse_str(wgsl)
        .map_err(|e| compile_error("WGSL", e.emit_to_string(wgsl)))?;
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    )
    .validate(&module)
    .map_err(|e| compile_error("shader validation", e))?;
    let options = naga::back::spv::Options {
        // Vulkan 1.1, our floor, takes SPIR-V 1.3; subgroup operations need it.
        lang_version: (1, 3),
        use_storage_input_output_16: false,
        // The final writer adds workgroup zero initialization; the intermediate must not carry it.
        zero_initialize_workgroup_memory: naga::back::spv::ZeroInitializeWorkgroupMemoryMode::None,
        ..Default::default()
    };
    let mut spirv = naga::back::spv::write_vec(&module, &info, &options, None)
        .map_err(|e| compile_error("SPIR-V", e))?;
    legalize(&mut spirv, false);
    combine_video_sampler(&mut spirv, 4);
    // SIMD-group matrices need MSL 2.3; everything else stays on 2.1.
    let matrix = module
        .types
        .iter()
        .any(|(_, ty)| matches!(ty.inner, naga::TypeInner::CooperativeMatrix { .. }));
    let metal = metal(
        &module,
        &info,
        Some(bindings),
        Options {
            version: if matrix { (2, 3) } else { (2, 1) },
            textures: 128,
            compact: false,
            argument_buffers: false,
            bounds: naga::proc::BoundsCheckPolicies {
                index: naga::proc::BoundsCheckPolicy::Unchecked,
                buffer: naga::proc::BoundsCheckPolicy::Unchecked,
                ..Default::default()
            },
            zero_initialize_workgroup_memory: precompile_opts.zero_initialize_workgroup_memory,
            force_loop_bounding: precompile_opts.force_loop_bounding,
            emit_int_div_checks: precompile_opts.emit_int_div_checks,
        },
    )?;
    let entries = module
        .entry_points
        .iter()
        .zip(metal.names)
        .zip(metal.threadgroup)
        .map(|((ep, name), threadgroup)| (ep.name.clone(), name, ep.workgroup_size, threadgroup))
        .collect();
    let metal = metal.source;
    let mut identity = DefaultHasher::new();
    spirv.hash(&mut identity);
    metal.hash(&mut identity);
    Ok(Precompiled {
        spirv,
        metal,
        identity: identity.finish(),
        entries,
    })
}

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
pub(crate) fn compile_error(stage: impl std::fmt::Display, error: impl std::fmt::Display) -> Error {
    Error::Compile(format!("{stage}: {error}"))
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
        names,
        threadgroup,
        #[cfg(all(feature = "backend", target_vendor = "apple"))]
        entries,
    })
}

/// Naga has no combined-image global in its IR. Restore the reserved video
/// pair only for import; pipeline lowering combines it again with the same
/// function used by host compilation.
#[cfg(any(test, all(feature = "backend", not(target_vendor = "apple"))))]
pub(crate) fn parse_spirv(words: &[u32]) -> Result<naga::Module> {
    if words.len() < 5 || words[0] != 0x07230203 {
        return Err(compile_error("SPIR-V", "invalid header"));
    }
    let mut at = 5;
    while at < words.len() {
        let count = (words[at] >> 16) as usize;
        if count == 0 || count > words.len() - at {
            return Err(compile_error("SPIR-V", "invalid instruction length"));
        }
        at += count;
    }
    let mut import = words.to_vec();
    let code: Vec<_> = instructions(words).collect();
    let image = code.iter().find_map(|i| {
        (i.len() == 4 && i[0] & 0xffff == 71 && i[2] == 34 && i[3] == 4).then(|| i[1])
    });
    if let Some(image) = image {
        let pointee = code
            .iter()
            .find_map(|i| (i.len() == 4 && i[0] & 0xffff == 59 && i[2] == image).then(|| i[1]));
        let sampled = code.iter().find_map(|i| {
            (i.len() == 4 && i[0] & 0xffff == 32 && Some(i[1]) == pointee).then(|| i[3])
        });
        let image_type = code.iter().find_map(|i| {
            (i.len() == 3 && i[0] & 0xffff == 27 && Some(i[1]) == sampled).then(|| i[2])
        });
        if let Some(image_type) = image_type {
            let sampled = sampled.unwrap();
            let missing = || compile_error("SPIR-V", "incomplete combined video declaration");
            let image_pointer = code
                .iter()
                .find(|i| i.len() == 4 && i[0] & 0xffff == 32 && i[2] == 0 && i[3] == image_type)
                .ok_or_else(missing)?[1];
            let sampler_type = code
                .iter()
                .find(|i| i.len() == 2 && i[0] & 0xffff == 26)
                .ok_or_else(missing)?[1];
            let sampler_pointer = code
                .iter()
                .find(|i| i.len() == 4 && i[0] & 0xffff == 32 && i[2] == 0 && i[3] == sampler_type)
                .ok_or_else(missing)?[1];
            let mut next = words[3];
            let sampler = next;
            next += 1;
            import.truncate(5);
            let mut loads = HashMap::new();
            for i in code {
                match i[0] & 0xffff {
                    71 if i.len() == 4 && i[1] == image && i[2] == 34 => {
                        import.extend_from_slice(i);
                        import.extend([(4 << 16) | 71, sampler, 34, 4]);
                        import.extend([(4 << 16) | 71, sampler, 33, 1]);
                    }
                    32 if i.len() == 4 && i[1] == sampler_pointer => {
                        import.extend_from_slice(i);
                        import.extend([(4 << 16) | 59, sampler_pointer, sampler, 0]);
                    }
                    59 if i.len() == 4 && i[2] == image => {
                        import.extend([(4 << 16) | 59, image_pointer, image, 0]);
                    }
                    61 if i.len() >= 4 && i[3] == image => {
                        let (y, s) = (next, next + 1);
                        next += 2;
                        import.extend([(4 << 16) | 61, image_type, y, image]);
                        import.extend([(4 << 16) | 61, sampler_type, s, sampler]);
                        import.extend([(5 << 16) | 86, sampled, i[2], y, s]);
                        loads.insert(i[2], (y, s));
                    }
                    83 if i.len() == 4 && i[1] == sampled && loads.contains_key(&i[3]) => {
                        let &(y, s) = &loads[&i[3]];
                        import.extend([(5 << 16) | 86, sampled, i[2], y, s]);
                        loads.insert(i[2], (y, s));
                    }
                    _ => import.extend_from_slice(i),
                }
            }
            import[3] = next;
        }
    }
    naga::front::spv::Frontend::new(import.into_iter(), &Default::default())
        .parse()
        .map_err(|e| compile_error("SPIR-V", e))
}

pub(super) fn instructions(words: &[u32]) -> impl Iterator<Item = &[u32]> {
    let mut rest = &words[5..];
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let (instruction, tail) = rest.split_at((rest[0] >> 16) as usize);
        rest = tail;
        Some(instruction)
    })
}

/// Naga's SPIR-V breaks two Vulkan rules our shaders never rely on:
/// - It declares 16-bit buffer access with every half precision type, but
///   `SHADER_F16` covers arithmetic only and phones lack the access features.
/// - It gives every array an `ArrayStride`, which is invalid on arrays that
///   only workgroup, private or function variables hold.
pub(crate) fn legalize(words: &mut Vec<u32>, ieee_f32: bool) {
    const STORAGE_BUFFER_16: u32 = 4433;
    const UNIFORM_AND_STORAGE_BUFFER_16: u32 = 4434;
    const ARRAY_STRIDE: u32 = 6;
    // Uniform, PushConstant, StorageBuffer, PhysicalStorageBuffer.
    const EXPLICIT: [u32; 4] = [2, 9, 12, 5349];
    let mut parts = std::collections::HashMap::new();
    let mut explicit = Vec::new();
    for i in instructions(words) {
        match i[0] & 0xffff {
            // OpTypeArray, OpTypeRuntimeArray: the element; OpTypeStruct: members.
            28 | 29 => {
                parts.insert(i[1], &i[2..3]);
            }
            30 => {
                parts.insert(i[1], &i[2..]);
            }
            // OpTypePointer
            32 if EXPLICIT.contains(&i[2]) => explicit.push(i[3]),
            _ => {}
        }
    }
    let mut laid = std::collections::HashSet::new();
    while let Some(id) = explicit.pop() {
        if laid.insert(id) {
            explicit.extend(parts.get(&id).into_iter().flat_map(|p| p.iter()));
        }
    }
    let mut kept = words[..5].to_vec();
    let mut extension = ieee_f32;
    let mut modes = ieee_f32;
    if ieee_f32 {
        // OpCapability SignedZeroInfNanPreserve (SPV_KHR_float_controls).
        kept.extend([(2 << 16) | 17, 4466]);
    }
    for i in instructions(words) {
        let op = i[0] & 0xffff;
        if extension && op != 17 {
            let name = b"SPV_KHR_float_controls\0";
            kept.push(((1 + name.len().div_ceil(4)) as u32) << 16 | 10);
            for chunk in name.chunks(4) {
                let mut word = [0; 4];
                word[..chunk.len()].copy_from_slice(chunk);
                kept.push(u32::from_le_bytes(word));
            }
            extension = false;
        }
        if modes && !matches!(op, 17 | 10 | 11 | 14 | 15) {
            for entry in instructions(words).filter(|i| i[0] & 0xffff == 15) {
                // OpExecutionMode <entry> SignedZeroInfNanPreserve 32.
                kept.extend([(4 << 16) | 16, entry[2], 4461, 32]);
            }
            modes = false;
        }

        let drop = match i[0] & 0xffff {
            17 => matches!(i[1], STORAGE_BUFFER_16 | UNIFORM_AND_STORAGE_BUFFER_16),
            71 => i[2] == ARRAY_STRIDE && !laid.contains(&i[1]),
            _ => false,
        };
        if !drop {
            kept.extend_from_slice(i);
        }
    }
    *words = kept;
}

/// Replace the lanes extracted from constant vectors with their scalar constants.
/// Adreno's compiler crashes when such a lane is the comparator of an atomic
/// compare-exchange.
#[cfg(any(test, all(feature = "backend", not(target_vendor = "apple"))))]
pub(crate) fn fold_constant_lanes(words: &mut Vec<u32>) {
    let mut lanes = HashMap::<u32, Vec<u32>>::new();
    let mut vectors = HashMap::new();
    let mut next = words[3];
    let mut output = Vec::with_capacity(words.len());
    output.extend_from_slice(&words[..5]);
    for i in instructions(words) {
        match *i {
            // OpTypeVector
            [op, id, scalar, count] if op & 0xffff == 23 => {
                vectors.insert(id, (scalar, count));
            }
            // OpConstantNull
            [op, ty, id] if op & 0xffff == 46 => {
                if let Some(&(scalar, count)) = vectors.get(&ty) {
                    output.extend([op, scalar, next]);
                    lanes.insert(id, vec![next; count as usize]);
                    next += 1;
                }
            }
            // OpConstantComposite
            [op, _, id, ref parts @ ..] if op & 0xffff == 44 => {
                lanes.insert(id, parts.to_vec());
            }
            // OpVectorShuffle
            [op, _, id, a, b, ref picks @ ..] if op & 0xffff == 79 => {
                if let (Some(a), Some(b)) = (lanes.get(&a), lanes.get(&b)) {
                    let source = [&a[..], b].concat();
                    let picked = picks.iter().map(|&at| source.get(at as usize).copied());
                    if let Some(picked) = picked.collect() {
                        lanes.insert(id, picked);
                    }
                }
            }
            // OpCompositeExtract with one index -> OpCopyObject
            [op, ty, id, source, at] if op & 0xffff == 81 => {
                if let Some(&lane) = lanes.get(&source).and_then(|lanes| lanes.get(at as usize)) {
                    output.extend([(4 << 16) | 83, ty, id, lane]);
                    continue;
                }
            }
            _ => {}
        }
        output.extend_from_slice(i);
    }
    output[3] = next;
    *words = output;
}

/// Move the clip distance output into a built-in block, as `gl_PerVertex` does.
/// Adreno ignores a clip distance declared as a separate variable.
#[cfg(any(test, all(feature = "backend", not(target_vendor = "apple"))))]
pub(crate) fn clip_distance_block(words: &mut Vec<u32>) {
    const DECORATE: u32 = (4 << 16) | 71;
    const VARIABLE: u32 = (4 << 16) | 59;
    const POINTER: u32 = (4 << 16) | 32;
    const INT: u32 = (4 << 16) | 21;
    let find = |matches: &dyn Fn(&[u32]) -> Option<u32>| instructions(words).find_map(matches);
    let Some(variable) = find(&|i| match *i {
        [DECORATE, id, 11, 3] => Some(id), // BuiltIn ClipDistance
        _ => None,
    }) else {
        return;
    };
    let Some(pointer) = find(&|i| match *i {
        [VARIABLE, ty, id, 3] if id == variable => Some(ty),
        _ => None,
    }) else {
        return; // Only an output needs the block.
    };
    let array = find(&|i| match *i {
        [POINTER, id, _, ty] if id == pointer => Some(ty),
        _ => None,
    })
    .unwrap();
    // The array's length constant has this type.
    let uint = find(&|i| match *i {
        [INT, id, 32, 0] => Some(id),
        _ => None,
    })
    .unwrap();
    let mut id = || {
        words[3] += 1;
        words[3] - 1
    };
    let (block, block_pointer, zero) = (id(), id(), id());
    let mut next = words[3];
    let mut output = words[..5].to_vec();
    for i in instructions(words) {
        match i[0] & 0xffff {
            71 if i == [DECORATE, variable, 11, 3] => {
                output.extend([(3 << 16) | 71, block, 2]); // OpDecorate Block
                output.extend([(5 << 16) | 72, block, 0, 11, 3]); // OpMemberDecorate
            }
            59 if i[2] == variable => {
                output.extend([(3 << 16) | 30, block, array]); // OpTypeStruct
                output.extend([(4 << 16) | 32, block_pointer, 3, block]); // OpTypePointer
                output.extend([(4 << 16) | 43, uint, zero, 0]); // OpConstant
                output.extend([(4 << 16) | 59, block_pointer, variable, 3]);
            }
            // OpLoad, OpStore, OpAccessChain and OpInBoundsAccessChain must
            // still address the original array. Preserve memory operands.
            op @ (61 | 62 | 65 | 66) => {
                let operand = if op == 62 { 1 } else { 3 };
                if i[operand] == variable {
                    output.extend([(5 << 16) | 65, pointer, next, variable, zero]);
                    output.extend_from_slice(&i[..operand]);
                    output.push(next);
                    output.extend_from_slice(&i[operand + 1..]);
                    next += 1;
                } else {
                    output.extend_from_slice(i);
                }
            }
            _ => output.extend_from_slice(i),
        }
    }
    output[3] = next;
    *words = output;
}

/// Naga emits separate WGSL textures and samplers. External-format sampling
/// requires an OpTypeSampledImage variable in one combined descriptor instead.
/// Only the reserved video pair is rewritten; the binding tiers are unchanged.
pub(crate) fn combine_video_sampler(words: &mut Vec<u32>, set: u32) {
    let mut sets = HashMap::new();
    let mut bindings = HashMap::new();
    for i in instructions(words) {
        if i[0] & 0xffff == 71 {
            // OpDecorate
            match i[2] {
                34 => {
                    sets.insert(i[1], i[3]);
                } // DescriptorSet
                33 => {
                    bindings.insert(i[1], i[3]);
                } // Binding
                _ => {}
            }
        }
    }
    let variable = |binding| {
        bindings
            .iter()
            .find_map(|(&id, &b)| (b == binding && sets.get(&id) == Some(&set)).then_some(id))
    };
    let Some(image) = variable(0) else {
        return;
    }; // An entry may not use video.
    let sampler = variable(1).expect("video sampler declaration");
    let pointer = instructions(words)
        .find(|i| i[0] & 0xffff == 59 && i[2] == image)
        .unwrap()[1];
    let image_type = instructions(words)
        .find(|i| i[0] & 0xffff == 32 && i[1] == pointer)
        .unwrap()[3];
    let sampled_type = instructions(words)
        .find(|i| i[0] & 0xffff == 27 && i[2] == image_type)
        .unwrap()[1];
    let combined_pointer = words[3];
    words[3] += 1;
    let mut output = words[..5].to_vec();
    let mut loaded_images = Vec::new();
    for i in instructions(words) {
        let op = i[0] & 0xffff;
        match op {
            5 | 71 if i[1] == sampler => {}  // OpName / OpDecorate
            59 if i[2] == sampler => {}      // OpVariable
            27 if i[1] == sampled_type => {} // Its type must precede the variable.
            59 if i[2] == image => {
                output.extend([(3 << 16) | 27, sampled_type, image_type]);
                output.extend([(4 << 16) | 32, combined_pointer, 0, sampled_type]); // OpTypePointer, UniformConstant
                output.extend([(4 << 16) | 59, combined_pointer, image, 0]);
            }
            61 if i[3] == sampler => {} // OpLoad
            61 if i[3] == image => {
                loaded_images.push(i[2]);
                output.extend([(4 << 16) | 61, sampled_type, i[2], image]);
            }
            86 if loaded_images.contains(&i[3]) => {
                // OpSampledImage -> OpCopyObject
                output.extend([(4 << 16) | 83, sampled_type, i[2], i[3]]);
            }
            _ => output.extend_from_slice(i),
        }
    }
    *words = output;
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: GFX-CAP-4
    #[test]
    fn constant_vector_lanes_fold_to_scalar_constants() {
        let op = |code: u32, operands: &[u32]| {
            let mut words = vec![((operands.len() as u32 + 1) << 16) | code];
            words.extend(operands);
            words
        };
        let declarations = [
            op(21, &[1, 32, 0]),          // %1 = OpTypeInt 32 0
            op(23, &[2, 1, 2]),           // %2 = OpTypeVector %1 2
            op(43, &[1, 3, 7]),           // %3 = OpConstant %1 7
            op(43, &[1, 4, 8]),           // %4 = OpConstant %1 8
            op(44, &[2, 5, 3, 4]),        // %5 = OpConstantComposite %2 %3 %4
            op(46, &[2, 6]),              // %6 = OpConstantNull %2
            op(79, &[2, 7, 5, 6, 1, 2]),  // %7 = OpVectorShuffle %2 %5 %6 1 2
            op(79, &[2, 8, 5, 5, 0, !0]), // One lane is undefined.
        ];
        let extracts = [[9, 5, 1], [10, 6, 1], [11, 7, 0], [12, 7, 1], [13, 8, 0]];
        let mut words = vec![0x0723_0203, 0x0001_0300, 0, 14, 0];
        words.extend(declarations.concat());
        for [id, source, at] in extracts {
            words.extend(op(81, &[1, id, source, at]));
        }
        fold_constant_lanes(&mut words);
        assert_eq!(words[3], 15);
        let found: Vec<_> = instructions(&words).map(<[u32]>::to_vec).collect();
        assert_eq!(found[5], op(46, &[1, 14]));
        assert_eq!(
            found[found.len() - 5..],
            [
                op(83, &[1, 9, 4]),
                op(83, &[1, 10, 14]),
                op(83, &[1, 11, 4]),
                op(83, &[1, 12, 14]),
                op(81, &[1, 13, 8, 0]),
            ]
        );
    }

    // spec: GFX-CAP-4
    #[cfg(feature = "backend")]
    #[test]
    fn clip_distances_are_members_of_a_built_in_block() {
        let source = "
            enable clip_distances;
            struct Out {
                @builtin(position) position: vec4<f32>,
                @builtin(clip_distances) distances: array<f32, 2>,
            }
            @vertex fn main() -> Out {
                var out: Out;
                out.position = vec4(1.0);
                out.distances = array(0.5, -0.5);
                return out;
            }";
        let module = naga::front::wgsl::parse_str(source).unwrap();
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::CLIP_DISTANCES,
        );
        let info = validator.validate(&module).unwrap();
        let options = naga::back::spv::Options::default();
        let mut words = naga::back::spv::write_vec(&module, &info, &options, None).unwrap();
        let find = |words: &[u32], prefix: &[u32]| {
            let found = instructions(words).find(|i| i.starts_with(prefix));
            found.map(<[u32]>::to_vec)
        };
        let variable = instructions(&words)
            .find(|i| i[0] & 0xffff == 71 && i[2..] == [11, 3])
            .unwrap()[1];
        clip_distance_block(&mut words);
        assert!(instructions(&words).all(|i| i[0] & 0xffff != 71 || i[2..] != [11, 3]));
        let member = instructions(&words)
            .find(|i| i[0] & 0xffff == 72 && i[2..] == [0, 11, 3])
            .unwrap()[1];
        assert!(find(&words, &[(3 << 16) | 71, member, 2]).is_some());
        // The variable points at the block, and stores reach its first member.
        let pointer = instructions(&words)
            .find(|i| i[0] == (4 << 16) | 59 && i[2] == variable)
            .unwrap()[1];
        assert!(find(&words, &[(4 << 16) | 32, pointer, 3, member]).is_some());
        assert!(instructions(&words).all(|i| i[0] & 0xffff != 62 || i[1] != variable));
        assert!(instructions(&words).any(|i| i[0] & 0xffff == 65 && i[3] == variable));
    }

    #[test]
    fn metal_depth_test_modes() {
        let source = "
            struct FragmentOut {
                @location(0) color: vec4<f32>,
                @builtin(frag_depth) depth: f32,
            }
            @fragment @early_depth_test(force)
            fn forced() -> @location(0) vec4<f32> { return vec4(1.0); }
            @fragment @early_depth_test(greater_equal)
            fn greater() -> @builtin(frag_depth) f32 { return 1.0; }
            @fragment @early_depth_test(less_equal)
            fn less() -> FragmentOut { return FragmentOut(vec4(1.0), 0.0); }
            @fragment @early_depth_test(unchanged)
            fn unchanged(@builtin(position) pos: vec4<f32>) -> @builtin(frag_depth) f32 {
                return pos.z;
            }
            @fragment
            fn any_depth() -> @builtin(frag_depth) f32 { return 0.5; }
        ";
        let compiled = precompile(source, &[]).unwrap();
        assert_eq!(
            compiled.metal.matches("[[early_fragment_tests]]").count(),
            1
        );
        assert!(compiled.metal.contains("[[early_fragment_tests]] fragment"));
        assert_eq!(compiled.metal.matches("[[depth(greater)]]").count(), 1);
        assert_eq!(compiled.metal.matches("[[depth(less)]]").count(), 1);
        assert_eq!(compiled.metal.matches("[[depth(any)]]").count(), 2);

        #[cfg(all(feature = "backend", target_vendor = "apple"))]
        {
            use crate::shader::{PrecompiledEntry, ShaderDesc, Source, Stage};
            let (device, _) = test_device!(crate::queue::DeviceOptions::default());
            let entries: Vec<_> = compiled
                .entries
                .iter()
                .map(
                    |(name, function, workgroup, threadgroup)| PrecompiledEntry {
                        name,
                        function,
                        workgroup: *workgroup,
                        threadgroup,
                    },
                )
                .collect();
            for source in [
                Source::Precompiled {
                    spirv: &compiled.spirv,
                    metal: compiled.metal.as_bytes(),
                    entries: &entries,
                },
                Source::Wgsl(source),
            ] {
                let shader = device
                    .create_shader(ShaderDesc {
                        source,
                        identity: compiled.identity,
                        label: "depth test modes",
                    })
                    .unwrap();
                for entry in &entries {
                    shader.entry(entry.name, Stage::Fragment).unwrap();
                }
            }
        }
    }

    #[test]
    fn slots_hold_fixed_indices_and_kinds_meeting_in_a_table_are_rejected() {
        let mut used = Used::default();
        assert_eq!(used.add(0, 3, true, 96).unwrap(), 3);
        assert_eq!(used.add(3, 0, true, 96).unwrap(), 29);
        assert_eq!(used.add(1, 95, false, 96).unwrap(), 95);
        assert_eq!(used.add(3, 1, false, 96).unwrap(), 94);
        assert_eq!(used.add(2, 15, false, 96).unwrap(), 15);
        assert!(used.add(3, 0, false, 96).is_err());
        assert!(used.add(0, 29, true, 96).is_err());
        assert!(used.add(0, 30, true, 96).is_err());
        assert!(used.add(1, 96, false, 96).is_err());
        assert_eq!(used.add(2, 16, false, 96).unwrap(), 0);
        assert!(used.add(2, 32, false, 96).is_err());
    }
    #[test]
    fn host_samplers_share_native_indices_only_across_stages() {
        let source = r#"
            @group(1) @binding(0) var image: texture_2d<f32>;
            @group(2) @binding(16) var vertex_sampler: sampler;
            @group(2) @binding(0) var fragment_sampler: sampler;
            @vertex fn vs() -> @builtin(position) vec4<f32> {
                return textureSampleLevel(image, vertex_sampler, vec2(0.5), 0.);
            }
            @fragment fn fs() -> @location(0) vec4<f32> {
                return textureSampleLevel(image, fragment_sampler, vec2(0.5), 0.);
            }
        "#;
        let bindings = [
            Binding {
                slot: 0,
                kind: BindingKind::SampledImage {
                    dimension: crate::resource::Dimension::D2,
                    depth: false,
                    multisampled: false,
                },
                stages: Stages::VERTEX | Stages::FRAGMENT,
            },
            Binding {
                slot: 16,
                kind: BindingKind::Sampler { comparison: false },
                stages: Stages::VERTEX,
            },
            Binding {
                slot: 0,
                kind: BindingKind::Sampler { comparison: false },
                stages: Stages::FRAGMENT,
            },
        ];
        let compiled = precompile(source, &bindings).unwrap();
        assert_eq!(compiled.metal.matches("[[sampler(0)]]").count(), 2);
        let collision = source.replace("return textureSampleLevel(image, fragment_sampler, vec2(0.5), 0.);", "return textureSampleLevel(image, fragment_sampler, vec2(0.5), 0.) + textureSampleLevel(image, vertex_sampler, vec2(0.5), 0.);");
        let mut bindings = bindings;
        bindings[1].stages |= Stages::FRAGMENT;
        assert!(precompile(&collision, &bindings).is_err());
    }
    #[test]
    fn precompiled_video_is_combined() {
        let compiled = precompile(
            r#"
            @group(4) @binding(0) var video: texture_2d<f32>;
            @group(4) @binding(1) var filtering: sampler;
            @fragment fn fs() -> @location(0) vec4<f32> {
                return textureSampleLevel(video, filtering, vec2(0.5), 0.);
            }
        "#,
            &[],
        )
        .unwrap();
        assert_eq!(
            instructions(&compiled.spirv)
                .filter(|i| i[0] & 0xffff == 71 && i[2] == 34 && i[3] == 4)
                .count(),
            1
        );
        let module = parse_spirv(&compiled.spirv).unwrap();
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .unwrap();
    }
    #[test]
    fn host_compilation_checks_bindings_and_hashes_its_outputs() {
        let source = "@group(3) @binding(0) var<storage,read> data:array<u32>; @compute @workgroup_size(1) fn main() { let x = data[0]; }";
        let binding = Binding {
            slot: 0,
            kind: BindingKind::StorageBuffer { writable: false },
            stages: Stages::COMPUTE,
        };
        assert!(precompile(source, &[]).is_err());
        let a = precompile(source, &[binding]).unwrap();
        let b = precompile(source, &[binding]).unwrap();
        assert_eq!(a.identity, b.identity);
        assert_eq!(a.spirv[0], 0x07230203);
        assert!(a.metal.contains("kernel"));
        assert_eq!(a.entries.len(), 1);
        let (name, function, workgroup, threadgroup) = &a.entries[0];
        assert_eq!((name.as_str(), *workgroup), ("main", [1, 1, 1]));
        assert!(threadgroup.is_empty());
        assert!(a.metal.contains(&format!("kernel void {function}(")));
        assert_ne!(function, "main", "Metal reserves `main`");
        assert!(!a.metal.contains("_buffer_sizes."));
        assert_ne!(
            a.identity,
            precompile(&source.replace("data[0]", "data[1]"), &[binding])
                .unwrap()
                .identity
        );
    }
}
