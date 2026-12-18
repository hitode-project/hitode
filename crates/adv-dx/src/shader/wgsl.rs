//! Direct WGSL emission for vertex, pixel and compute shaders.

mod alu;
mod interface;
pub(crate) mod legacy;
mod memory;
#[cfg(feature = "gpu")]
pub(crate) mod pulled;
mod variant_interface;

#[cfg(feature = "gpu")]
pub(crate) use memory::clear_pattern;
pub use variant_interface::STATISTICS_SLOT;

use super::{
    analysis::{Reflection, uav},
    ir::*,
};
use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BindingLocation {
    pub register: Register,
    pub slot: u32,
    pub group: u32,
    pub binding: u32,
    pub sampler_min_lod_bits: Option<u32>,
    pub point_sampler: bool,
}

#[derive(Clone, Debug)]
pub struct Translation {
    pub source: String,
    pub entry_point: &'static str,
    pub reflection: Reflection,
    pub locations: Vec<BindingLocation>,
    /// UAV slot and group 3 binding of each separate 32-bit counter.
    pub counters: Vec<(u32, u32)>,
    #[cfg(feature = "gpu")]
    pub(crate) per_sample_uav_effects: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Options<'a> {
    /// Formats of the typed UAV views, keyed by their DXBC register slot.
    pub storage_formats: &'a [(u32, naga::StorageFormat)],
    /// Typed buffer SRV formats, keyed by their DXBC register slot.
    pub buffer_formats: &'a [(u32, naga::StorageFormat)],
    /// Typed RGB buffer SRVs use three stored channels and an implicit alpha.
    pub rgb_buffers: &'a [u32],
    /// Logical element counts of subword views, whose bindings include padding.
    pub buffer_elements: &'a [(Register, u32, u32)],
    /// Linear UAV views keyed by slot, with XYZ extent and row pitch in texels.
    pub storage_extents: &'a [(u32, [u32; 4])],
    pub storage_slices: &'a [(u32, std::ops::Range<u32>)],
    pub image_atomics: bool,
    /// A8 UAVs and color attachments use the backend's red channel.
    pub alpha_uavs: u32,
    pub alpha_targets: u32,
    /// Shader resource slots with no bound view.
    pub unbound_srvs: u128,
    /// Unordered access slots with no bound view.
    pub unbound_uavs: u64,
    pub lod_samplers: &'a [(u32, LodSampler)],
    pub texture_lods: &'a [TextureLod],
    pub border_samplers: &'a [BorderSampler],
    pub border_textures: &'a [BorderTexture],
    pub depth_textures: &'a [u32],
    pub depth24_textures: &'a [u32],
    /// Color views whose comparison operations compare regular sampled texels.
    pub color_comparison: &'a [u32],
    pub exact_unorm: &'a [(u32, [u8; 4])],
    pub manual_filter: &'a [u32],
    pub manual_samplers: &'a [BorderSampler],
    pub raster_samples: u32,
    /// Fragment coverage mask when the backend has no fixed-function mask.
    pub raster_sample_mask: u32,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Self {
            storage_formats: &[],
            buffer_formats: &[],
            rgb_buffers: &[],
            buffer_elements: &[],
            storage_extents: &[],
            storage_slices: &[],
            image_atomics: false,
            alpha_uavs: 0,
            alpha_targets: 0,
            unbound_srvs: 0,
            unbound_uavs: 0,
            lod_samplers: &[],
            texture_lods: &[],
            border_samplers: &[],
            border_textures: &[],
            depth_textures: &[],
            depth24_textures: &[],
            color_comparison: &[],
            exact_unorm: &[],
            manual_filter: &[],
            manual_samplers: &[],
            raster_samples: 1,
            raster_sample_mask: u32::MAX,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LodSampler {
    pub bias: f32,
    pub min: f32,
    pub max: f32,
    pub max_anisotropy: u16,
    pub round_mip: bool,
    pub shader_bias: bool,
    pub point: bool,
    pub linear_comparison: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct TextureLod {
    pub slot: u32,
    pub minimum: f32,
    pub last: u32,
    pub default_alpha: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct BorderSampler {
    pub slot: u32,
    pub axes: [bool; 3],
    pub color: [f32; 4],
    pub linear: [bool; 3],
    pub lod: LodSampler,
    pub comparison: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BorderChannel {
    Missing,
    Float,
    Unorm(u8),
    Snorm(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BorderTexture {
    pub slot: u32,
    pub channels: [BorderChannel; 4],
}

// Floating-point options are emitted as literals or bit patterns. Preserve
// signed zero and compare NaNs by their bits as well.
#[cfg(feature = "gpu")]
macro_rules! option_key {
    ($ty:ty, |$value:ident| $key:expr) => {
        impl PartialEq for $ty {
            fn eq(&self, other: &Self) -> bool {
                let key = |$value: &Self| $key;
                key(self) == key(other)
            }
        }

        impl Eq for $ty {}

        impl std::hash::Hash for $ty {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                let $value = self;
                std::hash::Hash::hash(&$key, state);
            }
        }
    };
}

#[cfg(feature = "gpu")]
option_key!(LodSampler, |s| (
    s.bias.to_bits(),
    s.min.to_bits(),
    s.max.to_bits(),
    s.max_anisotropy,
    s.round_mip,
    s.shader_bias,
    s.point,
    s.linear_comparison,
));
#[cfg(feature = "gpu")]
option_key!(TextureLod, |t| (
    t.slot,
    t.minimum.to_bits(),
    t.last,
    t.default_alpha,
));
#[cfg(feature = "gpu")]
option_key!(BorderSampler, |s| (
    s.slot,
    s.axes,
    s.color.map(f32::to_bits),
    s.linear,
    s.lod,
    s.comparison,
));

pub fn emit(module: &Module, options: Options<'_>) -> Result<Translation, Error> {
    let (module, reflection) = passes::prepare(module)?;
    emit_entry(module, reflection, options, None)
}

/// Emit a raster or compute entry using the variant selected for this draw.
#[cfg(feature = "gpu")]
pub fn emit_variant(
    module: &Module,
    variant: &super::variant::Variant,
    fragment: Option<&Reflection>,
    options: Options<'_>,
) -> Result<Translation, Error> {
    let (mut module, mut reflection) = passes::prepare(module)?;
    let interface = passes::variant::apply(&mut module, &reflection, variant, fragment)?;
    if interface.pulled || variant.storage_varyings() {
        return Err(Error::Invalid("pulled shader requires an expansion plan"));
    }
    set_early_tests(&mut reflection, variant.early_tests());
    emit_entry(
        module,
        reflection,
        Options {
            storage_formats: variant.storage_formats(),
            ..options
        },
        Some(&interface),
    )
}

/// Emit the pixel stage for an expanded primitive with storage-backed inputs.
#[cfg(feature = "gpu")]
pub fn emit_expanded_fragment(
    module: &Module,
    variant: &super::variant::Variant,
    producer: &Reflection,
    vertices: u32,
    registers: u32,
    options: Options<'_>,
) -> Result<Translation, Error> {
    let (mut module, mut reflection) = passes::prepare(module)?;
    let mut interface = passes::variant::apply(&mut module, &reflection, variant, None)?;
    if variant.storage_varyings() {
        passes::variant::storage_varyings(
            &mut interface,
            &reflection,
            producer,
            &reflection,
            vertices,
            registers,
        );
    }
    set_early_tests(&mut reflection, variant.early_tests());
    emit_entry(
        module,
        reflection,
        Options {
            storage_formats: variant.storage_formats(),
            ..options
        },
        Some(&interface),
    )
}

#[cfg(feature = "gpu")]
fn set_early_tests(reflection: &mut Reflection, early: bool) {
    use super::dxbc::fields::D3D11_SB_GLOBAL_FLAG_FORCE_EARLY_DEPTH_STENCIL as EARLY;
    reflection.global_flags &= !EARLY;
    if early {
        reflection.global_flags |= EARLY;
    }
}

fn emit_entry(
    module: Module,
    reflection: Reflection,
    options: Options<'_>,
    interface: Option<&passes::variant::Interface>,
) -> Result<Translation, Error> {
    if reflection.doubles {
        return Err(Error::DoublePrecision);
    }
    let entry_point = match module.stage {
        Stage::Vertex => "vertex_main",
        Stage::Pixel => "fragment_main",
        Stage::Compute => "compute_main",
        Stage::Geometry | Stage::Hull | Stage::Domain => {
            return Err(Error::UnsupportedStage(module.stage));
        }
    };
    let pixel_frequency_msaa = cfg!(target_vendor = "apple")
        && module.stage == Stage::Pixel
        && options.raster_samples > 1
        && interface.is_some()
        && !reflection.sample_frequency();
    let guest_uav = pixel_frequency_msaa && reflection.writes_uav();
    let per_sample_uav_effects = guest_uav && uav::effects_depend_on_uav(&module);
    let mut writer = Writer::new(&module, &reflection, options);
    writer.elect_uav = guest_uav && !per_sample_uav_effects;
    writer.elect_counter = pixel_frequency_msaa && interface.is_some_and(|i| i.count_fragments);
    if module.stage == Stage::Vertex && interface.is_some_and(|i| i.native_clip) {
        writer.source.push_str("enable clip_distances;\n");
    }
    writer.helpers(&reflection);
    writer.declarations(&module, &reflection)?;
    writer.entry(entry_point, &module, &reflection, interface)?;
    let terminates = writer.block(&module.body)?;
    if !terminates && !writer.result.is_empty() {
        writer.line(&format!("return {};", writer.result));
    }
    writer.source.push_str("}\n");
    writer.clamped_sampler_declarations();
    let Writer {
        source,
        locations,
        counters,
        ..
    } = writer;
    Ok(Translation {
        source,
        entry_point,
        reflection,
        locations,
        counters,
        #[cfg(feature = "gpu")]
        per_sample_uav_effects,
    })
}

struct Writer<'a> {
    source: String,
    stage: Stage,
    result: String,
    serial: u32,
    bindings: HashMap<(Register, u32), BindingKind>,
    locations: Vec<BindingLocation>,
    counters: Vec<(u32, u32)>,
    options: Options<'a>,
    elect_uav: bool,
    elect_counter: bool,
    atomic_bindings: &'a HashSet<(Register, u32)>,
    depth: usize,
    /// Float source modifiers flush denormals first, as DXBC requires.
    flush: bool,
    legacy: Option<&'a legacy::Library<'a>>,
    /// The state a shared subroutine call passes: `&r, &o, &v` from the entry
    /// function and the received pointers from another subroutine.
    call_arguments: &'static str,
}

impl<'a> Writer<'a> {
    fn new(module: &Module, reflection: &'a Reflection, options: Options<'a>) -> Self {
        Self {
            source: String::new(),
            stage: module.stage,
            result: String::new(),
            serial: 0,
            bindings: HashMap::new(),
            locations: Vec::new(),
            counters: Vec::new(),
            options,
            elect_uav: false,
            elect_counter: false,
            atomic_bindings: &reflection.atomic_bindings,
            depth: 0,
            flush: module.model.flushes_denormals(),
            legacy: None,
            call_arguments: "",
        }
    }

    fn helpers(&mut self, reflection: &Reflection) {
        self.source.push_str(alu::HELPERS);
        if !self.options.exact_unorm.is_empty() || !self.options.depth24_textures.is_empty() {
            self.source.push_str(memory::EXACT_UNORM);
        }
        if reflection.lod_queries || !self.options.manual_samplers.is_empty() {
            self.source.push_str(memory::LOD_HELPERS);
        }
        if reflection.sample_positions || reflection.interpolation_queries {
            self.source.push_str(interface::SAMPLE_POSITIONS);
        }
    }

    fn line(&mut self, line: &str) {
        for _ in 0..self.depth {
            self.source.push_str("    ");
        }
        writeln!(self.source, "{line}").unwrap();
    }

    fn open(&mut self, line: &str) {
        self.line(&format!("{line} {{"));
        self.depth += 1;
    }

    fn close(&mut self) {
        self.depth -= 1;
        self.line("}");
    }

    fn block(&mut self, block: &[Statement]) -> Result<bool, Error> {
        for statement in block {
            match statement {
                Statement::Execute(op) => {
                    self.instruction(op)?;
                    if matches!(op.opcode, Opcode::Break | Opcode::Continue | Opcode::Ret) {
                        return Ok(true);
                    }
                }
                Statement::If {
                    test,
                    accept,
                    reject,
                } => {
                    self.open(&format!("if {}", self.test(test)?));
                    self.block(accept)?;
                    self.close();
                    if let Some(reject) = reject {
                        self.open("else");
                        self.block(reject)?;
                        self.close();
                    }
                }
                Statement::Loop(body) => {
                    self.open("loop");
                    self.block(body)?;
                    self.close();
                }
                Statement::Switch { selector, cases } => {
                    let selector = self.read(selector, ValueType::Uint, false)?;
                    self.switch(&format!("({selector}).x"), cases)?;
                }
                Statement::Declare(_)
                | Statement::ImmediateConstants(_)
                | Statement::CustomData { .. } => {}
            }
        }
        Ok(false)
    }

    fn switch(&mut self, selector: &str, cases: &[Case]) -> Result<(), Error> {
        self.open(&format!("switch {selector}"));
        for (index, case) in cases.iter().enumerate() {
            let label = case
                .value
                .map_or("default:".into(), |value| format!("case {value}u:"));
            self.open(&label);
            // WGSL has no fallthrough. Emit the suffix reachable from this label.
            for case in &cases[index..] {
                if self.block(&case.body)? {
                    break;
                }
            }
            self.close();
        }
        if cases.iter().all(|case| case.value.is_some()) {
            self.line("default: {}");
        }
        self.close();
        Ok(())
    }

    fn instruction(&mut self, op: &Instruction) -> Result<(), Error> {
        use Opcode::*;
        if op.opcode == Nop {
            return Ok(());
        }
        if matches!(op.opcode, Call | Callc) {
            let label = passes::call_target(op)?;
            let call = format!("dx_l{label}({});", self.call_arguments);
            if op.opcode == Callc {
                let value = self.read(&op.sources[1], ValueType::Uint, false)?;
                let comparison = if op.test_nonzero { "!=" } else { "==" };
                self.open(&format!("if ({value}).x {comparison} 0u"));
                self.line(&call);
                self.close();
            } else {
                self.line(&call);
            }
            return Ok(());
        }
        if matches!(
            op.opcode,
            Break | Breakc | Continue | Continuec | Ret | Retc | Discard
        ) {
            let text = if matches!(op.opcode, Break | Breakc) {
                "break;".into()
            } else if matches!(op.opcode, Continue | Continuec) {
                "continue;".into()
            } else if op.opcode == Discard {
                "discard;".into()
            } else if self.result.is_empty() {
                "return;".into()
            } else {
                format!("return {};", self.result)
            };
            if matches!(op.opcode, Breakc | Continuec | Retc | Discard) {
                self.open(&format!("if {}", self.test(op)?));
                self.line(&text);
                self.close();
            } else {
                self.line(&text);
            }
            return Ok(());
        }
        if self.stage == Stage::Geometry
            && matches!(
                op.opcode,
                Emit | Cut | Emitthencut | EmitStream | CutStream | EmitthencutStream
            )
        {
            let stream = match op.sources.first() {
                Some(source) => source
                    .register()
                    .and_then(|(_, indices)| indices.first().and_then(Index::direct))
                    .ok_or(Error::Invalid("geometry stream index"))?,
                None => 0,
            };
            if matches!(
                op.opcode,
                Emit | Emitthencut | EmitStream | EmitthencutStream
            ) {
                self.line(&format!("dx_emit({stream}u, o);"));
            }
            if matches!(op.opcode, Cut | Emitthencut | CutStream | EmitthencutStream) {
                self.line(&format!("dx_cut({stream}u);"));
            }
            return Ok(());
        }
        if op.opcode == Sync {
            return self.barrier(op);
        }
        let (dst_types, src_types) = op.opcode.types();
        let serial = self.serial;
        self.serial += 1;
        let mut args = Vec::new();
        for (i, (operand, ty)) in op.sources.iter().zip(src_types).enumerate() {
            if *ty == ValueType::Binding {
                continue;
            }
            let value = self.read(operand, *ty, op.flush_inputs)?;
            let name = format!("a{serial}_{i}");
            self.line(&format!("let {name} = {value};"));
            args.push(name);
        }
        let mut writes = Vec::new();
        let resource = if op.opcode.is_interpolation() {
            Some(self.evaluate_input(op, &args)?)
        } else if src_types.contains(&ValueType::Binding) || dst_types.contains(&ValueType::Binding)
        {
            self.resource(op, &args)?
        } else {
            None
        };
        for (i, (operand, ty)) in op.destinations.iter().zip(dst_types).enumerate() {
            if *ty == ValueType::Binding || matches!(operand.register(), Some((Register::Null, _)))
            {
                continue;
            }
            let destination = self.register(operand)?;
            let name = format!("d{serial}_{i}");
            let mut values = Vec::new();
            for (lane, component) in LANES.chars().enumerate() {
                if operand.components.mask() & (1 << lane) == 0 {
                    continue;
                }
                let mut value = if let Some(resource) = &resource {
                    if i != 0 {
                        return Err(Error::UnsupportedOpcode(op.opcode));
                    }
                    format!("({resource}).{component}")
                } else if self.legacy.is_some_and(|l| l.guard_products)
                    && matches!(op.opcode, Mul | Mad)
                {
                    legacy::product(op.opcode, &args, lane)
                } else {
                    alu::expression(op.opcode, &args, i, lane)?
                };
                if op.flush_outputs && *ty == ValueType::Float {
                    value = format!("dx_flush({value})");
                }
                if op.saturate {
                    value = format!("dx_sat({value})");
                }
                values.push((component, value));
            }
            for (component, value) in values {
                self.line(&format!("let {name}_{component} = {value};"));
                writes.push(format!("{destination}.{component} = {name}_{component};"));
            }
        }
        if op.destinations.is_empty() && resource.is_none() {
            return Err(Error::UnsupportedOpcode(op.opcode));
        }
        for write in writes {
            self.line(&write);
        }
        Ok(())
    }

    fn test(&self, test: &Instruction) -> Result<String, Error> {
        let value = self.read(&test.sources[0], ValueType::Uint, false)?;
        let comparison = if test.test_nonzero { "!=" } else { "==" };
        Ok(format!("({value}).x {comparison} 0u"))
    }

    fn index(&self, index: &Index, stride: u64) -> Result<String, Error> {
        match index {
            Index::Direct(value) => Ok(format!("{}u", (*value / stride) as u32)),
            Index::Relative { base, register } => {
                let register = self.read(register, ValueType::Uint, false)?;
                Ok(format!("({}u + ({register}).x)", (*base / stride) as u32))
            }
        }
    }

    fn register(&self, operand: &Operand) -> Result<String, Error> {
        let (register, indices) = operand
            .register()
            .ok_or(Error::Invalid("expected register"))?;
        let name = match register {
            Register::Temp => format!("r[{}]", self.index(&indices[0], 1)?),
            Register::Input if matches!(self.stage, Stage::Geometry | Stage::Hull) => {
                format!(
                    "v[{}][{}]",
                    self.index(&indices[0], 1)?,
                    self.index(&indices[1], 1)?
                )
            }
            Register::Input => format!("v[{}]", self.index(&indices[0], 1)?),
            Register::InputControlPoint => {
                format!(
                    "v_cp[{}][{}]",
                    self.index(&indices[0], 1)?,
                    self.index(&indices[1], 1)?
                )
            }
            Register::OutputControlPoint => format!(
                "o_cp[{}][{}]",
                self.index(&indices[0], 1)?,
                self.index(&indices[1], 1)?
            ),
            Register::OutputControlPointId => "v_control_id".into(),
            Register::InputForkInstanceId | Register::InputJoinInstanceId => "v_phase_id".into(),
            Register::InputPatchConstant => format!("v_patch[{}]", self.index(&indices[0], 1)?),
            Register::InputDomainPoint => "v_domain".into(),
            Register::InputGsInstanceId => "v_gs_instance".into(),
            Register::Output => format!("o[{}]", self.index(&indices[0], 1)?),
            Register::IndexableTemp => {
                let array = indices[0]
                    .direct()
                    .ok_or(Error::UnsupportedRegister(register))?;
                format!("x{array}[{}]", self.index(&indices[1], 1)?)
            }
            Register::ImmediateConstantBuffer => format!("dx_icb({})", self.index(&indices[0], 1)?),
            Register::OutputDepth
            | Register::OutputDepthGreaterEqual
            | Register::OutputDepthLessEqual => "o_depth".into(),
            Register::OutputCoverageMask => "o_coverage".into(),
            Register::InputCoverageMask => "v_coverage".into(),
            Register::InputPrimitiveId => "v_primitive".into(),
            Register::InputThreadId => "dx_dispatch_id".into(),
            Register::InputThreadGroupId => "dx_group_id".into(),
            Register::InputThreadIdInGroup => "dx_local_id".into(),
            Register::InputThreadIdInGroupFlattened => "dx_local_index".into(),
            other => return Err(Error::UnsupportedRegister(other)),
        };
        Ok(name)
    }

    fn read(&self, operand: &Operand, ty: ValueType, flush: bool) -> Result<String, Error> {
        let value = match &operand.value {
            OperandValue::Immediate(value) => vector(*value),
            OperandValue::Constant { slot, byte_offset } => {
                let slot = slot
                    .direct()
                    .ok_or(Error::UnsupportedRegister(Register::ConstantBuffer))?;
                format!("dx_cb{slot}({})", self.index(byte_offset, 16)?)
            }
            OperandValue::Register { .. } => self.register(operand)?,
            OperandValue::Immediate64(_) => {
                return Err(Error::DoublePrecision);
            }
        };
        let swizzle: String = operand
            .components
            .swizzle()
            .map(|lane| LANES.as_bytes()[lane as usize] as char)
            .into_iter()
            .collect();
        let value = format!("({value}).{swizzle}");
        let value = match (operand.modifier, ty) {
            (Modifier::None, _) => value,
            (Modifier::Negate, ValueType::Int | ValueType::Uint) => {
                format!("(vec4<u32>(0u) - {value})")
            }
            (Modifier::Absolute, ValueType::Int | ValueType::Uint) => {
                format!("bitcast<vec4<u32>>(abs(bitcast<vec4<i32>>({value})))")
            }
            (Modifier::AbsoluteNegate, ValueType::Int | ValueType::Uint) => {
                format!("(vec4<u32>(0u) - bitcast<vec4<u32>>(abs(bitcast<vec4<i32>>({value}))))")
            }
            (Modifier::Negate | Modifier::Absolute | Modifier::AbsoluteNegate, _) => {
                let value = if self.flush {
                    format!("dx_flush4({value})")
                } else {
                    value
                };
                match operand.modifier {
                    Modifier::Negate => format!("({value} ^ vec4<u32>(0x80000000u))"),
                    Modifier::Absolute => format!("({value} & vec4<u32>(0x7fffffffu))"),
                    _ => format!("({value} | vec4<u32>(0x80000000u))"),
                }
            }
        };
        Ok(if flush && ty == ValueType::Float {
            format!("dx_flush4({value})")
        } else {
            value
        })
    }
}

const LANES: &str = "xyzw";

fn vector([a, b, c, d]: Vector) -> String {
    format!("vec4<u32>({a}u, {b}u, {c}u, {d}u)")
}
