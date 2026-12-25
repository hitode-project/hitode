use super::*;
pub(super) use crate::shader::compile::{
    ARGUMENTS, Location, Register, Remap, SIZES, Used, binding_group, compile_error, index,
};

#[derive(Clone)]
pub(crate) struct Shader(Arc<ShaderData>);
struct ShaderData {
    identity: u64,
    entries: Vec<Function>,
}
pub(super) struct Function {
    pub name: String,
    pub stage: Stage,
    pub raw: Object<dyn MTLFunction>,
    pub depthless: Option<Object<dyn MTLFunction>>,
    pub workgroup: [u32; 3],
    /// Bytes of each threadgroup argument, by index.
    pub threadgroup: Box<[u32]>,
    /// Native indices the entry reads; `None` for precompiled libraries, whose
    /// pipelines use their declared bindings.
    pub used: Option<Used>,
    /// Storage buffer index of each entry in naga's byte-size table at
    /// `buffer(SIZES)`; `None` for runtime arrays the entry does not use.
    pub sizes: Option<Box<[Option<u8>]>>,
    pub remap: Option<Arc<Remapped>>,
}

pub(super) struct Remapped {
    pub layout: Remap,
    pub function: Object<dyn MTLFunction>,
}

fn without_fragment_depth(
    module: &naga::Module,
    entry_name: &str,
    capabilities: naga::valid::Capabilities,
) -> Option<(naga::Module, naga::valid::ModuleInfo)> {
    let mut module = module.clone();
    let index = module
        .entry_points
        .iter()
        .position(|ep| ep.stage == naga::ShaderStage::Fragment && ep.name == entry_name)?;
    {
        let ep = &mut module.entry_points[index];
        let result = ep.function.result.as_mut()?;
        let old_type = result.ty;
        let naga::TypeInner::Struct { members, span } = &module.types[old_type].inner else {
            return None;
        };
        let depth_index = members.iter().position(|member| {
            matches!(
                member.binding,
                Some(naga::Binding::BuiltIn(naga::BuiltIn::FragDepth))
            )
        })?;
        let mut members = members.clone();
        members.remove(depth_index);
        let span = *span;
        let ty = module.types.insert(
            naga::Type {
                name: None,
                inner: naga::TypeInner::Struct { members, span },
            },
            naga::Span::UNDEFINED,
        );
        result.ty = ty;
        for (_, expression) in ep.function.expressions.iter_mut() {
            if let naga::Expression::Compose {
                ty: composed,
                components,
            } = expression
                && *composed == old_type
            {
                components.remove(depth_index);
                *composed = ty;
            }
        }
    }
    module
        .entry_points
        .retain(|ep| ep.name == entry_name && ep.stage == naga::ShaderStage::Fragment);
    if module.entry_points.is_empty() {
        return None;
    }
    let info = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), capabilities)
        .validate(&module)
        .ok()?;
    Some((module, info))
}

fn version() -> (u8, u8) {
    if objc2::available!(macos = 26.0, ios = 26.0) {
        (4, 0)
    } else if objc2::available!(macos = 15.0, ios = 18.0) {
        (3, 2)
    } else if objc2::available!(macos = 14.0, ios = 17.0) {
        (3, 1)
    } else if objc2::available!(macos = 13.0, ios = 16.0) {
        (3, 0)
    } else if objc2::available!(macos = 12.0, ios = 15.0) {
        (2, 4)
    } else if objc2::available!(macos = 11.0, ios = 14.0) {
        (2, 3)
    } else if objc2::available!(macos = 10.15, ios = 13.0) {
        (2, 2)
    } else {
        (2, 1)
    }
}

