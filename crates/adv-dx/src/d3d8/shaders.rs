//! D3D8 shader handles backed by the D3D9 shader interfaces.
//!
//! D3D8 selects vertex processing through `SetVertexShader`: a generated handle
//! selects a programmable shader, a lower value is an FVF, and a shader created
//! with a null function token array keeps the fixed-function pipeline while
//! still changing the vertex declaration. `D3DVSD_CONST` rows are applied when
//! the shader becomes current, as the D3D8 runtime does.
use super::*;
use crate::shader::Stage;
use std::collections::BTreeMap;

const HANDLE_BASE: u32 = 0xf000_0000;

struct Shader {
    stage: Stage,
    backing: u32,
    bytecode: Vec<u32>,
    declaration: Option<Vec<u32>>,
    declaration_backing: Option<u32>,
    /// `D3DVSD_CONST` rows, applied when this shader becomes current.
    constants: Vec<(u32, [u32; 4])>,
}

#[derive(Clone, Default)]
struct Snapshot {
    vertex: Option<u32>,
    pixel: Option<u32>,
    vertex_constants: BTreeMap<u32, [u32; 4]>,
    pixel_constants: BTreeMap<u32, [u32; 4]>,
    base_vertex: u32,
    /// `D3DRS_WRAP0..7`; live state keeps `Some`, other snapshots only when
    /// the block records the wrapping states.
    wrap: Option<[u32; 8]>,
    /// Which wrapping stages a recorded block actually touched.
    wrap_stages: u8,
    /// D3D8-only render states in state 10/30/164 order: line pattern,
    /// z-visible and patch segments.
    legacy: Option<[u32; 3]>,
    stages: u8,
}

/// The D3D8 defaults of the states with no D3D9 counterpart.
fn legacy_default() -> [u32; 3] {
    [0, 0, 1.0f32.to_bits()]
}

#[derive(Clone)]
struct StateBlock {
    snapshot: Snapshot,
    backing: u32,
    stages: u8,
    full: bool,
}

#[derive(Default)]
pub(super) struct Handles {
    shaders: BTreeMap<u32, Shader>,
    blocks: BTreeMap<u32, StateBlock>,
    live: Snapshot,
    recording: Option<Snapshot>,
    next: u32,
}

impl Handles {
    fn allocate_handle(&mut self) -> Option<u32> {
        let candidate = self.next.max(HANDLE_BASE);
        let next = candidate.checked_add(1)?;
        if self.shaders.contains_key(&candidate) || self.blocks.contains_key(&candidate) {
            self.next = next;
            return self.allocate_handle();
        }
        self.next = next;
        Some(candidate)
    }

    pub(super) fn backing_objects(self) -> Vec<(u32, &'static str)> {
        let mut result = Vec::new();
        for block in self.blocks.into_values() {
            if block.backing != 0 {
                result.push((block.backing, "IDirect3DStateBlock9"));
            }
        }
        for shader in self.shaders.into_values() {
            if shader.backing != 0 {
                result.push((
                    shader.backing,
                    if shader.stage == Stage::Vertex {
                        "IDirect3DVertexShader9"
                    } else {
                        "IDirect3DPixelShader9"
                    },
                ));
            }
            if let Some(declaration) = shader.declaration_backing {
                result.push((declaration, "IDirect3DVertexDeclaration9"));
            }
        }
        result
    }

    pub(super) fn reset_live(&mut self) {
        self.live = Snapshot {
            wrap: Some([0; 8]),
            legacy: Some(legacy_default()),
            ..Snapshot::default()
        };
        self.recording = None;
    }

    /// D3D8 devices start, and reset, with `D3DFVF_XYZ` selected.
    pub(super) fn set_default_fvf(&mut self) {
        self.live.vertex = Some(0x002);
    }

    /// Starting values for a device that has not reset yet.
    pub(super) fn init_live(&mut self) {
        if self.live.wrap.is_none() {
            self.live.wrap = Some([0; 8]);
        }
        if self.live.legacy.is_none() {
            self.live.legacy = Some(legacy_default());
        }
    }

    pub(super) fn wrap_value(&self, stage: usize) -> u32 {
        self.recording
            .as_ref()
            .and_then(|snapshot| snapshot.wrap)
            .or(self.live.wrap)
            .map_or(0, |wrap| wrap[stage])
    }

    pub(super) fn set_wrap(&mut self, stage: usize, value: u32) {
        if let Some(snapshot) = &mut self.recording {
            snapshot.wrap.get_or_insert([0; 8])[stage] = value;
            snapshot.wrap_stages |= 1 << stage;
            snapshot.stages |= 32;
        } else {
            self.live.wrap.get_or_insert([0; 8])[stage] = value;
        }
    }

    pub(super) fn wrap_values(&self) -> [u32; 8] {
        self.live.wrap.unwrap_or([0; 8])
    }

    pub(super) fn set_wrap_values(&mut self, values: [u32; 8]) {
        self.live.wrap = Some(values);
    }

    pub(super) fn legacy_value(&self, index: usize) -> u32 {
        self.recording
            .as_ref()
            .and_then(|snapshot| snapshot.legacy)
            .or(self.live.legacy)
            .unwrap_or_else(legacy_default)[index]
    }

    pub(super) fn set_legacy(&mut self, index: usize, value: u32) {
        if let Some(snapshot) = &mut self.recording {
            snapshot.legacy.get_or_insert(legacy_default())[index] = value;
            snapshot.stages |= 64;
        } else {
            self.live.legacy.get_or_insert(legacy_default())[index] = value;
        }
    }

    pub(super) fn legacy_values(&self) -> [u32; 3] {
        self.live.legacy.unwrap_or_else(legacy_default)
    }

    pub(super) fn set_legacy_values(&mut self, values: [u32; 3]) {
        self.live.legacy = Some(values);
    }

    pub(super) fn record_base_vertex(&mut self, value: u32) -> bool {
        if let Some(snapshot) = &mut self.recording {
            snapshot.base_vertex = value;
            snapshot.stages |= 16;
            true
        } else {
            self.live.base_vertex = value;
            false
        }
    }

