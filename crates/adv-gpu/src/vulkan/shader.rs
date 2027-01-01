use super::*;
use crate::shader::compile::combine_video_sampler;
use naga::{Expression as E, Handle, Span, Type, TypeInner};
use std::ffi::CString;

pub(super) const SPIRV_CACHE_CAPACITY: usize = 512;

#[derive(Clone, PartialEq, Eq, Hash)]
struct BlendKey {
    colors: Vec<ColorTarget>,
    slots: u8,
    reads: u8,
    alpha_to_coverage: bool,
    set: u32,
    push_offset: u32,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct SpirvRemapKey {
    entry_index: u32,
    layout: Option<binding::PushLayout>,
    /// Pipeline-wide order. A different partner stage can shift this entry's bindings.
    dense: Vec<(u32, u32)>,
    storage_window: Vec<u32>,
    video_set: Option<u32>,
    blend: Option<BlendKey>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct SpirvCacheKey {
    shader_id: u64,
    remap: SpirvRemapKey,
}

/// Bounded LRU cache of lowered SPIR-V words keyed by `(shader_id, remap_key)`
/// so bindless/compact Vulkan pipeline builds avoid re-cloning, re-validating,
/// and re-emitting Naga IR on repeated variants or warm `VkPipelineCache` hits.
pub(super) struct SpirvCache {
    entries: HashMap<SpirvCacheKey, (Arc<[u32]>, u64)>,
    tick: u64,
    capacity: usize,
}

impl Default for SpirvCache {
    fn default() -> Self {
        Self::with_capacity(SPIRV_CACHE_CAPACITY)
    }
}

impl SpirvCache {
    pub(super) fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            tick: 0,
            capacity: capacity.max(1),
        }
    }

    pub(super) fn get(&mut self, key: &SpirvCacheKey) -> Option<Arc<[u32]>> {
        let entry = self.entries.get_mut(key)?;
        self.tick = self.tick.wrapping_add(1);
        entry.1 = self.tick;
        Some(entry.0.clone())
    }

    pub(super) fn insert(&mut self, key: SpirvCacheKey, words: Arc<[u32]>) {
        self.tick = self.tick.wrapping_add(1);
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.0 = words;
            entry.1 = self.tick;
            return;
        }
        if self.entries.len() >= self.capacity
            && let Some(evict) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, last_used))| *last_used)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&evict);
        }
        self.entries.insert(key, (words, self.tick));
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Clone)]
pub(crate) struct Shader(Arc<ShaderCore>);
struct ShaderCore {
    context: Arc<Context>,
    identity: u64,
    /// One module per entry point, except precompiled SPIR-V, which keeps its
    /// single module, and heap shaders, which lower per pipeline. Adreno
    /// drivers fail pipeline creation for some modules with several entry
    /// points of one stage, so lowered IR never shares a module.
    modules: Vec<vk::ShaderModule>,
    entries: Vec<(CString, Stage)>,
    /// Outer array layout by entry point and storage slot.
    storage_strides: Vec<HashMap<u32, binding::StorageLayout>>,
    requires_storage_sets: bool,
    compact: bool,
    pipeline: Option<PipelineShader>,
}
impl Drop for ShaderCore {
    fn drop(&mut self) {
        for &module in &self.modules {
            unsafe { self.context.device.destroy_shader_module(module, None) };
        }
    }
}
impl Shader {
    pub(crate) fn entry(&self, name: &str, stage: Stage) -> Result<Entry> {
        let index = self
            .0
            .entries
            .iter()
            .position(|(n, s)| n.as_bytes() == name.as_bytes() && *s == stage)
            .ok_or_else(|| Error::Compile(format!("{stage:?} entry {name:?} not found")))?;
        Ok(Entry {
            shader: crate::Shader {
                identity: self.0.identity,
                inner: self.clone(),
            },
            index: index as u32,
            stage,
        })
    }
    pub(super) fn stage<'a>(
        &'a self,
        entry: &'a Entry,
        layout: Option<&binding::PushLayout>,
        video_set: Option<u32>,
        dense: &[Binding],
        storage_window: &[u32],
        blend: Option<crate::shader::blend::AttachmentBlend<'_>>,
    ) -> Result<ShaderStage<'a>> {
        let (module, temporary) = if let Some(shader) = &self.0.pipeline {
            let has_video = !shader.video.is_empty();
            if has_video && video_set.is_none() {
                return Err(Error::Compile(
                    "group 4 requires a video pool pipeline".into(),
                ));
            }
            let heap = layout.is_some();
            let blend = blend.filter(|_| entry.stage == Stage::Fragment);
            let cache_key = SpirvCacheKey {
                shader_id: self.0.identity,
                remap: SpirvRemapKey {
                    entry_index: entry.index,
                    layout: layout.cloned(),
                    dense: dense
                        .iter()
                        .map(|b| (binding::group(b.kind), b.slot))
                        .collect(),
                    storage_window: storage_window.to_vec(),
                    video_set: has_video.then(|| video_set.unwrap()),
                    blend: blend.map(|b| BlendKey {
                        colors: b.colors.to_vec(),
                        slots: b.slots,
                        reads: b.reads,
                        alpha_to_coverage: b.alpha_to_coverage,
                        set: b.set,
                        push_offset: b.push_offset,
                    }),
                },
            };
            let words = if let Some(cached) =
                self.0.context.spirv_cache.lock().unwrap().get(&cache_key)
            {
                cached
            } else {
                let mut module = shader.module.clone();
                if let Some(layout) = layout {
                    let patches = rewrite_heap(
                        &mut module,
                        self.0.context.caps.limits.push_constant_bytes / 4,
                        self.0.context.caps.limits.max_uniform_buffers,
                        self.0.context.heap.as_ref().unwrap().counts,
                        layout,
                    )?;
                    for patch in &patches {
                        let field = layout.field(patch.binding.0, patch.binding.1);
                        let value = field.map_or(0, |field| match patch.part {
                            Part::Word => field.word,
                            Part::Shift => field.shift,
                            Part::Offset => field.storage.map_or(0, |(word, _)| word),
                        });
                        module.global_expressions[patch.init] =
                            E::Literal(naga::Literal::U32(value));
                    }
                } else {
                    if !storage_window.is_empty() {
                        rewrite_storage_window(&mut module, storage_window);
                    }
                    rewrite_bindings(&mut module, &cache_key.remap.dense);
                }
                for &global in &shader.video {
                    module.global_variables[global]
                        .binding
                        .as_mut()
                        .unwrap()
                        .group = video_set.unwrap();
                }
                if !storage_window.is_empty() {
                    naga::compact::compact(&mut module, naga::compact::KeepUnused::No);
                }
                let name = self.0.entries[entry.index as usize].0.to_str().unwrap();
                if let Some(blend) = blend {
                    let heap_push = heap.then(|| {
                        module
                            .global_variables
                            .iter()
                            .find_map(|(handle, global)| {
                                (global.space == naga::AddressSpace::Immediate).then_some(handle)
                            })
                            .unwrap()
                    });
                    crate::shader::blend::specialize(&mut module, name, blend, heap_push);
                }
                let mut words = lower(
                    &module,
                    Some(&naga::back::spv::PipelineOptions {
                        shader_stage: naga_stage(entry.stage),
                        entry_point: name.into(),
                    }),
                    heap,
                    self.0.context.caps.ieee_f32,
                )?;
                if has_video {
                    combine_video_sampler(&mut words, video_set.unwrap());
                }
                if let Some(blend) = blend {
                    crate::shader::blend::input_attachments(&mut words, blend.set);
                }
                let words: Arc<[u32]> = Arc::from(words);
                self.0
                    .context
                    .spirv_cache
                    .lock()
                    .unwrap()
                    .insert(cache_key, words.clone());
                words
            };
            (
                self.0.context.result("shader module", unsafe {
                    self.0.context.device.create_shader_module(
                        &vk::ShaderModuleCreateInfo::default().code(&words),
                        None,
                    )
                })?,
                true,
            )
        } else {
            let index = (entry.index as usize).min(self.0.modules.len() - 1);
            (self.0.modules[index], false)
        };
        Ok(ShaderStage {
            shader: self,
            entry,
            module,
            temporary,
        })
    }
    pub(super) fn storage_strides(&self, index: u32) -> &HashMap<u32, binding::StorageLayout> {
        &self.0.storage_strides[index as usize]
    }
    pub(super) fn compact(&self) -> bool {
        self.0.compact
    }

    pub(super) fn window_register(&self, slot: u32) -> bool {
        self.0.pipeline.as_ref().is_some_and(|pipeline| {
            pipeline.module.global_variables.iter().any(|(_, global)| {
                global.binding
                    == Some(naga::ResourceBinding {
                        group: 3,
                        binding: slot,
                    })
                    && window_array(&pipeline.module, global)
            })
        })
    }

    pub(super) fn requires_storage_sets(&self) -> bool {
        self.0.requires_storage_sets
    }
}
pub(super) struct ShaderStage<'a> {
    shader: &'a Shader,
    entry: &'a Entry,
    module: vk::ShaderModule,
    temporary: bool,
}
impl ShaderStage<'_> {
    pub(super) fn info(&self) -> vk::PipelineShaderStageCreateInfo<'_> {
        vk::PipelineShaderStageCreateInfo::default()
            .module(self.module)
            .name(&self.shader.0.entries[self.entry.index as usize].0)
            .stage(match self.entry.stage {
                Stage::Vertex => vk::ShaderStageFlags::VERTEX,
                Stage::Fragment => vk::ShaderStageFlags::FRAGMENT,
                Stage::Compute => vk::ShaderStageFlags::COMPUTE,
            })
    }
}
impl Drop for ShaderStage<'_> {
    fn drop(&mut self) {
        if self.temporary {
            unsafe {
                self.shader
                    .0
                    .context
                    .device
                    .destroy_shader_module(self.module, None);
            }
        }
    }
}
// The complete pipeline selects heap or ordinary bindings before lowering.
struct PipelineShader {
    module: naga::Module,
    video: Vec<Handle<naga::GlobalVariable>>,
}
struct Patch {
    init: Handle<E>,
    binding: (u32, u32),
    part: Part,
}
#[derive(Clone, Copy)]
enum Part {
    Word,
    Shift,
    Offset,
}
fn naga_stage(stage: Stage) -> naga::ShaderStage {
    match stage {
        Stage::Vertex => naga::ShaderStage::Vertex,
        Stage::Fragment => naga::ShaderStage::Fragment,
        Stage::Compute => naga::ShaderStage::Compute,
    }
}