impl Device {
    pub(crate) fn create_shader(&self, desc: ShaderDesc<'_>) -> Result<crate::Shader> {
        self.check()?;
        // These synchronous calls stay on the caller (the compile pool).
        objc2::rc::autoreleasepool(|_| {
            let compact = matches!(&desc.source, Source::CompactIr(_));
            let module = match desc.source {
                Source::Wgsl(source) => naga::front::wgsl::parse_str(source)
                    .map_err(|e| compile_error("WGSL", e.emit_to_string(source)))?,
                Source::Ir(module) | Source::CompactIr(module) => *module,
                Source::Precompiled {
                    metal,
                    entries: names,
                    ..
                } => {
                    let library = if metal.starts_with(b"MTLB") {
                        let file = pipeline::TemporaryFile::new()?;
                        std::fs::write(&file.0, metal).map_err(pipeline::io_error)?;
                        self.0.raw.newLibraryWithURL_error(&file.url())
                    } else {
                        let source =
                            std::str::from_utf8(metal).map_err(|e| compile_error("MSL", e))?;
                        self.library(source)
                    }
                    .map_err(|e| compile_error("Metal library", e))?;
                    let mut entries = Vec::new();
                    for entry in names {
                        let raw = library
                            .newFunctionWithName(&NSString::from_str(entry.function))
                            .ok_or_else(|| compile_error("Metal library", "missing function"))?;
                        let stage = match raw.functionType() {
                            MTLFunctionType::Vertex => Stage::Vertex,
                            MTLFunctionType::Fragment => Stage::Fragment,
                            MTLFunctionType::Kernel => Stage::Compute,
                            _ => return Err(compile_error("Metal library", "unsupported stage")),
                        };
                        entries.push(Function {
                            name: entry.name.to_owned(),
                            stage,
                            raw,
                            depthless: None,
                            workgroup: entry.workgroup,
                            threadgroup: entry.threadgroup.into(),
                            used: None,
                            sizes: None,
                            remap: None,
                        });
                    }
                    entries.sort_by(|a, b| a.name.cmp(&b.name));
                    return Ok(crate::Shader {
                        identity: desc.identity,
                        inner: Shader(Arc::new(ShaderData {
                            identity: desc.identity,
                            entries,
                        })),
                    });
                }
            };
            use naga::valid::Capabilities as Caps;
            let version = version();
            let mac = self.0.raw.supportsFamily(MTLGPUFamily::Mac2);
            let mut capabilities = Caps::SHADER_FLOAT16_IN_FLOAT32
                | Caps::EARLY_DEPTH_TEST
                | Caps::CLIP_DISTANCES
                | Caps::MULTISAMPLED_SHADING
                | Caps::DUAL_SOURCE_BLENDING
                | Caps::CUBE_ARRAY_TEXTURES
                | Caps::STORAGE_TEXTURE_16BIT_NORM_FORMATS;
            if version >= (2, 3) && (mac || self.0.raw.supportsFamily(MTLGPUFamily::Apple7)) {
                capabilities |= Caps::PRIMITIVE_INDEX;
            }
            if mac || self.0.raw.supportsFamily(MTLGPUFamily::Apple6) {
                if version >= (3, 1) {
                    capabilities |= Caps::TEXTURE_ATOMIC;
                }
                if version >= (3, 2) {
                    capabilities |= Caps::MEMORY_DECORATION_COHERENT;
                }
            }
            if self.caps().features.contains(Features::SHADER_F16) {
                capabilities |= Caps::SHADER_FLOAT16;
            }
            if self.caps().features.contains(Features::SUBGROUP) {
                capabilities |= Caps::SUBGROUP | Caps::SUBGROUP_BARRIER;
            }
            if self.caps().features.contains(Features::MATRIX_F16_8X8) {
                capabilities |= Caps::COOPERATIVE_MATRIX;
            }
            let info =
                naga::valid::Validator::new(naga::valid::ValidationFlags::all(), capabilities)
                    .validate(&module)
                    .map_err(|e| compile_error("shader validation", e))?;
            let mut entries = Vec::new();
            for ep in module.entry_points.clone() {
                let stage = match ep.stage {
                    naga::ShaderStage::Vertex => Stage::Vertex,
                    naga::ShaderStage::Fragment => Stage::Fragment,
                    naga::ShaderStage::Compute => Stage::Compute,
                    _ => return Err(compile_error(&ep.name, "unsupported stage")),
                };
                let (module, info) = naga::back::pipeline_constants::process_overrides(
                    &module,
                    &info,
                    Some((ep.stage, &ep.name)),
                    &Default::default(),
                )
                .map_err(|e| compile_error(&ep.name, e))?;
                let lowered = crate::shader::compile::metal(
                    &module,
                    &info,
                    None,
                    crate::shader::compile::Options {
                        version,
                        textures: self.caps().limits.max_sampled_images,
                        compact,
                        argument_buffers: compact
                            && self.0.raw.argumentBuffersSupport() == MTLArgumentBuffersTier::Tier2,
                        bounds: naga::proc::BoundsCheckPolicies {
                            index: naga::proc::BoundsCheckPolicy::Restrict,
                            buffer: naga::proc::BoundsCheckPolicy::Restrict,
                            image_load: naga::proc::BoundsCheckPolicy::Restrict,
                            ..Default::default()
                        },
                        zero_initialize_workgroup_memory: true,
                        force_loop_bounding: true,
                        emit_int_div_checks: true,
                    },
                )?;
                let entry = lowered.entries.into_iter().next().unwrap();
                let library = self
                    .library(&lowered.source)
                    .map_err(|e| compile_error(&ep.name, e))?;
                library.setLabel(Some(&NSString::from_str(desc.label)));
                let raw = library
                    .newFunctionWithName(&NSString::from_str(&entry.name))
                    .ok_or_else(|| compile_error(&ep.name, "missing translated entry"))?;
                let depthless = if stage == Stage::Fragment {
                    if let Some((variant, variant_info)) =
                        without_fragment_depth(&module, &ep.name, capabilities)
                    {
                        let lowered = crate::shader::compile::metal(
                            &variant,
                            &variant_info,
                            None,
                            crate::shader::compile::Options {
                                version,
                                textures: self.caps().limits.max_sampled_images,
                                compact,
                                argument_buffers: compact
                                    && self.0.raw.argumentBuffersSupport()
                                        == MTLArgumentBuffersTier::Tier2,
                                bounds: naga::proc::BoundsCheckPolicies {
                                    index: naga::proc::BoundsCheckPolicy::Restrict,
                                    buffer: naga::proc::BoundsCheckPolicy::Restrict,
                                    image_load: naga::proc::BoundsCheckPolicy::Restrict,
                                    ..Default::default()
                                },
                                zero_initialize_workgroup_memory: true,
                                force_loop_bounding: true,
                                emit_int_div_checks: true,
                            },
                        )?;
                        let library = self
                            .library(&lowered.source)
                            .map_err(|e| compile_error(&ep.name, e))?;
                        let name = &lowered.entries[0].name;
                        Some(
                            library
                                .newFunctionWithName(&NSString::from_str(name))
                                .ok_or_else(|| {
                                    compile_error(&ep.name, "missing depthless translated entry")
                                })?,
                        )
                    } else {
                        None
                    }
                } else {
                    None
                };
                entries.push(Function {
                    name: ep.name.clone(),
                    stage,
                    remap: entry.remap.map(|layout| {
                        Arc::new(Remapped {
                            layout,
                            function: raw.clone(),
                        })
                    }),
                    raw,
                    depthless,
                    workgroup: module.entry_points[0].workgroup_size,
                    threadgroup: lowered.threadgroup.into_iter().next().unwrap().into(),
                    used: Some(entry.used),
                    sizes: entry.sizes,
                });
            }
            Ok(crate::Shader {
                identity: desc.identity,
                inner: Shader(Arc::new(ShaderData {
                    identity: desc.identity,
                    entries,
                })),
            })
        })
    }
    fn library(
        &self,
        source: &str,
    ) -> std::result::Result<Object<dyn MTLLibrary>, Retained<objc2_foundation::NSError>> {
        let version = version();
        let compile = MTLCompileOptions::new();
        compile.setLanguageVersion(MTLLanguageVersion(
            ((version.0 as usize) << 16) | version.1 as usize,
        ));
        if objc2::available!(macos = 15.0, ios = 18.0) {
            compile.setMathMode(MTLMathMode::Relaxed);
        } else {
            #[allow(deprecated)]
            compile.setFastMathEnabled(false);
        }
        if objc2::available!(macos = 11.0, ios = 13.0) {
            compile.setPreserveInvariance(true);
        }
        self.0
            .raw
            .newLibraryWithSource_options_error(&NSString::from_str(source), Some(&compile))
    }
}
impl Shader {
    pub(crate) fn entry(&self, name: &str, stage: Stage) -> Result<Entry> {
        let index = self
            .0
            .entries
            .iter()
            .position(|f| f.name == name && f.stage == stage)
            .ok_or_else(|| {
                compile_error(format!("{stage:?}"), format!("entry {name} not found"))
            })?;
        Ok(Entry {
            shader: crate::Shader {
                identity: self.0.identity,
                inner: self.clone(),
            },
            index: index as u32,
            stage,
        })
    }
    pub(super) fn function(&self, entry: &Entry) -> Result<&Function> {
        self.0
            .entries
            .get(entry.index as usize)
            .filter(|f| f.stage == entry.stage)
            .ok_or_else(|| {
                compile_error(format!("{:?}", entry.stage), "invalid entry index or stage")
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    // spec: GFX-PASS-2
    fn depthless_variant_removes_fragment_depth_output() {
        let source = r#"
            struct Output {
                @location(0) color: vec4<f32>,
                @builtin(frag_depth) depth: f32,
            }
            @fragment fn other() -> @location(0) vec4<f32> {
                return vec4<f32>(0.0);
            }
            @fragment fn fs() -> Output {
                return Output(vec4<f32>(1.0), 0.25);
            }
        "#;
        let module = naga::front::wgsl::parse_str(source).unwrap();
        let (variant, variant_info) =
            without_fragment_depth(&module, "fs", naga::valid::Capabilities::all()).unwrap();
        assert_eq!(variant.entry_points.len(), 1);
        assert_eq!(variant.entry_points[0].name, "fs");
        let ep = &variant.entry_points[0];
        let naga::TypeInner::Struct { members, .. } =
            &variant.types[ep.function.result.as_ref().unwrap().ty].inner
        else {
            panic!("fragment output must remain a struct");
        };
        assert_eq!(members.len(), 1);
        assert!(matches!(
            members[0].binding,
            Some(naga::Binding::Location { .. })
        ));
        let lowered = crate::shader::compile::metal(
            &variant,
            &variant_info,
            None,
            crate::shader::compile::Options {
                version: (3, 0),
                textures: 128,
                compact: false,
                argument_buffers: false,
                bounds: naga::proc::BoundsCheckPolicies::default(),
                zero_initialize_workgroup_memory: true,
                force_loop_bounding: true,
                emit_int_div_checks: true,
            },
        )
        .unwrap();
        assert_eq!(lowered.entries.len(), 1);
        assert!(!lowered.source.contains("[[depth("));
    }
}