    /// Drop a handle whose shader was deleted after a state block captured it.
    fn live_handle(&self, handle: Option<u32>) -> Option<u32> {
        match handle {
            Some(value) if value != 0 && !is_fvf(value) && !self.shaders.contains_key(&value) => {
                None
            }
            other => other,
        }
    }

    /// Detach every backing state block before a device Reset. The handles keep
    /// their captured shadow so the blocks survive the reset; fixed-function
    /// state cannot be replayed through the D3D9 reset contract.
    pub(super) fn take_block_backings(&mut self) -> Vec<u32> {
        let mut backings = Vec::new();
        for block in self.blocks.values_mut() {
            let backing = std::mem::take(&mut block.backing);
            if backing != 0 {
                backings.push(backing);
            }
        }
        backings
    }
}

fn fail() -> Outcome {
    Outcome::Return(INVALID)
}
fn result(code: u32) -> Outcome {
    Outcome::Return(code)
}

fn declaration_stream(env: &Env<'_>, address: u32) -> Result<Vec<u32>, u32> {
    let mut words = Vec::new();
    let mut index = 0usize;
    while index < crate::shader::MAX_SHADER_TOKENS {
        let offset = u32::try_from(index)
            .ok()
            .and_then(|n| n.checked_mul(4))
            .ok_or(INVALID)?;
        let token = env
            .cpu
            .read_u32(address.checked_add(offset).ok_or(INVALID)?)
            .map_err(|_| INVALID)?;
        words.push(token);
        index += 1;
        if token == u32::MAX {
            return Ok(words);
        }
        if token >> 29 == 4 {
            let count = ((token >> 25) & 15) as usize;
            let payload_end = index
                .checked_add(count.checked_mul(4).ok_or(INVALID)?)
                .filter(|&n| n <= crate::shader::MAX_SHADER_TOKENS)
                .ok_or(INVALID)?;
            while index < payload_end {
                let offset = u32::try_from(index)
                    .ok()
                    .and_then(|n| n.checked_mul(4))
                    .ok_or(INVALID)?;
                words.push(
                    env.cpu
                        .read_u32(address.checked_add(offset).ok_or(INVALID)?)
                        .map_err(|_| INVALID)?,
                );
                index += 1;
            }
        }
    }
    Err(INVALID)
}

fn inject_dcl(code: &[u32], declaration: &declaration::Declaration) -> Vec<u32> {
    if code.len() < 2 || code[0] >> 16 != 0xfffe {
        return code.to_vec();
    }
    let mut result = Vec::with_capacity(code.len() + declaration.inputs.len() * 3);
    result.push(code[0]);
    for &(register, usage, index) in &declaration.inputs {
        result.extend_from_slice(&[
            31,
            0x8000_0000 | u32::from(usage) | (u32::from(index) << 16),
            0x900f_0000 | (register & 0x7ff),
        ]);
    }
    result.extend_from_slice(&code[1..]);
    result
}

fn store_words(env: &mut Env<'_>, words: &[u32]) -> Option<u32> {
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let pointer = scratch(env, u32::try_from(bytes.len()).ok()?)?;
    if env.cpu.write(pointer, &bytes).is_err() {
        free(env, pointer);
        return None;
    }
    Some(pointer)
}

pub(super) fn dispatch(
    env: &mut Env<'_>,
    inner: u32,
    method: &'static str,
    args: Vec<u32>,
) -> Outcome {
    let this = args[0];
    match method {
        "CreateVertexShader" => create_vertex(env, inner, this, &args),
        "CreatePixelShader" => create_pixel(env, inner, this, &args),
        "SetVertexShader" => set_shader(env, inner, this, args[1], Stage::Vertex),
        "SetPixelShader" => set_shader(env, inner, this, args[1], Stage::Pixel),
        "GetVertexShader" => get_shader(env, this, args[1], Stage::Vertex),
        "GetPixelShader" => get_shader(env, this, args[1], Stage::Pixel),
        "DeleteVertexShader" => delete_shader(env, inner, this, args[1], Stage::Vertex),
        "DeletePixelShader" => delete_shader(env, inner, this, args[1], Stage::Pixel),
        "GetVertexShaderFunction" => {
            get_shader_data(env, this, args[1], args[2], args[3], Stage::Vertex, false)
        }
        "GetPixelShaderFunction" => {
            get_shader_data(env, this, args[1], args[2], args[3], Stage::Pixel, false)
        }
        "GetVertexShaderDeclaration" => {
            get_shader_data(env, this, args[1], args[2], args[3], Stage::Vertex, true)
        }
        "SetVertexShaderConstant" => set_constants(env, inner, this, &args, Stage::Vertex),
        "SetPixelShaderConstant" => set_constants(env, inner, this, &args, Stage::Pixel),
        "GetVertexShaderConstant" => get_constants(env, inner, &args, Stage::Vertex),
        "GetPixelShaderConstant" => get_constants(env, inner, &args, Stage::Pixel),
        "CreateStateBlock" => create_state_block(env, inner, this, args[1], args[2]),
        "BeginStateBlock" => begin_state_block(env, inner, this),
        "EndStateBlock" => end_state_block(env, inner, this, args[1]),
        "CaptureStateBlock" => state_block_call(env, inner, this, args[1], "Capture"),
        "ApplyStateBlock" => state_block_call(env, inner, this, args[1], "Apply"),
        "DeleteStateBlock" => delete_state_block(env, this, args[1]),
        _ => forward(env, inner, "IDirect3DDevice9", method, args[1..].to_vec()),
    }
}

/// Accepted D3D8 shader versions. The version token's high half names the
/// stage: `0xFFFE` vertex, `0xFFFF` pixel. D3D9 shader objects start at 1.1, so
/// D3D8's 1.0 programs report the upgraded version to the backing device.
fn shader_version(stage: Stage, header: u32) -> Option<u32> {
    let (kind, versions): (u32, &[u32]) = match stage {
        Stage::Vertex => (0xfffe, &[0x0100, 0x0101]),
        Stage::Pixel => (0xffff, &[0x0100, 0x0101, 0x0102, 0x0103, 0x0104]),
    };
    if header >> 16 != kind {
        return None;
    }
    let version = header & 0xffff;
    versions.contains(&version).then(|| version.max(0x0101))
}