fn lower(
    module: &naga::Module,
    entry: Option<&naga::back::spv::PipelineOptions>,
    heap: bool,
    ieee_f32: bool,
) -> Result<Vec<u32>> {
    let flags = if heap {
        naga::valid::ValidationFlags::all() - naga::valid::ValidationFlags::BINDINGS
    } else {
        naga::valid::ValidationFlags::all()
    };
    let info = validate(module, flags)?;
    let mut options = naga::back::spv::Options {
        lang_version: (1, 3),
        use_storage_input_output_16: false,
        ..Default::default()
    };
    // Point lists need a written PointSize without maintenance5; Metal
    // lowering forces it the same way.
    options.flags |= naga::back::spv::WriterFlags::FORCE_POINT_SIZE;
    let mut words = naga::back::spv::write_vec(module, &info, &options, entry)
        .map_err(|e| Error::Compile(format!("SPIR-V lowering: {e}")))?;
    crate::shader::compile::fold_constant_lanes(&mut words);
    crate::shader::compile::clip_distance_block(&mut words);
    crate::shader::compile::legalize(&mut words, ieee_f32);
    Ok(words)
}

#[derive(Clone)]
struct StorageShape {
    stride: u32,
    path: Option<Vec<u32>>,
    /// Members precede the outer array, so a binding offset cannot apply.
    header: u32,
}
fn storage_shape(
    module: &naga::Module,
    ty: Handle<Type>,
    layouter: &naga::proc::Layouter,
) -> StorageShape {
    fn array(
        module: &naga::Module,
        ty: Handle<Type>,
        path: Vec<u32>,
        at: u32,
    ) -> Option<(u32, Vec<u32>, u32)> {
        match &module.types[ty].inner {
            TypeInner::Array { stride, .. } => Some((*stride, path, at)),
            TypeInner::Struct { members, .. } => {
                // Offsetting one array would leave its siblings at the start
                // of the buffer. Index a fixed-size block as a whole instead.
                if members.len() != 1 && !module.types[ty].inner.is_dynamically_sized(&module.types)
                {
                    return None;
                }
                let member = members.last()?;
                let mut path = path;
                path.push((members.len() - 1) as u32);
                array(module, member.ty, path, at + member.offset)
            }
            _ => None,
        }
    }
    if let Some((stride, path, at)) = array(module, ty, Vec::new(), 0) {
        StorageShape {
            stride,
            path: Some(path),
            header: at,
        }
    } else {
        StorageShape {
            stride: layouter[ty].alignment.round_up(layouter[ty].size),
            path: None,
            header: 0,
        }
    }
}
fn validate(
    module: &naga::Module,
    flags: naga::valid::ValidationFlags,
) -> Result<naga::valid::ModuleInfo> {
    naga::valid::Validator::new(flags, naga::valid::Capabilities::all())
        .validate(module)
        .map_err(|e| Error::Compile(format!("shader validation: {e:?}")))
}

fn requires_storage_sets(module: &naga::Module, info: &naga::valid::ModuleInfo) -> bool {
    let accesses = |function: &naga::Function, info: &naga::valid::FunctionInfo| {
        function.expressions.iter().any(|(handle, _)| {
            match info[handle].ty.inner_with(&module.types) {
                TypeInner::Pointer {
                    base,
                    space: naga::AddressSpace::Storage { .. },
                } => matches!(module.types[*base].inner, TypeInner::Atomic(_)),
                // Adreno rejects heap-indexed stores to a single vector lane.
                // Naga uses ValuePointer for a component and Pointer for an
                // array element, so scalar arrays and whole vectors stay on the heap.
                TypeInner::ValuePointer {
                    size: None,
                    space: naga::AddressSpace::Storage { access },
                    ..
                } => access.contains(naga::StorageAccess::STORE),
                _ => false,
            }
        })
    };
    module.functions.iter().any(|(h, f)| accesses(f, &info[h]))
        || module
            .entry_points
            .iter()
            .enumerate()
            .any(|(i, e)| accesses(&e.function, info.get_entry_point(i)))
}

/// Load storage aggregates member by member and vector lanes through their whole
/// vector. Adreno's compiler rejects some heap-indexed loads of a structure
/// passed to a function and of single lanes; these shapes keep both on the heap.
/// Only members in use are loaded.
fn split_storage_loads(module: &mut naga::Module, info: &naga::valid::ModuleInfo) {
    let types = &module.types;
    for (handle, function) in module.functions.iter_mut() {
        split_function_loads(function, &info[handle], types);
    }
    for (index, entry) in module.entry_points.iter_mut().enumerate() {
        split_function_loads(&mut entry.function, info.get_entry_point(index), types);
    }
}

fn split_function_loads(
    function: &mut naga::Function,
    info: &naga::valid::FunctionInfo,
    types: &naga::UniqueArena<Type>,
) {
    enum Split {
        /// The members read, or all of them when the value is used whole.
        Aggregate(Handle<Type>, Vec<Option<H>>),
        Lane,
    }
    let mut splits = HashMap::new();
    for (handle, expr) in function.expressions.iter() {
        let E::Load { pointer } = *expr else {
            continue;
        };
        match *info[pointer].ty.inner_with(types) {
            TypeInner::Pointer {
                base,
                space: naga::AddressSpace::Storage { .. },
            } => {
                if let Some(members) = members(types, base) {
                    splits.insert(handle, Split::Aggregate(base, vec![None; members.len()]));
                }
            }
            TypeInner::ValuePointer {
                size: None,
                space: naga::AddressSpace::Storage { .. },
                ..
            } => {
                splits.insert(handle, Split::Lane);
            }
            _ => {}
        }
    }
    if splits.is_empty() {
        return;
    }
    let old = std::mem::take(&mut function.expressions);
    let arena = &mut function.expressions;
    let mut reads: HashMap<H, (usize, Vec<bool>)> = HashMap::new();
    for (_, expr) in old.iter() {
        if let E::AccessIndex { base, index } = *expr
            && let Some(Split::Aggregate(_, unread)) = splits.get(&base)
        {
            let (count, read) = reads
                .entry(base)
                .or_insert_with(|| (0, vec![false; unread.len()]));
            *count += 1;
            read[index as usize] = true;
        }
    }
    // Placeholders for unread members must stay outside the remapped Emit ranges.
    for (handle, split) in &mut splits {
        if let Split::Aggregate(ty, unread) = split
            && let Some((count, read)) = reads.get(handle)
            && *count == info[*handle].ref_count
        {
            for ((unread, read), ty) in unread
                .iter_mut()
                .zip(read)
                .zip(members(types, *ty).unwrap())
            {
                *unread = (!read).then(|| arena.append(E::ZeroValue(ty), Span::UNDEFINED));
            }
        }
    }
    let mut map = Vec::with_capacity(old.len());
    let mut starts = Vec::with_capacity(old.len());
    for (handle, original) in old.iter() {
        starts.push(arena.len() as u32);
        let mut expr = original.clone();
        map_expression(&mut expr, &map);
        let value = match (splits.get(&handle), original) {
            (Some(Split::Aggregate(ty, unread)), &E::Load { pointer }) => {
                load_members(arena, types, map[pointer.index()], *ty, unread)
            }
            (Some(Split::Lane), &E::Load { pointer }) => {
                let mut lane = old[pointer].clone();
                map_expression(&mut lane, &map);
                match &mut lane {
                    E::Access { base, .. } | E::AccessIndex { base, .. } => {
                        *base = arena.append(E::Load { pointer: *base }, Span::UNDEFINED);
                        expr = lane;
                    }
                    // A lane pointer from elsewhere has no known vector.
                    _ => {}
                }
                arena.append(expr, Span::UNDEFINED)
            }
            _ => arena.append(expr, Span::UNDEFINED),
        };
        map.push(value);
    }
    for (_, local) in function.local_variables.iter_mut() {
        if let Some(init) = &mut local.init {
            *init = map[init.index()];
        }
    }
    function.named_expressions.clear();
    map_block(&mut function.body, &map, &starts, arena);
}

fn members(types: &naga::UniqueArena<Type>, ty: Handle<Type>) -> Option<Vec<Handle<Type>>> {
    // Bound the whole expansion, including nested arrays, by the aggregate's
    // validated byte layout. Large values keep the original storage load.
    const MAX_SPLIT_BYTES: u32 = 4096;
    match &types[ty].inner {
        TypeInner::Struct { members, span } if *span <= MAX_SPLIT_BYTES => {
            Some(members.iter().map(|m| m.ty).collect())
        }
        TypeInner::Array {
            base,
            size: naga::ArraySize::Constant(count),
            stride,
        } if count.get().saturating_mul(*stride) <= MAX_SPLIT_BYTES => {
            Some(vec![*base; count.get() as usize])
        }
        _ => None,
    }
}

fn load_members(
    arena: &mut naga::Arena<E>,
    types: &naga::UniqueArena<Type>,
    pointer: H,
    ty: Handle<Type>,
    unread: &[Option<H>],
) -> H {
    let members = members(types, ty).unwrap();
    let mut components = Vec::with_capacity(members.len());
    for (index, member) in members.into_iter().enumerate() {
        if let Some(&Some(placeholder)) = unread.get(index) {
            components.push(placeholder);
            continue;
        }
        let pointer = arena.append(
            E::AccessIndex {
                base: pointer,
                index: index as u32,
            },
            Span::UNDEFINED,
        );
        components.push(if self::members(types, member).is_some() {
            load_members(arena, types, pointer, member, &[])
        } else {
            arena.append(E::Load { pointer }, Span::UNDEFINED)
        });
    }
    arena.append(E::Compose { ty, components }, Span::UNDEFINED)
}