/// Read a shader token stream, returning the original words and the same words
/// with the version D3D9 accepts.
fn read_shader(env: &Env<'_>, address: u32, stage: Stage) -> Result<(Vec<u32>, Vec<u32>), u32> {
    let header = env.cpu.read_u32(address).map_err(|_| INVALID)?;
    let version = shader_version(stage, header).ok_or(INVALID)?;
    let upgraded = (header & 0xffff_0000) | version;
    let mut lowered = crate::shader::read_bytecode(|index| {
        if index == 0 {
            return Ok(upgraded);
        }
        let offset = (index as u32)
            .checked_mul(4)
            .ok_or_else(|| "address overflow".to_string())?;
        let pointer = address
            .checked_add(offset)
            .ok_or_else(|| "address overflow".to_string())?;
        env.cpu.read_u32(pointer).map_err(|error| error.to_string())
    })
    .map_err(|_| INVALID)?;
    let mut original = lowered.clone();
    original[0] = header;
    lowered[0] = upgraded;
    Ok((original, lowered))
}

fn create_vertex(env: &mut Env<'_>, inner: u32, this: u32, args: &[u32]) -> Outcome {
    // The retail runtime leaves a zero handle behind on failure.
    if env.cpu.write_u32(args[3], 0).is_err() {
        return fail();
    }
    // Only D3DUSAGE_SOFTWAREPROCESSING is defined for vertex shaders. D3D9
    // keeps software vertex processing on the device, so the flag itself has no
    // per-shader counterpart to forward.
    if args[4] & !0x10 != 0 {
        return fail();
    }
    // A null function token array creates the fixed-function pipeline's declaration.
    let programmable = args[2] != 0;
    let decl_tokens = match declaration_stream(env, args[1]) {
        Ok(v) => v,
        Err(e) => return result(e),
    };
    let decl = match declaration::parse(&decl_tokens, programmable) {
        Ok(d) => d,
        Err(_) => return fail(),
    };
    let (original, code) = if programmable {
        match read_shader(env, args[2], Stage::Vertex) {
            Ok(v) => v,
            Err(e) => return result(e),
        }
    } else {
        (Vec::new(), Vec::new())
    };
    let lowered = if programmable {
        inject_dcl(&code, &decl)
    } else {
        Vec::new()
    };
    let constants = decl.constants.clone();
    let output = args[3];
    let Some(elements) = scratch(env, (decl.elements.len() * 8) as u32) else {
        return result(OUT_OF_MEMORY);
    };
    let element_bytes: Vec<u8> = decl
        .elements
        .iter()
        .flat_map(|element| element.iter().copied())
        .collect();
    if env.cpu.write(elements, &element_bytes).is_err() {
        free(env, elements);
        return fail();
    }
    let Some(out_decl) = scratch(env, 4) else {
        free(env, elements);
        return result(OUT_OF_MEMORY);
    };
    let _ = env.cpu.write_u32(out_decl, 0);
    call(
        env,
        inner,
        "IDirect3DDevice9",
        "CreateVertexDeclaration",
        vec![elements, out_decl],
        move |env, hr| {
            free(env, elements);
            let declaration_backing = env.cpu.read_u32(out_decl).unwrap_or(0);
            free(env, out_decl);
            if hr & 0x8000_0000 != 0 {
                return result(hr);
            }
            create_backing(
                env,
                inner,
                this,
                output,
                Stage::Vertex,
                lowered,
                original,
                Some(decl_tokens),
                Some(declaration_backing),
                constants,
            )
        },
    )
}

fn create_pixel(env: &mut Env<'_>, inner: u32, this: u32, args: &[u32]) -> Outcome {
    if env.cpu.write_u32(args[2], 0).is_err() {
        return fail();
    }
    let (original, code) = match read_shader(env, args[1], Stage::Pixel) {
        Ok(v) => v,
        Err(e) => return result(e),
    };
    create_backing(
        env,
        inner,
        this,
        args[2],
        Stage::Pixel,
        code,
        original,
        None,
        None,
        Vec::new(),
    )
}

#[allow(clippy::too_many_arguments)]
fn create_backing(
    env: &mut Env<'_>,
    inner: u32,
    this: u32,
    output: u32,
    stage: Stage,
    code: Vec<u32>,
    original: Vec<u32>,
    declaration: Option<Vec<u32>>,
    declaration_backing: Option<u32>,
    constants: Vec<(u32, [u32; 4])>,
) -> Outcome {
    // A declaration-only vertex shader keeps the fixed-function pipeline.
    if code.is_empty() {
        return store_shader(
            env,
            this,
            output,
            Shader {
                stage,
                backing: 0,
                bytecode: original,
                declaration,
                declaration_backing,
                constants,
            },
        );
    }
    let Some(bytecode) = store_words(env, &code) else {
        return release_shader_backings(env, stage, 0, declaration_backing, OUT_OF_MEMORY);
    };
    let Some(shader_out) = scratch(env, 4) else {
        free(env, bytecode);
        return release_shader_backings(env, stage, 0, declaration_backing, OUT_OF_MEMORY);
    };
    let _ = env.cpu.write_u32(shader_out, 0);
    let method = if stage == Stage::Vertex {
        "CreateVertexShader"
    } else {
        "CreatePixelShader"
    };
    call(
        env,
        inner,
        "IDirect3DDevice9",
        method,
        vec![bytecode, shader_out],
        move |env, hr| {
            free(env, bytecode);
            let backing = env.cpu.read_u32(shader_out).unwrap_or(0);
            free(env, shader_out);
            if hr & 0x8000_0000 != 0 {
                return release_shader_backings(env, stage, 0, declaration_backing, hr);
            }
            store_shader(
                env,
                this,
                output,
                Shader {
                    stage,
                    backing,
                    bytecode: original,
                    declaration,
                    declaration_backing,
                    constants,
                },
            )
        },
    )
}