fn rewrite_bindings(module: &mut naga::Module, dense: &[(u32, u32)]) {
    for (_, global) in module.global_variables.iter_mut() {
        if let Some(binding) = &mut global.binding
            && binding.group != 4
        {
            binding.binding = if dense.is_empty() {
                binding.binding * 4 + binding.group
            } else {
                let Ok(index) = dense.binary_search(&(binding.group, binding.binding)) else {
                    // Storage packing leaves the original globals unused until compaction.
                    continue;
                };
                index as u32
            };
            binding.group = 0;
        }
    }
}

impl Device {
    pub(crate) fn create_shader(&self, desc: ShaderDesc<'_>) -> Result<crate::Shader> {
        let compact = matches!(&desc.source, Source::CompactIr(_));
        let (mut module, precompiled) = match desc.source {
            Source::Wgsl(text) => (
                naga::front::wgsl::parse_str(text)
                    .map_err(|e| Error::Compile(e.emit_to_string(text)))?,
                None,
            ),
            Source::Ir(module) | Source::CompactIr(module) => (*module, None),
            Source::Precompiled { spirv, .. } => {
                let module = crate::shader::compile::parse_spirv(spirv)?;
                (module, Some(spirv))
            }
        };
        let info = validate(&module, naga::valid::ValidationFlags::all())?;
        let mut requires_storage_sets = requires_storage_sets(&module, &info);
        let entries: Vec<_> = module
            .entry_points
            .iter()
            .map(|e| {
                let stage = match e.stage {
                    naga::ShaderStage::Vertex => Stage::Vertex,
                    naga::ShaderStage::Fragment => Stage::Fragment,
                    naga::ShaderStage::Compute => Stage::Compute,
                    _ => return Err(Error::Compile("unsupported shader stage".into())),
                };
                Ok((
                    CString::new(e.name.as_str())
                        .map_err(|_| Error::Compile("entry name contains NUL".into()))?,
                    stage,
                ))
            })
            .collect::<Result<_>>()?;
        let mut layouter = naga::proc::Layouter::default();
        layouter
            .update(module.to_ctx())
            .map_err(|e| Error::Compile(format!("shader layout: {e}")))?;
        let mut storage_strides = vec![HashMap::new(); entries.len()];
        let mut video = Vec::new();
        for (handle, global) in module.global_variables.iter() {
            if let Some(binding) = &global.binding {
                if binding.group > 4
                    || (binding.group == 4
                        && !matches!(
                            (binding.binding, &module.types[global.ty].inner),
                            (
                                0,
                                TypeInner::Image {
                                    dim: naga::ImageDimension::D2,
                                    arrayed: false,
                                    class: naga::ImageClass::Sampled {
                                        kind: naga::ScalarKind::Float,
                                        multi: false
                                    }
                                }
                            ) | (1, TypeInner::Sampler { comparison: false })
                        ))
                {
                    return Err(Error::Compile("resource groups are 0..3, or video texture/sampler at group 4 bindings 0/1".into()));
                }
                if binding.group == 4 {
                    video.push(handle);
                }
                if matches!(global.space, naga::AddressSpace::Storage { .. }) {
                    let shape = storage_shape(&module, global.ty, &layouter);
                    // A heap offset counts whole blocks. Use a descriptor's
                    // byte offset when an aligned slice can start between them.
                    let alignment = self.0.caps.limits.storage_offset_alignment;
                    requires_storage_sets |=
                        shape.path.is_none() && !alignment.is_multiple_of(shape.stride);
                    for (index, strides) in storage_strides.iter_mut().enumerate() {
                        let usage = info.get_entry_point(index)[handle];
                        if !usage.is_empty() {
                            strides.insert(
                                binding.binding,
                                binding::StorageLayout {
                                    stride: shape.stride,
                                    header: shape.header,
                                    query_length: compact
                                        && usage.contains(naga::valid::GlobalUse::QUERY),
                                },
                            );
                        }
                    }
                }
            }
        }
        if !video.is_empty() && video.len() != 2 {
            return Err(Error::Compile(
                "video requires its texture and sampler pair".into(),
            ));
        }
        // Build-time SPIR-V already uses this backend's convention. Modules with
        // declared groups are lowered exactly like IR, including heap rewriting.
        let already_lowered = precompiled.is_some()
            && module
                .global_variables
                .iter()
                .all(|(_, g)| g.binding.is_none());
        // Heap and video shaders lower per pipeline, from the module kept here.
        let per_pipeline =
            !already_lowered && (compact || self.0.heap.is_some() || !video.is_empty());
        if per_pipeline && self.0.heap.is_some() {
            split_storage_loads(&mut module, &info);
        }
        if !already_lowered && !per_pipeline {
            rewrite_bindings(&mut module, &[]);
        }
        let lowered: Vec<Vec<u32>> = if already_lowered {
            let mut words = precompiled.unwrap().to_vec();
            crate::shader::compile::legalize(&mut words, self.0.caps.ieee_f32);
            vec![words]
        } else if per_pipeline {
            Vec::new()
        } else {
            entries
                .iter()
                .map(|(name, stage)| {
                    lower(
                        &module,
                        Some(&naga::back::spv::PipelineOptions {
                            shader_stage: naga_stage(*stage),
                            entry_point: name.to_str().unwrap().into(),
                        }),
                        false,
                        self.0.caps.ieee_f32,
                    )
                })
                .collect::<Result<_>>()?
        };
        let mut core = ShaderCore {
            context: self.0.clone(),
            identity: desc.identity,
            modules: Vec::with_capacity(lowered.len()),
            entries,
            storage_strides,
            requires_storage_sets,
            compact,
            pipeline: per_pipeline.then_some(PipelineShader { module, video }),
        };
        // Dropping `core` on an error destroys the modules created so far.
        for words in &lowered {
            core.modules.push(self.0.result("shader module", unsafe {
                self.0
                    .device
                    .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(words), None)
            })?);
        }
        Ok(crate::Shader {
            identity: desc.identity,
            inner: Shader(Arc::new(core)),
        })
    }
}

fn window_array(module: &naga::Module, global: &naga::GlobalVariable) -> bool {
    let TypeInner::Array {
        base,
        size: naga::ArraySize::Dynamic,
        stride: 4,
    } = module.types[global.ty].inner
    else {
        return false;
    };
    global.space
        == (naga::AddressSpace::Storage {
            access: naga::StorageAccess::LOAD,
        })
        && module.types[base].inner == TypeInner::Scalar(naga::Scalar::U32)
}

/// Read-only D3D buffer views and pulled streams are word arrays. A window
/// starts with their individual word offsets and lengths, followed by the
/// exact bytes of the bound ranges.
fn rewrite_storage_window(module: &mut naga::Module, slots: &[u32]) {
    let globals: HashMap<_, _> = module
        .global_variables
        .iter()
        .filter_map(|(handle, global)| {
            let binding = global.binding?;
            if binding.group != 3 || !window_array(module, global) {
                return None;
            }
            slots
                .iter()
                .position(|&slot| slot == binding.binding)
                .map(|index| (handle, (index * 2) as u32))
        })
        .collect();
    let Some((&first, _)) = globals.iter().next() else {
        return;
    };
    let mut window = module.global_variables[first].clone();
    window.name = Some("storage_window".into());
    window.binding.as_mut().unwrap().binding = binding::STORAGE_WINDOW;
    let window = module.global_variables.append(window, Span::UNDEFINED);
    for (_, function) in module.functions.iter_mut() {
        rewrite_window_function(function, window, &globals);
    }
    for entry in &mut module.entry_points {
        rewrite_window_function(&mut entry.function, window, &globals);
    }
}

fn rewrite_window_function(
    function: &mut naga::Function,
    window: Handle<naga::GlobalVariable>,
    globals: &HashMap<Handle<naga::GlobalVariable>, u32>,
) {
    let old = std::mem::take(&mut function.expressions);
    let arena = &mut function.expressions;
    let window = arena.append(E::GlobalVariable(window), Span::UNDEFINED);
    // Constant indices must stay outside the remapped Emit ranges.
    let literals: HashMap<_, _> = old.iter().filter_map(|(handle, expr)| match *expr {
        E::AccessIndex { base, index }
            if matches!(old[base], E::GlobalVariable(g) if globals.contains_key(&g)) =>
                Some((handle, arena.append(E::Literal(naga::Literal::U32(index)), Span::UNDEFINED))),
        _ => None,
    }).collect();
    let mut map = Vec::with_capacity(old.len());
    let mut starts = Vec::with_capacity(old.len());
    for (handle, original) in old.iter() {
        starts.push(arena.len() as u32);
        let mut expr = original.clone();
        map_expression(&mut expr, &map);
        let base = match *original {
            E::Access { base, .. } | E::AccessIndex { base, .. } | E::ArrayLength(base) => {
                Some(base)
            }
            _ => None,
        };
        if let Some(E::GlobalVariable(global)) = base.map(|base| &old[base])
            && let Some(&field) = globals.get(global)
        {
            let length = matches!(expr, E::ArrayLength(_));
            let metadata = arena.append(
                E::AccessIndex {
                    base: window,
                    index: field + u32::from(length),
                },
                Span::UNDEFINED,
            );
            expr = if length {
                E::Load { pointer: metadata }
            } else {
                let offset = arena.append(E::Load { pointer: metadata }, Span::UNDEFINED);
                let index = match expr {
                    E::Access { index, .. } => arena.append(
                        E::As {
                            expr: index,
                            kind: naga::ScalarKind::Uint,
                            convert: Some(4),
                        },
                        Span::UNDEFINED,
                    ),
                    _ => literals[&handle],
                };
                let index = arena.append(
                    E::Binary {
                        op: naga::BinaryOperator::Add,
                        left: offset,
                        right: index,
                    },
                    Span::UNDEFINED,
                );
                E::Access {
                    base: window,
                    index,
                }
            };
        }
        map.push(arena.append(expr, Span::UNDEFINED));
    }
    for (_, local) in function.local_variables.iter_mut() {
        if let Some(init) = &mut local.init {
            *init = map[init.index()];
        }
    }
    function.named_expressions.clear();
    map_block(&mut function.body, &map, &starts, arena);
}