fn store_shader(env: &mut Env<'_>, this: u32, output: u32, shader: Shader) -> Outcome {
    let (stage, backing, declaration_backing) =
        (shader.stage, shader.backing, shader.declaration_backing);
    let Some(handle) = env
        .ext
        .get_mut::<State>()
        .devices
        .get_mut(&this)
        .and_then(|d| d.handles.allocate_handle())
    else {
        return release_shader_backings(env, stage, backing, declaration_backing, OUT_OF_MEMORY);
    };
    let Some(device) = env.ext.get_mut::<State>().devices.get_mut(&this) else {
        return release_shader_backings(env, stage, backing, declaration_backing, OUT_OF_MEMORY);
    };
    device.handles.shaders.insert(handle, shader);
    if env.cpu.write_u32(output, handle).is_err() {
        if let Some(device) = env.ext.get_mut::<State>().devices.get_mut(&this) {
            device.handles.shaders.remove(&handle);
        }
        return release_shader_backings(env, stage, backing, declaration_backing, INVALID);
    }
    result(0)
}

fn release_shader_backings(
    env: &mut Env<'_>,
    stage: Stage,
    backing: u32,
    declaration: Option<u32>,
    code: u32,
) -> Outcome {
    release_shader_backings_then(env, stage, backing, declaration, move |_| result(code))
}

fn release_shader_backings_then(
    env: &mut Env<'_>,
    stage: Stage,
    backing: u32,
    declaration: Option<u32>,
    then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    if backing == 0 {
        return match declaration {
            Some(declaration) => call(
                env,
                declaration,
                "IDirect3DVertexDeclaration9",
                "Release",
                vec![],
                move |env, _| then(env),
            ),
            None => then(env),
        };
    }
    call(
        env,
        backing,
        if stage == Stage::Vertex {
            "IDirect3DVertexShader9"
        } else {
            "IDirect3DPixelShader9"
        },
        "Release",
        vec![],
        move |env, _| match declaration {
            Some(declaration) => call(
                env,
                declaration,
                "IDirect3DVertexDeclaration9",
                "Release",
                vec![],
                move |env, _| then(env),
            ),
            None => then(env),
        },
    )
}

fn set_fvf(env: &mut Env<'_>, inner: u32, this: u32, fvf: u32) -> Outcome {
    // `SetFVF` sets the declaration but leaves a bound vertex shader in place.
    call(
        env,
        inner,
        "IDirect3DDevice9",
        "SetVertexShader",
        vec![0],
        move |env, hr| {
            if hr & 0x8000_0000 != 0 {
                return result(hr);
            }
            set_fvf_state(env, inner, this, fvf)
        },
    )
}

fn set_fvf_state(env: &mut Env<'_>, inner: u32, this: u32, fvf: u32) -> Outcome {
    // D3D9 accepts a zero FVF without changing the binding, so clear the layout.
    let method = if fvf == 0 {
        "SetVertexDeclaration"
    } else {
        "SetFVF"
    };
    call(
        env,
        inner,
        "IDirect3DDevice9",
        method,
        vec![fvf],
        move |env, hr| {
            if hr & 0x8000_0000 != 0 {
                return result(hr);
            }
            let Some(handles) = env
                .ext
                .get_mut::<State>()
                .devices
                .get_mut(&this)
                .map(|device| &mut device.handles)
            else {
                return result(INVALID);
            };
            if let Some(recording) = &mut handles.recording {
                recording.vertex = Some(fvf);
                recording.stages |= 1;
            } else {
                handles.live.vertex = Some(fvf);
            }
            result(hr)
        },
    )
}

fn is_fvf(handle: u32) -> bool {
    handle < HANDLE_BASE
}

fn set_shader(env: &mut Env<'_>, inner: u32, this: u32, handle: u32, stage: Stage) -> Outcome {
    if stage == Stage::Vertex && is_fvf(handle) {
        return set_fvf(env, inner, this, handle);
    }
    let (backing, declaration, constants) = if handle == 0 {
        (0, 0, Vec::new())
    } else {
        let Some(shader) = env
            .ext
            .get::<State>()
            .devices
            .get(&this)
            .and_then(|d| d.handles.shaders.get(&handle))
            .filter(|s| s.stage == stage)
        else {
            return fail();
        };
        (
            shader.backing,
            shader.declaration_backing.unwrap_or(0),
            shader.constants.clone(),
        )
    };
    if stage == Stage::Vertex {
        return call(
            env,
            inner,
            "IDirect3DDevice9",
            "SetVertexDeclaration",
            vec![declaration],
            move |env, hr| {
                if hr & 0x8000_0000 != 0 {
                    return result(hr);
                }
                set_shader_backing(env, inner, this, handle, stage, backing, constants)
            },
        );
    }
    set_shader_backing(env, inner, this, handle, stage, backing, constants)
}

fn set_shader_backing(
    env: &mut Env<'_>,
    inner: u32,
    this: u32,
    handle: u32,
    stage: Stage,
    backing: u32,
    constants: Vec<(u32, [u32; 4])>,
) -> Outcome {
    call(
        env,
        inner,
        "IDirect3DDevice9",
        if stage == Stage::Vertex {
            "SetVertexShader"
        } else {
            "SetPixelShader"
        },
        vec![backing],
        move |env, hr| {
            if hr & 0x8000_0000 != 0 {
                return result(hr);
            }
            {
                let Some(d) = env.ext.get_mut::<State>().devices.get_mut(&this) else {
                    return result(INVALID);
                };
                if let Some(recording) = &mut d.handles.recording {
                    if stage == Stage::Vertex {
                        recording.vertex = Some(handle);
                        recording.stages |= 1;
                    } else {
                        recording.pixel = Some(handle);
                        recording.stages |= 2;
                    }
                } else if stage == Stage::Vertex {
                    d.handles.live.vertex = (handle != 0).then_some(handle);
                } else {
                    d.handles.live.pixel = (handle != 0).then_some(handle);
                }
            }
            if constants.is_empty() {
                return result(hr);
            }
            apply_declaration_constants(env, inner, this, constants)
        },
    )
}

fn apply_declaration_constants(
    env: &mut Env<'_>,
    inner: u32,
    this: u32,
    constants: Vec<(u32, [u32; 4])>,
) -> Outcome {
    let runs = declaration::constant_runs(&constants);
    apply_constant_run(env, inner, this, constants, runs, 0)
}

fn apply_constant_run(
    env: &mut Env<'_>,
    inner: u32,
    this: u32,
    constants: Vec<(u32, [u32; 4])>,
    runs: Vec<(u32, usize, usize)>,
    at: usize,
) -> Outcome {
    let Some(&(start, offset, count)) = runs.get(at) else {
        return result(0);
    };
    let rows = &constants[offset..offset + count];
    let words: Vec<u32> = rows
        .iter()
        .flat_map(|(_, row)| row.iter().copied())
        .collect();
    let updates = rows.to_vec();
    let Some(pointer) = store_words(env, &words) else {
        return result(OUT_OF_MEMORY);
    };
    call(
        env,
        inner,
        "IDirect3DDevice9",
        "SetVertexShaderConstantF",
        vec![start, pointer, count as u32],
        move |env, hr| {
            free(env, pointer);
            if hr & 0x8000_0000 != 0 {
                return result(hr);
            }
            let Some(handles) = env
                .ext
                .get_mut::<State>()
                .devices
                .get_mut(&this)
                .map(|device| &mut device.handles)
            else {
                return result(INVALID);
            };
            if let Some(recording) = &mut handles.recording {
                recording.vertex_constants.extend(updates);
                recording.stages |= 4;
            } else {
                handles.live.vertex_constants.extend(updates);
            }
            apply_constant_run(env, inner, this, constants, runs, at + 1)
        },
    )
}

fn get_shader(env: &mut Env<'_>, this: u32, output: u32, stage: Stage) -> Outcome {
    let d = &env.ext.get::<State>().devices[&this];
    let handle = if stage == Stage::Vertex {
        d.handles.live.vertex
    } else {
        d.handles.live.pixel
    }
    .unwrap_or(0);
    result(env.cpu.write_u32(output, handle).map_or(INVALID, |_| 0))
}

fn delete_shader(env: &mut Env<'_>, inner: u32, this: u32, handle: u32, stage: Stage) -> Outcome {
    let Some(shader) = env
        .ext
        .get::<State>()
        .devices
        .get(&this)
        .and_then(|d| d.handles.shaders.get(&handle))
    else {
        return fail();
    };
    if shader.stage != stage {
        return fail();
    }
    let shader = env
        .ext
        .get_mut::<State>()
        .devices
        .get_mut(&this)
        .unwrap()
        .handles
        .shaders
        .remove(&handle)
        .unwrap();
    let (backing, declaration) = (shader.backing, shader.declaration_backing);
    let bound = {
        let d = &env.ext.get::<State>().devices[&this];
        let live = if stage == Stage::Vertex {
            d.handles.live.vertex
        } else {
            d.handles.live.pixel
        };
        // A shader set while recording is bound in the backing device too, so
        // the unbind must be part of the recorded state instead of leaving a
        // deleted handle behind.
        let recorded = d.handles.recording.as_ref().is_some_and(|snapshot| {
            let current = if stage == Stage::Vertex {
                snapshot.vertex
            } else {
                snapshot.pixel
            };
            current == Some(handle)
        });
        live == Some(handle) || recorded
    };
    if bound {
        // D3D8 unbinds a shader when its handle is deleted.
        return release_shader_backings_then(env, stage, backing, declaration, move |env| {
            set_shader(env, inner, this, 0, stage)
        });
    }
    release_shader_backings(env, stage, backing, declaration, 0)
}

fn get_shader_data(
    env: &mut Env<'_>,
    this: u32,
    handle: u32,
    output: u32,
    size_ptr: u32,
    stage: Stage,
    declaration: bool,
) -> Outcome {
    let Some(shader) = env
        .ext
        .get::<State>()
        .devices
        .get(&this)
        .and_then(|d| d.handles.shaders.get(&handle))
        .filter(|s| s.stage == stage)
    else {
        return fail();
    };
    let Some(data) = (if declaration {
        shader.declaration.clone()
    } else {
        Some(shader.bytecode.clone())
    }) else {
        return fail();
    };
    copy_bytes(env, &data, output, size_ptr)
}

fn copy_bytes(env: &mut Env<'_>, words: &[u32], output: u32, size_ptr: u32) -> Outcome {
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let required = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    let Some(capacity) = env.cpu.read_u32(size_ptr).ok() else {
        return fail();
    };
    // A null output only asks for the required size.
    if output == 0 {
        return result(env.cpu.write_u32(size_ptr, required).map_or(INVALID, |_| 0));
    }
    // A buffer that is too small is refused without changing the reported
    // size, as the retail D3D8 runtime does.
    if capacity < required {
        return result(INVALID);
    }
    if env.cpu.write(output, &bytes).is_err() {
        return fail();
    }
    result(env.cpu.write_u32(size_ptr, required).map_or(INVALID, |_| 0))
}

/// Constant registers D3D8 exposes per stage.
fn constant_limit(stage: Stage) -> u32 {
    match stage {
        Stage::Vertex => 96,
        Stage::Pixel => 8,
    }
}