fn rewrite_heap(
    module: &mut naga::Module,
    words: u32,
    uniforms: u32,
    counts: [u32; 4],
    layout: &binding::PushLayout,
) -> Result<Vec<Patch>> {
    let mut patches = Vec::new();
    let mut layouter = naga::proc::Layouter::default();
    layouter
        .update(module.to_ctx())
        .map_err(|e| Error::Compile(e.to_string()))?;
    let shapes: HashMap<_, _> = module
        .global_variables
        .iter()
        .filter(|(_, g)| matches!(g.space, naga::AddressSpace::Storage { .. }))
        .map(|(h, g)| (h, storage_shape(module, g.ty, &layouter)))
        .collect();
    let uint = module.types.insert(
        Type {
            name: None,
            inner: TypeInner::Scalar(naga::Scalar::U32),
        },
        Span::UNDEFINED,
    );
    // Named, so a shader's own `array<u32, N>` (say in workgroup memory, which
    // takes no explicit layout) stays a separate type.
    let array = module.types.insert(
        Type {
            name: Some("binding_indices".into()),
            inner: TypeInner::Array {
                base: uint,
                size: naga::ArraySize::Constant(std::num::NonZeroU32::new(words).unwrap()),
                stride: 4,
            },
        },
        Span::UNDEFINED,
    );
    let ty = module.types.insert(
        Type {
            name: None,
            inner: TypeInner::Struct {
                members: vec![naga::StructMember {
                    name: None,
                    ty: array,
                    binding: None,
                    offset: 0,
                }],
                span: words * 4,
            },
        },
        Span::UNDEFINED,
    );
    let push = module.global_variables.append(
        naga::GlobalVariable {
            name: Some("binding_indices".into()),
            space: naga::AddressSpace::Immediate,
            binding: None,
            ty,
            init: None,
            memory_decorations: Default::default(),
        },
        Span::UNDEFINED,
    );
    let mut globals = HashMap::new();
    let mut shared = HashMap::new();
    for (handle, global) in module.global_variables.iter_mut() {
        let Some(binding) = &mut global.binding else {
            continue;
        };
        if binding.group == 4 {
            continue;
        }
        let group = binding.group;
        let slot = binding.binding;
        if group == 0 {
            if slot >= uniforms {
                return Err(Error::Compile(
                    "uniform slot exceeds device descriptor-set limit".into(),
                ));
            }
            binding.group = slot + 1;
            binding.binding = 0;
            continue;
        }
        let key = (group, slot);
        let mut constant = |part| {
            let init = module
                .global_expressions
                .append(E::Literal(naga::Literal::U32(0)), Span::UNDEFINED);
            patches.push(Patch {
                init,
                binding: key,
                part,
            });
            module.constants.append(
                naga::Constant {
                    name: None,
                    ty: uint,
                    init,
                },
                Span::UNDEFINED,
            )
        };
        let word = constant(Part::Word);
        let shift = constant(Part::Shift);
        let offset = shapes.get(&handle).map(|_| constant(Part::Offset));
        binding.group = 0;
        binding.binding = match group {
            1 => 0,
            2 => 1,
            3 if matches!(module.types[global.ty].inner, TypeInner::Image { .. }) => 2,
            3 => 3,
            _ => unreachable!(),
        };
        let shape = shapes.get(&handle).cloned();
        let element = shape.as_ref().is_some_and(|s| s.path.is_none());
        let wrapped = shape.is_some()
            && (element || !matches!(module.types[global.ty].inner, TypeInner::Struct { .. }));
        let base_type = if element {
            module.types.insert(
                Type {
                    name: None,
                    inner: TypeInner::Array {
                        base: global.ty,
                        size: naga::ArraySize::Dynamic,
                        stride: shape.as_ref().unwrap().stride,
                    },
                },
                Span::UNDEFINED,
            )
        } else if matches!(module.types[global.ty].inner, TypeInner::Array { .. }) {
            let TypeInner::Array { base, stride, .. } = module.types[global.ty].inner else {
                unreachable!()
            };
            module.types.insert(
                Type {
                    name: None,
                    inner: TypeInner::Array {
                        base,
                        size: naga::ArraySize::Dynamic,
                        stride,
                    },
                },
                Span::UNDEFINED,
            )
        } else {
            global.ty
        };
        let base = if wrapped {
            module.types.insert(
                Type {
                    name: None,
                    inner: TypeInner::Struct {
                        members: vec![naga::StructMember {
                            name: None,
                            ty: base_type,
                            binding: None,
                            offset: 0,
                        }],
                        span: if element {
                            shape.as_ref().unwrap().stride
                        } else {
                            layouter[global.ty].size
                        },
                    },
                },
                Span::UNDEFINED,
            )
        } else {
            base_type
        };
        let array = module.types.insert(
            Type {
                name: None,
                inner: TypeInner::BindingArray {
                    base,
                    size: naga::ArraySize::Constant(
                        std::num::NonZeroU32::new(counts[binding.binding as usize]).unwrap(),
                    ),
                },
            },
            Span::UNDEFINED,
        );
        global.ty = array;
        // One variable per heap binding and type: older Mali drivers read
        // descriptors only through the first of several aliasing variables.
        let variable = *shared
            .entry((
                binding.binding,
                array,
                global.space,
                global.memory_decorations,
            ))
            .or_insert(handle);
        globals.insert(
            handle,
            Global {
                variable,
                word,
                shift,
                offset,
                length: layout.field(group, slot).and_then(|field| {
                    field
                        .storage
                        .filter(|(_, s)| s.query_length)
                        .map(|(word, _)| word + 1)
                }),
                mask: if counts[binding.binding as usize] <= 65536 {
                    65535
                } else {
                    u32::MAX
                },
                wrapped,
                shape,
            },
        );
    }
    for (_, function) in module.functions.iter_mut() {
        rewrite_function(function, &globals, push);
    }
    for entry in &mut module.entry_points {
        rewrite_function(&mut entry.function, &globals, push);
    }
    Ok(patches)
}
struct Global {
    /// The variable all aliases of this binding and type access.
    variable: Handle<naga::GlobalVariable>,
    word: Handle<naga::Constant>,
    shift: Handle<naga::Constant>,
    offset: Option<Handle<naga::Constant>>,
    length: Option<u32>,
    mask: u32,
    wrapped: bool,
    shape: Option<StorageShape>,
}
fn rewrite_function(
    function: &mut naga::Function,
    globals: &HashMap<Handle<naga::GlobalVariable>, Global>,
    push: Handle<naga::GlobalVariable>,
) {
    let old = std::mem::take(&mut function.expressions);
    let mut replacements = HashMap::new();
    let mut offsets = HashMap::new();
    let mut lengths = HashMap::new();
    let mut prefix = naga::Block::new();
    for (_, expr) in old.iter() {
        let E::GlobalVariable(global) = *expr else {
            continue;
        };
        let Some(resource) = globals.get(&global) else {
            continue;
        };
        if replacements.contains_key(&global) {
            continue;
        }
        let arena = &mut function.expressions;
        let base = arena.append(E::GlobalVariable(resource.variable), Span::UNDEFINED);
        let pc = arena.append(E::GlobalVariable(push), Span::UNDEFINED);
        let word = arena.append(E::Constant(resource.word), Span::UNDEFINED);
        let shift = arena.append(E::Constant(resource.shift), Span::UNDEFINED);
        let mask = arena.append(
            E::Literal(naga::Literal::U32(resource.mask)),
            Span::UNDEFINED,
        );
        let offset_word = resource
            .offset
            .map(|constant| arena.append(E::Constant(constant), Span::UNDEFINED));
        let start = arena.len();
        let member = arena.append(E::AccessIndex { base: pc, index: 0 }, Span::UNDEFINED);
        let pointer = arena.append(
            E::Access {
                base: member,
                index: word,
            },
            Span::UNDEFINED,
        );
        let index = arena.append(E::Load { pointer }, Span::UNDEFINED);
        let index = arena.append(
            E::Binary {
                op: naga::BinaryOperator::ShiftRight,
                left: index,
                right: shift,
            },
            Span::UNDEFINED,
        );
        let index = arena.append(
            E::Binary {
                op: naga::BinaryOperator::And,
                left: index,
                right: mask,
            },
            Span::UNDEFINED,
        );
        let access = arena.append(E::Access { base, index }, Span::UNDEFINED);
        let mut access = if resource.wrapped {
            arena.append(
                E::AccessIndex {
                    base: access,
                    index: 0,
                },
                Span::UNDEFINED,
            )
        } else {
            access
        };
        if let Some(word) = offset_word {
            let pointer = arena.append(
                E::Access {
                    base: member,
                    index: word,
                },
                Span::UNDEFINED,
            );
            let offset = arena.append(E::Load { pointer }, Span::UNDEFINED);
            offsets.insert(global, offset);
            if let Some(index) = resource.length {
                let pointer = arena.append(
                    E::AccessIndex {
                        base: member,
                        index,
                    },
                    Span::UNDEFINED,
                );
                lengths.insert(global, pointer);
            }
            if resource.shape.as_ref().unwrap().path.is_none() {
                access = arena.append(
                    E::Access {
                        base: access,
                        index: offset,
                    },
                    Span::UNDEFINED,
                );
            }
        }
        prefix.push(
            naga::Statement::Emit(naga::Range::from_index_range(
                start as u32..arena.len() as u32,
                arena,
            )),
            Span::UNDEFINED,
        );
        replacements.insert(global, access);
    }
    // Track the original pointers to each outer storage array. Nested indices
    // retain their original meaning; the span offset is applied exactly once.
    let mut paths: HashMap<H, (Handle<naga::GlobalVariable>, Vec<u32>)> = HashMap::new();
    let mut arrays = HashMap::new();
    let mut literals = HashMap::new();
    for (handle, expr) in old.iter() {
        let path = match *expr {
            E::GlobalVariable(global) if offsets.contains_key(&global) => {
                Some((global, Vec::new()))
            }
            E::AccessIndex { base, index } => paths.get(&base).map(|(g, path)| {
                let mut path = path.clone();
                path.push(index);
                (*g, path)
            }),
            _ => None,
        };
        if let Some((global, path)) = path {
            if globals[&global].shape.as_ref().unwrap().path.as_ref() == Some(&path) {
                arrays.insert(handle, global);
            }
            paths.insert(handle, (global, path));
        }
        if let E::AccessIndex { base, index } = *expr
            && arrays.contains_key(&base)
        {
            literals.insert(
                handle,
                function
                    .expressions
                    .append(E::Literal(naga::Literal::U32(index)), Span::UNDEFINED),
            );
        }
    }
    let mut map = Vec::new();
    let mut starts = Vec::new();
    for (handle, expr) in old.iter() {
        if let E::GlobalVariable(global) = expr
            && let Some(&replacement) = replacements.get(global)
        {
            map.push(replacement);
            starts.push(replacement.index() as u32);
            continue;
        }
        let start = function.expressions.len() as u32;
        let mut expr = expr.clone();
        map_expression(&mut expr, &map);
        match old[handle] {
            E::Access { base, .. } | E::AccessIndex { base, .. } if arrays.contains_key(&base) => {
                let index = match expr {
                    E::Access { index, .. } => function.expressions.append(
                        E::As {
                            expr: index,
                            kind: naga::ScalarKind::Uint,
                            convert: Some(4),
                        },
                        Span::UNDEFINED,
                    ),
                    _ => literals[&handle],
                };
                let index = function.expressions.append(
                    E::Binary {
                        op: naga::BinaryOperator::Add,
                        left: index,
                        right: offsets[&arrays[&base]],
                    },
                    Span::UNDEFINED,
                );
                expr = E::Access {
                    base: map[base.index()],
                    index,
                };
            }
            E::ArrayLength(base)
                if let Some(&pointer) = arrays.get(&base).and_then(|g| lengths.get(g)) =>
            {
                // The heap descriptor spans the allocation, not the bound window.
                expr = E::Load { pointer };
            }
            E::ArrayLength(base) if arrays.contains_key(&base) => {
                let length = function.expressions.append(expr, Span::UNDEFINED);
                expr = E::Binary {
                    op: naga::BinaryOperator::Subtract,
                    left: length,
                    right: offsets[&arrays[&base]],
                };
            }
            _ => {}
        }
        starts.push(start);
        map.push(function.expressions.append(expr, Span::UNDEFINED));
    }
    for (_, local) in function.local_variables.iter_mut() {
        if let Some(init) = &mut local.init {
            *init = map[init.index()];
        }
    }
    function.named_expressions.clear();
    map_block(&mut function.body, &map, &starts, &function.expressions);
    prefix.extend_block(std::mem::take(&mut function.body));
    function.body = prefix;
}
type H = Handle<E>;
fn map_expression(expr: &mut E, map: &[H]) {
    let m = |h: &mut H| *h = map[h.index()];
    let o = |h: &mut Option<H>| {
        if let Some(h) = h {
            m(h);
        }
    };
    match expr {
        E::Compose { components, .. } => {
            for h in components {
                m(h);
            }
        }
        E::Access { base, index } => {
            m(base);
            m(index);
        }
        E::AccessIndex { base, .. } => m(base),
        E::Splat { value, .. } => m(value),
        E::Swizzle { vector, .. } => m(vector),
        E::Load { pointer } => m(pointer),
        E::ImageSample {
            image,
            sampler,
            coordinate,
            array_index,
            offset,
            level,
            depth_ref,
            ..
        } => {
            m(image);
            m(sampler);
            m(coordinate);
            o(array_index);
            o(offset);
            o(depth_ref);
            match level {
                naga::SampleLevel::Exact(h) | naga::SampleLevel::Bias(h) => m(h),
                naga::SampleLevel::Gradient { x, y } => {
                    m(x);
                    m(y);
                }
                _ => {}
            }
        }
        E::ImageLoad {
            image,
            coordinate,
            array_index,
            sample,
            level,
        } => {
            m(image);
            m(coordinate);
            o(array_index);
            o(sample);
            o(level);
        }
        E::ImageQuery { image, query } => {
            m(image);
            if let naga::ImageQuery::Size { level } = query {
                o(level);
            }
        }
        E::Unary { expr, .. }
        | E::Derivative { expr, .. }
        | E::As { expr, .. }
        | E::ArrayLength(expr) => m(expr),
        E::Binary { left, right, .. } => {
            m(left);
            m(right);
        }
        E::Select {
            condition,
            accept,
            reject,
        } => {
            m(condition);
            m(accept);
            m(reject);
        }
        E::Relational { argument, .. } => m(argument),
        E::Math {
            arg,
            arg1,
            arg2,
            arg3,
            ..
        } => {
            m(arg);
            o(arg1);
            o(arg2);
            o(arg3);
        }
        E::RayQueryGetIntersection { query, .. } | E::RayQueryVertexPositions { query, .. } => {
            m(query)
        }
        E::CooperativeLoad { data, .. } => {
            m(&mut data.pointer);
            m(&mut data.stride);
        }
        E::CooperativeMultiplyAdd { a, b, c } => {
            m(a);
            m(b);
            m(c);
        }
        _ => {}
    }
}
fn map_block(block: &mut naga::Block, map: &[H], starts: &[u32], arena: &naga::Arena<E>) {
    let m = |h: &mut H| *h = map[h.index()];
    let o = |h: &mut Option<H>| {
        if let Some(h) = h {
            m(h);
        }
    };
    for stmt in block.iter_mut() {
        use naga::Statement as S;
        match stmt {
            S::Emit(range) => {
                if let Some((a, b)) = range.first_and_last() {
                    *range = naga::Range::from_index_range(
                        starts[a.index()]..map[b.index()].index() as u32 + 1,
                        arena,
                    );
                }
            }
            S::Block(b) => map_block(b, map, starts, arena),
            S::If {
                condition,
                accept,
                reject,
            } => {
                m(condition);
                map_block(accept, map, starts, arena);
                map_block(reject, map, starts, arena);
            }
            S::Switch { selector, cases } => {
                m(selector);
                for c in cases {
                    map_block(&mut c.body, map, starts, arena);
                }
            }
            S::Loop {
                body,
                continuing,
                break_if,
            } => {
                map_block(body, map, starts, arena);
                map_block(continuing, map, starts, arena);
                o(break_if);
            }
            S::Return { value } => o(value),
            S::Store { pointer, value } => {
                m(pointer);
                m(value);
            }
            S::ImageStore {
                image,
                coordinate,
                array_index,
                value,
            } => {
                m(image);
                m(coordinate);
                o(array_index);
                m(value);
            }
            S::ImageAtomic {
                image,
                coordinate,
                array_index,
                fun,
                value,
                result,
            } => {
                m(image);
                m(coordinate);
                o(array_index);
                m(value);
                o(result);
                if let naga::AtomicFunction::Exchange { compare } = fun {
                    o(compare);
                }
            }
            S::Atomic {
                pointer,
                fun,
                value,
                result,
            } => {
                m(pointer);
                m(value);
                o(result);
                if let naga::AtomicFunction::Exchange { compare } = fun {
                    o(compare);
                }
            }
            S::WorkGroupUniformLoad { pointer, result } => {
                m(pointer);
                m(result);
            }
            S::Call {
                arguments, result, ..
            } => {
                for h in arguments {
                    m(h);
                }
                o(result);
            }
            S::RayQuery { query, fun } => {
                m(query);
                match fun {
                    naga::RayQueryFunction::Initialize {
                        acceleration_structure,
                        descriptor,
                    } => {
                        m(acceleration_structure);
                        m(descriptor);
                    }
                    naga::RayQueryFunction::Proceed { result } => m(result),
                    naga::RayQueryFunction::GenerateIntersection { hit_t } => m(hit_t),
                    _ => {}
                }
            }
            S::SubgroupBallot { result, predicate } => {
                m(result);
                o(predicate);
            }
            S::SubgroupCollectiveOperation {
                argument, result, ..
            } => {
                m(argument);
                m(result);
            }
            S::SubgroupGather {
                mode,
                argument,
                result,
            } => {
                m(argument);
                m(result);
                match mode {
                    naga::GatherMode::Broadcast(h)
                    | naga::GatherMode::Shuffle(h)
                    | naga::GatherMode::ShuffleDown(h)
                    | naga::GatherMode::ShuffleUp(h)
                    | naga::GatherMode::ShuffleXor(h)
                    | naga::GatherMode::QuadBroadcast(h) => m(h),
                    _ => {}
                }
            }
            S::CooperativeStore { target, data } => {
                m(target);
                m(&mut data.pointer);
                m(&mut data.stride);
            }
            S::RayPipelineFunction(naga::RayPipelineFunction::TraceRay {
                acceleration_structure,
                descriptor,
                payload,
            }) => {
                m(acceleration_structure);
                m(descriptor);
                m(payload);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod video_tests {
    use super::*;

    #[test]
    fn video_pair_becomes_one_combined_descriptor() {
        let (device, _queue) = test_device!(DeviceOptions {
            software: !cfg!(target_os = "android"),
            validation: !cfg!(target_os = "android"),
            ..DeviceOptions::default()
        });
        let source = r#"
            @group(4) @binding(0) var video: texture_2d<f32>;
            @group(4) @binding(1) var filtering: sampler;
            @group(0) @binding(3) var<uniform> scale: vec4<f32>;
            @vertex fn vs() -> @builtin(position) vec4<f32> { return vec4(0., 0., 0., 1.); }
            @fragment fn fs(@builtin(position) p: vec4<f32>) -> @location(0) vec4<f32> {
                return textureSampleLevel(video, filtering, p.xy * scale.xy, 0.);
            }
        "#;
        let compiled = crate::shader::precompile(
            source,
            &[Binding {
                slot: 3,
                kind: BindingKind::UniformBuffer,
                stages: Stages::FRAGMENT,
            }],
        )
        .unwrap();
        for precompiled in [false, true] {
            for heap in [false, true] {
                let mut module = if precompiled {
                    crate::shader::compile::parse_spirv(&compiled.spirv).unwrap()
                } else {
                    naga::front::wgsl::parse_str(source).unwrap()
                };
                let video: Vec<_> = module
                    .global_variables
                    .iter()
                    .filter_map(|(h, g)| {
                        g.binding
                            .as_ref()
                            .is_some_and(|b| b.group == 4)
                            .then_some(h)
                    })
                    .collect();
                if heap {
                    rewrite_heap(&mut module, 32, 4, [16; 4], &binding::PushLayout::default())
                        .unwrap();
                } else {
                    for (_, global) in module.global_variables.iter_mut() {
                        if let Some(binding) = &mut global.binding
                            && binding.group != 4
                        {
                            binding.binding = binding.binding * 4 + binding.group;
                            binding.group = 0;
                        }
                    }
                }
                for set in [5, 6] {
                    let mut module = module.clone();
                    for &global in &video {
                        module.global_variables[global]
                            .binding
                            .as_mut()
                            .unwrap()
                            .group = set;
                    }
                    for entry in [
                        None,
                        Some(naga::back::spv::PipelineOptions {
                            shader_stage: naga::ShaderStage::Vertex,
                            entry_point: "vs".into(),
                        }),
                        Some(naga::back::spv::PipelineOptions {
                            shader_stage: naga::ShaderStage::Fragment,
                            entry_point: "fs".into(),
                        }),
                    ] {
                        let mut words =
                            lower(&module, entry.as_ref(), heap, device.inner.0.caps.ieee_f32)
                                .unwrap();
                        combine_video_sampler(&mut words, set);
                        // Vulkan validation checks the resulting combined-image SPIR-V.
                        let handle = unsafe {
                            device.inner.0.device.create_shader_module(
                                &vk::ShaderModuleCreateInfo::default().code(&words),
                                None,
                            )
                        }
                        .unwrap();
                        unsafe {
                            device.inner.0.device.destroy_shader_module(handle, None);
                        }
                        // The combined declaration is the only descriptor in the appended set.
                        let mut at = 5;
                        let mut descriptors = 0;
                        let mut combined_loads = 0;
                        while at < words.len() {
                            let count = (words[at] >> 16) as usize;
                            match words[at] & 0xffff {
                                71 if words[at + 2] == 34 && words[at + 3] == set => {
                                    descriptors += 1
                                }
                                83 => combined_loads += 1,
                                _ => {}
                            }
                            at += count;
                        }
                        let sampled = usize::from(
                            entry
                                .as_ref()
                                .is_none_or(|e| e.shader_stage == naga::ShaderStage::Fragment),
                        );
                        assert_eq!(descriptors, sampled);
                        assert_eq!(combined_loads, sampled);
                    }
                }
            }
        }
    }

    #[test]
    fn spirv_cache_reuses_entries_and_evicts_least_recently_used() {
        let mut cache = SpirvCache::with_capacity(2);
        let key = |id: u64| SpirvCacheKey {
            shader_id: id,
            remap: SpirvRemapKey {
                entry_index: 0,
                layout: Some(binding::PushLayout::default()),
                dense: Vec::new(),
                storage_window: Vec::new(),
                video_set: None,
                blend: None,
            },
        };
        let w1: Arc<[u32]> = Arc::from([1u32, 2, 3]);
        let w2: Arc<[u32]> = Arc::from([4u32, 5, 6]);
        let w3: Arc<[u32]> = Arc::from([7u32, 8, 9]);
        cache.insert(key(1), w1.clone());
        cache.insert(key(2), w2.clone());
        assert_eq!(cache.len(), 2);
        // Touch key 1 so key 2 becomes LRU.
        let hit = cache.get(&key(1)).expect("key 1 cached");
        assert!(Arc::ptr_eq(&hit, &w1));
        cache.insert(key(3), w3.clone());
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&key(1)).is_some());
        assert!(cache.get(&key(2)).is_none());
        assert!(cache.get(&key(3)).is_some());
    }
}