fn set_constants(env: &mut Env<'_>, inner: u32, this: u32, args: &[u32], stage: Stage) -> Outcome {
    let (start, data, count) = (args[1], args[2], args[3]);
    if start
        .checked_add(count)
        .is_none_or(|end| end > constant_limit(stage))
    {
        return fail();
    }
    let values = match (0..count as usize * 4)
        .map(|index| {
            data.checked_add((index as u32).checked_mul(4)?)
                .and_then(|pointer| env.cpu.read_u32(pointer).ok())
        })
        .collect::<Option<Vec<_>>>()
    {
        Some(v) => v,
        None => return fail(),
    };
    let mut updates = Vec::new();
    for index in 0..count as usize {
        updates.push((
            start + index as u32,
            [
                values[index * 4],
                values[index * 4 + 1],
                values[index * 4 + 2],
                values[index * 4 + 3],
            ],
        ));
    }
    call(
        env,
        inner,
        "IDirect3DDevice9",
        if stage == Stage::Vertex {
            "SetVertexShaderConstantF"
        } else {
            "SetPixelShaderConstantF"
        },
        vec![start, data, count],
        move |env, hr| {
            if hr & 0x8000_0000 == 0 {
                let Some(handles) = env
                    .ext
                    .get_mut::<State>()
                    .devices
                    .get_mut(&this)
                    .map(|device| &mut device.handles)
                else {
                    return result(INVALID);
                };
                if let Some(recording) = &mut handles.recording {
                    if stage == Stage::Vertex {
                        recording.vertex_constants.extend(updates);
                        recording.stages |= 4;
                    } else {
                        recording.pixel_constants.extend(updates);
                        recording.stages |= 8;
                    }
                } else if stage == Stage::Vertex {
                    handles.live.vertex_constants.extend(updates);
                } else {
                    handles.live.pixel_constants.extend(updates);
                }
            }
            result(hr)
        },
    )
}
fn get_constants(env: &mut Env<'_>, inner: u32, args: &[u32], stage: Stage) -> Outcome {
    let (start, count) = (args[1], args[3]);
    if start
        .checked_add(count)
        .is_none_or(|end| end > constant_limit(stage))
    {
        return fail();
    }
    forward(
        env,
        inner,
        "IDirect3DDevice9",
        if stage == Stage::Vertex {
            "GetVertexShaderConstantF"
        } else {
            "GetPixelShaderConstantF"
        },
        args[1..].to_vec(),
    )
}

fn state_block_stages(kind: u32) -> Option<u8> {
    match kind {
        // ALL also captures the texture wrapping and the D3D8-only render
        // states; PIXEL includes the wrapping states because they belong to
        // the texture addressing stage.
        1 => Some(127),
        2 => Some(42),
        3 => Some(5),
        _ => None,
    }
}

fn create_state_block(env: &mut Env<'_>, inner: u32, this: u32, kind: u32, output: u32) -> Outcome {
    let Some(stages) = state_block_stages(kind) else {
        return fail();
    };
    if env.cpu.write_u32(output, 0).is_err() {
        return fail();
    }
    let Some(temp) = scratch(env, 4) else {
        return result(OUT_OF_MEMORY);
    };
    let d3d9_kind = match kind {
        1 => 1,
        2 => 2,
        3 => 3,
        _ => 1,
    };
    call(
        env,
        inner,
        "IDirect3DDevice9",
        "CreateStateBlock",
        vec![d3d9_kind, temp],
        move |env, hr| {
            let backing = env.cpu.read_u32(temp).unwrap_or(0);
            free(env, temp);
            if hr & 0x8000_0000 != 0 {
                return result(hr);
            }
            let (base_vertex, mut snapshot) = match env.ext.get::<State>().devices.get(&this) {
                Some(device) => (device.base_vertex, device.handles.live.clone()),
                None => {
                    return call(
                        env,
                        backing,
                        "IDirect3DStateBlock9",
                        "Release",
                        vec![],
                        |_, _| result(INVALID),
                    );
                }
            };
            snapshot.base_vertex = base_vertex;
            snapshot.stages = stages;
            if stages & 1 == 0 {
                snapshot.vertex = None;
            }
            if stages & 2 == 0 {
                snapshot.pixel = None;
            }
            if stages & 4 == 0 {
                snapshot.vertex_constants.clear();
            }
            if stages & 8 == 0 {
                snapshot.pixel_constants.clear();
            }
            if stages & 32 == 0 {
                snapshot.wrap = None;
            }
            if stages & 64 == 0 {
                snapshot.legacy = None;
            }
            let Some(handle) = env
                .ext
                .get_mut::<State>()
                .devices
                .get_mut(&this)
                .and_then(|device| device.handles.allocate_handle())
            else {
                return call(
                    env,
                    backing,
                    "IDirect3DStateBlock9",
                    "Release",
                    vec![],
                    |_, _| result(OUT_OF_MEMORY),
                );
            };
            let Some(device) = env.ext.get_mut::<State>().devices.get_mut(&this) else {
                return call(
                    env,
                    backing,
                    "IDirect3DStateBlock9",
                    "Release",
                    vec![],
                    |_, _| result(INVALID),
                );
            };
            device.handles.blocks.insert(
                handle,
                StateBlock {
                    snapshot,
                    backing,
                    stages,
                    full: true,
                },
            );
            if env.cpu.write_u32(output, handle).is_err() {
                if let Some(device) = env.ext.get_mut::<State>().devices.get_mut(&this) {
                    device.handles.blocks.remove(&handle);
                }
                return call(
                    env,
                    backing,
                    "IDirect3DStateBlock9",
                    "Release",
                    vec![],
                    |_, _| result(INVALID),
                );
            }
            result(0)
        },
    )
}
fn begin_state_block(env: &mut Env<'_>, inner: u32, this: u32) -> Outcome {
    if env
        .ext
        .get::<State>()
        .devices
        .get(&this)
        .is_none_or(|d| d.handles.recording.is_some())
    {
        return fail();
    }
    call(
        env,
        inner,
        "IDirect3DDevice9",
        "BeginStateBlock",
        vec![],
        move |env, hr| {
            if hr & 0x8000_0000 == 0 {
                let Some(device) = env.ext.get_mut::<State>().devices.get_mut(&this) else {
                    return result(INVALID);
                };
                let snapshot = Snapshot {
                    base_vertex: device.base_vertex,
                    ..Default::default()
                };
                device.handles.recording = Some(snapshot);
            }
            result(hr)
        },
    )
}
fn end_state_block(env: &mut Env<'_>, inner: u32, this: u32, output: u32) -> Outcome {
    if env.cpu.write_u32(output, 0).is_err() {
        return fail();
    }
    if env
        .ext
        .get::<State>()
        .devices
        .get(&this)
        .is_none_or(|d| d.handles.recording.is_none())
    {
        return fail();
    }
    let Some(temp) = scratch(env, 4) else {
        return result(OUT_OF_MEMORY);
    };
    call(
        env,
        inner,
        "IDirect3DDevice9",
        "EndStateBlock",
        vec![temp],
        move |env, hr| {
            let backing = env.cpu.read_u32(temp).unwrap_or(0);
            free(env, temp);
            if hr & 0x8000_0000 != 0 {
                // The backing frontend cleared its recording before failing;
                // keep the D3D8 side in step instead of staying in recording.
                if let Some(device) = env.ext.get_mut::<State>().devices.get_mut(&this) {
                    device.handles.recording = None;
                }
                return result(hr);
            }
            let Some(device) = env.ext.get_mut::<State>().devices.get_mut(&this) else {
                return call(
                    env,
                    backing,
                    "IDirect3DStateBlock9",
                    "Release",
                    vec![],
                    |_, _| result(INVALID),
                );
            };
            let Some(mut snapshot) = device.handles.recording.take() else {
                return call(
                    env,
                    backing,
                    "IDirect3DStateBlock9",
                    "Release",
                    vec![],
                    |_, _| result(INVALID),
                );
            };
            let stages = snapshot.stages;
            if stages & 1 == 0 {
                snapshot.vertex = None;
            }
            if stages & 2 == 0 {
                snapshot.pixel = None;
            }
            if stages & 4 == 0 {
                snapshot.vertex_constants.clear();
            }
            if stages & 8 == 0 {
                snapshot.pixel_constants.clear();
            }
            if stages & 64 == 0 {
                snapshot.legacy = None;
            }
            let Some(handle) = device.handles.allocate_handle() else {
                return call(
                    env,
                    backing,
                    "IDirect3DStateBlock9",
                    "Release",
                    vec![],
                    |_, _| result(OUT_OF_MEMORY),
                );
            };
            device.handles.blocks.insert(
                handle,
                StateBlock {
                    snapshot,
                    backing,
                    stages,
                    full: false,
                },
            );
            if env.cpu.write_u32(output, handle).is_err() {
                device.handles.blocks.remove(&handle);
                return call(
                    env,
                    backing,
                    "IDirect3DStateBlock9",
                    "Release",
                    vec![],
                    |_, _| result(INVALID),
                );
            }
            result(0)
        },
    )
}
fn state_block_call(
    env: &mut Env<'_>,
    inner: u32,
    this: u32,
    handle: u32,
    method: &'static str,
) -> Outcome {
    let Some(block) = env
        .ext
        .get::<State>()
        .devices
        .get(&this)
        .and_then(|d| d.handles.blocks.get(&handle))
    else {
        return fail();
    };
    let backing = block.backing;
    if backing == 0 {
        // A reset detached the backing; the captured shadow still applies.
        return finish_state_block(env, this, handle, method, 0);
    }
    // A shader deleted after the block captured it is still retained by the
    // D3D9 block, so its Apply would bind the deleted object again.
    let (deleted_vertex, deleted_pixel) = {
        let handles = &env.ext.get::<State>().devices[&this].handles;
        let block = &handles.blocks[&handle];
        let deleted = |handle: Option<u32>| matches!(handle, Some(value) if value != 0 && !is_fvf(value) && !handles.shaders.contains_key(&value));
        (
            method == "Apply" && block.stages & 1 != 0 && deleted(block.snapshot.vertex),
            method == "Apply" && block.stages & 2 != 0 && deleted(block.snapshot.pixel),
        )
    };
    call(
        env,
        backing,
        "IDirect3DStateBlock9",
        method,
        vec![],
        move |env, hr| {
            if hr & 0x8000_0000 != 0 {
                return result(hr);
            }
            unbind_deleted_shaders(
                env,
                inner,
                this,
                handle,
                method,
                deleted_vertex,
                deleted_pixel,
                hr,
            )
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn unbind_deleted_shaders(
    env: &mut Env<'_>,
    inner: u32,
    this: u32,
    handle: u32,
    method: &'static str,
    deleted_vertex: bool,
    deleted_pixel: bool,
    value: u32,
) -> Outcome {
    let finish = move |env: &mut Env<'_>| finish_state_block(env, this, handle, method, value);
    if deleted_vertex {
        return call(
            env,
            inner,
            "IDirect3DDevice9",
            "SetVertexShader",
            vec![0],
            move |env, _| {
                call(
                    env,
                    inner,
                    "IDirect3DDevice9",
                    "SetVertexDeclaration",
                    vec![0],
                    move |env, _| {
                        if deleted_pixel {
                            call(
                                env,
                                inner,
                                "IDirect3DDevice9",
                                "SetPixelShader",
                                vec![0],
                                move |env, _| finish(env),
                            )
                        } else {
                            finish(env)
                        }
                    },
                )
            },
        );
    }
    if deleted_pixel {
        return call(
            env,
            inner,
            "IDirect3DDevice9",
            "SetPixelShader",
            vec![0],
            move |env, _| finish(env),
        );
    }
    finish(env)
}

/// Apply the D3D8 shadow after the backing call. A guest hook reached by that
/// call may have released the device or deleted the block.
fn finish_state_block(
    env: &mut Env<'_>,
    this: u32,
    handle: u32,
    method: &'static str,
    value: u32,
) -> Outcome {
    let Some(device) = env.ext.get_mut::<State>().devices.get_mut(&this) else {
        return result(INVALID);
    };
    let Some(block) = device.handles.blocks.get(&handle) else {
        return result(INVALID);
    };
    let snapshot = block.snapshot.clone();
    let stages = block.stages;
    let full = block.full;
    let base = device.base_vertex;
    if method == "Capture" {
        let mut captured = snapshot;
        if stages & 1 != 0 {
            captured.vertex = device.handles.live.vertex;
        }
        if stages & 2 != 0 {
            captured.pixel = device.handles.live.pixel;
        }
        if stages & 4 != 0 {
            if full {
                captured.vertex_constants = device.handles.live.vertex_constants.clone();
            } else {
                for key in captured
                    .vertex_constants
                    .keys()
                    .copied()
                    .collect::<Vec<_>>()
                {
                    if let Some(current) = device.handles.live.vertex_constants.get(&key) {
                        captured.vertex_constants.insert(key, *current);
                    }
                }
            }
        }
        if stages & 8 != 0 {
            if full {
                captured.pixel_constants = device.handles.live.pixel_constants.clone();
            } else {
                for key in captured.pixel_constants.keys().copied().collect::<Vec<_>>() {
                    if let Some(current) = device.handles.live.pixel_constants.get(&key) {
                        captured.pixel_constants.insert(key, *current);
                    }
                }
            }
        }
        if stages & 16 != 0 {
            captured.base_vertex = base;
        }
        if stages & 32 != 0 {
            captured.wrap = Some(device.handles.wrap_values());
        }
        if stages & 64 != 0 {
            captured.legacy = Some(device.handles.legacy_values());
        }
        captured.stages = stages;
        let Some(block) = device.handles.blocks.get_mut(&handle) else {
            return result(INVALID);
        };
        block.snapshot = captured;
    } else {
        let vertex = device.handles.live_handle(snapshot.vertex);
        let pixel = device.handles.live_handle(snapshot.pixel);
        let live = &mut device.handles.live;
        if stages & 1 != 0 {
            live.vertex = vertex;
        }
        if stages & 2 != 0 {
            live.pixel = pixel;
        }
        if stages & 4 != 0 {
            if full {
                live.vertex_constants = snapshot.vertex_constants.clone();
            } else {
                live.vertex_constants
                    .extend(snapshot.vertex_constants.clone());
            }
        }
        if stages & 8 != 0 {
            if full {
                live.pixel_constants = snapshot.pixel_constants.clone();
            } else {
                live.pixel_constants
                    .extend(snapshot.pixel_constants.clone());
            }
        }
        if stages & 16 != 0 {
            device.base_vertex = snapshot.base_vertex;
        }
        if stages & 32 != 0 {
            if full {
                device
                    .handles
                    .set_wrap_values(snapshot.wrap.unwrap_or([0; 8]));
            } else {
                // A recorded block only restores the stages it touched.
                let values = snapshot.wrap.unwrap_or([0; 8]);
                for (stage, value) in values.iter().enumerate() {
                    if snapshot.wrap_stages & (1u8 << stage) != 0 {
                        device.handles.set_wrap(stage, *value);
                    }
                }
            }
        }
        if stages & 64 != 0 {
            device
                .handles
                .set_legacy_values(snapshot.legacy.unwrap_or_else(legacy_default));
        }
    }
    result(value)
}
fn delete_state_block(env: &mut Env<'_>, this: u32, handle: u32) -> Outcome {
    let Some(block) = env
        .ext
        .get_mut::<State>()
        .devices
        .get_mut(&this)
        .and_then(|device| device.handles.blocks.remove(&handle))
    else {
        return fail();
    };
    if block.backing == 0 {
        return result(0);
    }
    call(
        env,
        block.backing,
        "IDirect3DStateBlock9",
        "Release",
        vec![],
        |_, hr| result(hr),
    )
}

fn release_block_backings(
    env: &mut Env<'_>,
    mut backings: Vec<u32>,
    then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    let Some(backing) = backings.pop() else {
        return then(env);
    };
    call(
        env,
        backing,
        "IDirect3DStateBlock9",
        "Release",
        vec![],
        move |env, _| release_block_backings(env, backings, then),
    )
}

/// Detach the backing state blocks before a device Reset. D3D8 state blocks
/// survive a reset, so their handles and captured shadow stay; the D3D9 device
/// must see no outstanding state blocks while it resets.
pub(super) fn detach_state_blocks(
    env: &mut Env<'_>,
    inner: u32,
    wrapper: u32,
    then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    let recording = env
        .ext
        .get::<State>()
        .devices
        .get(&wrapper)
        .is_some_and(|device| device.handles.recording.is_some());
    // Allocate the EndStateBlock output before changing any frontend state: a
    // failed allocation must not leave the D3D9 device recording forever.
    let temp = if recording {
        let Some(temp) = scratch(env, 4) else {
            return Outcome::Return(OUT_OF_MEMORY);
        };
        let _ = env.cpu.write_u32(temp, 0);
        Some(temp)
    } else {
        None
    };
    let backings = match env.ext.get_mut::<State>().devices.get_mut(&wrapper) {
        Some(device) => {
            device.handles.recording = None;
            device.handles.take_block_backings()
        }
        None => Vec::new(),
    };
    let Some(temp) = temp else {
        return release_block_backings(env, backings, then);
    };
    call(
        env,
        inner,
        "IDirect3DDevice9",
        "EndStateBlock",
        vec![temp],
        move |env, hr| {
            let mut backings = backings;
            let block = env.cpu.read_u32(temp).unwrap_or(0);
            free(env, temp);
            if hr & 0x8000_0000 == 0 && block != 0 {
                backings.push(block);
            }
            release_block_backings(env, backings, then)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    // spec: GFX-SHADER-1, GFX-SHADER-3
    fn d3d8_vertex_inputs_become_dcls_after_the_shader_header() {
        let original = [0xfffe_0101, 1, u32::MAX];
        let decl = declaration::Declaration {
            elements: vec![],
            constants: vec![],
            inputs: vec![(3, 5, 3)],
        };
        let lowered = inject_dcl(&original, &decl);
        assert_eq!(&lowered[..4], &[0xfffe_0101, 31, 0x8003_0005, 0x900f_0003]);
        assert_eq!(&lowered[4..], &original[1..]);
    }
    #[test]
    // spec: GFX-SHADER-3
    fn state_block_kinds_map_to_independent_stage_masks() {
        // ALL includes wrapping (32) and the D3D8-only states (64); PIXEL and
        // VERTEXSTATE keep their own subsets.
        assert_eq!(state_block_stages(1), Some(127));
        assert_eq!(state_block_stages(2), Some(42));
        assert_eq!(state_block_stages(3), Some(5));
        assert_eq!(state_block_stages(0), None);
        assert_eq!(state_block_stages(4), None);
    }

    #[test]
    // spec: GFX-SHADER-3
    fn generated_handles_are_outside_fvf_values() {
        let mut handles = Handles::default();
        let handle = handles.allocate_handle().unwrap();
        assert!(handle >= HANDLE_BASE);
        assert!(!is_fvf(handle));
        assert!(is_fvf(0x112));
    }
}
