//! The Direct3D 11, Direct3D 10 and DXGI methods whose Win32 handlers answer
//! 64-bit callers through the [`bridge`].
//!
//! A deferred context records such a call as the Win32 one it runs as, so a
//! command list replays it like any other.
use super::super::device::Source;
use super::*;
use crate::d3d11::caps::Report;
use crate::d3d11::desc::{self, Buffer, Texture};
use crate::win64::bridge::{self, Count, Front, Parameter, Rule, Storage};
use crate::win64::{Loan, lend, reclaim};
use adv_abi::types::{
    D3D10_BUFFER_DESC, D3D11_TEXTURE1D_DESC, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE3D_DESC,
};

pub(crate) const WIN64: Front = Front {
    module: "d3d11.dll",
    faces: &[
        ("ID3D10BlendState1", None),
        ("ID3D10Buffer", None),
        ("ID3D10DepthStencilState", None),
        ("ID3D10DepthStencilView", None),
        ("ID3D10Device1", None),
        ("ID3D10GeometryShader", None),
        ("ID3D10InputLayout", None),
        ("ID3D10PixelShader", None),
        ("ID3D10Predicate", None),
        ("ID3D10Query", None),
        ("ID3D10RasterizerState", None),
        ("ID3D10RenderTargetView", None),
        ("ID3D10SamplerState", None),
        ("ID3D10ShaderResourceView1", None),
        ("ID3D10Texture1D", None),
        ("ID3D10Texture2D", None),
        ("ID3D10Texture3D", None),
        ("ID3D10VertexShader", None),
        ("ID3D11BlendState1", None),
        ("ID3D11Buffer", None),
        ("ID3D11ClassInstance", None),
        ("ID3D11ClassLinkage", None),
        ("ID3D11CommandList", None),
        ("ID3D11ComputeShader", None),
        ("ID3D11DepthStencilState", None),
        ("ID3D11DepthStencilView", None),
        ("ID3D11Device2", None),
        ("ID3D11DeviceContext2", None),
        ("ID3D11DomainShader", None),
        ("ID3D11GeometryShader", None),
        ("ID3D11HullShader", None),
        ("ID3D11InputLayout", None),
        ("ID3D11PixelShader", None),
        ("ID3D11Predicate", None),
        ("ID3D11Query", None),
        ("ID3D11RasterizerState1", None),
        ("ID3D11RenderTargetView", None),
        ("ID3D11SamplerState", None),
        ("ID3D11ShaderResourceView", None),
        ("ID3D11Texture1D", None),
        ("ID3D11Texture2D", None),
        ("ID3D11Texture3D", None),
        ("ID3D11UnorderedAccessView", None),
        ("ID3D11VertexShader", None),
        ("ID3DDeviceContextState", None),
        ("IDXGIDevice3", None),
        ("IDXGIKeyedMutex", None),
        ("IDXGIResource1", None),
        ("IDXGISurface2", None),
    ],
    exports: &[],
    undocumented: &[(
        "D3D11CoreCreateDevice",
        &[
            "IDXGIFactory",
            "IDXGIAdapter",
            "u32",
            "HMODULE",
            "u32",
            "D3D_FEATURE_LEVEL*",
            "u32",
            "u32",
            "ID3D11Device*",
            "D3D_FEATURE_LEVEL*",
        ],
    )],
    rule,
    refusal: |_, _| Error::InvalidArgument.hresult(),
    storage,
};

fn rule(face: &str, method: &str, index: usize) -> Option<Rule> {
    // Every stage's bindings share their shape, whatever the stage.
    let stage = ["VS", "HS", "DS", "GS", "PS", "CS"];
    let stage = stage.iter().find_map(|stage| method.strip_prefix(stage));
    match (face, stage) {
        ("ID3D11DeviceContext2" | "ID3D10Device1", Some(method)) => binding(method, index),
        ("ID3D11DeviceContext2" | "ID3D10Device1", None) => {
            context(method, index).or_else(|| device(face, method, index))
        }
        _ => device(face, method, index),
    }
}

/// A stage's `Get` or `Set` of consecutive slots, or of its shader.
fn binding(method: &str, index: usize) -> Option<Rule> {
    match (method, index) {
        ("GetShader", 2) => Some(Rule::Array(Count::At(3))),
        // The number of class instances is a value of its own, and those to set are
        // the shader's own entry's.
        ("GetShader" | "SetShader", _) => None,
        (method, 3..) if method.starts_with("Get") => Some(Rule::Array(Count::Argument(2))),
        (method, 3..) if method.starts_with("Set") => Some(Rule::Array(Count::Argument(2))),
        _ => None,
    }
}

fn context(method: &str, index: usize) -> Option<Rule> {
    use Count::{Argument, At, Fixed};
    use Rule::{Array, Exactly};
    Some(match (method, index) {
        ("IAGetVertexBuffers", 3..) => Array(Argument(2)),
        ("IASetVertexBuffers", 3..) => Array(Argument(2)),
        ("SOGetTargets", 2..) => Array(Argument(1)),
        ("SOSetTargets", 2..) => Array(Argument(1)),
        ("OMGetRenderTargets", 2) => Array(Argument(1)),
        ("OMSetRenderTargets", 2) => Array(Argument(1)),
        ("OMGetRenderTargetsAndUnorderedAccessViews", 2) => Array(Argument(1)),
        ("OMGetRenderTargetsAndUnorderedAccessViews", 6) => Array(Argument(5)),
        ("OMSetRenderTargetsAndUnorderedAccessViews", 2) => Array(Argument(1)),
        ("OMSetRenderTargetsAndUnorderedAccessViews", 6 | 7) => Array(Argument(5)),
        ("OMGetBlendState", 2) => Array(Fixed(4)),
        ("OMSetBlendState", 2) => Array(Fixed(4)),
        ("RSGetViewports" | "RSGetScissorRects", 2) => Array(At(1)),
        ("RSSetViewports" | "RSSetScissorRects", 2) => Array(Argument(1)),
        ("ClearRenderTargetView", 2) => Array(Fixed(4)),
        ("ClearUnorderedAccessViewUint" | "ClearUnorderedAccessViewFloat", 2) => Array(Fixed(4)),
        ("ClearView", 2) => Array(Fixed(4)),
        ("ClearView", 3) => Array(Argument(4)),
        ("DiscardView1", 2) => Array(Argument(3)),
        ("GetData", 2) => Array(Argument(3)),
        // An entry of its own has a GPU to update.
        ("UpdateSubresource" | "UpdateSubresource1", 4) => Exactly(Parameter::Opaque),
        // Tiled resources do not exist, so nothing reads what would map them.
        ("UpdateTileMappings", 3 | 4 | 6..=9) => Exactly(Parameter::Opaque),
        ("UpdateTiles", 4) => Exactly(Parameter::Opaque),
        _ => return None,
    })
}

fn device(face: &str, method: &str, index: usize) -> Option<Rule> {
    use Count::{Argument, At};
    use Rule::{Array, Exactly};
    Some(match (face, method, index) {
        ("", "D3D11CoreCreateDevice", 5) => Array(Argument(6)),
        ("ID3D11Device2", "GetResourceTiling", 7) => Array(At(5)),
        ("ID3D11Device2", "CreateDeviceContextState", 2) => Array(Argument(3)),
        // These have entries of their own.
        ("ID3D11Device2", method, _)
            if super::super::device::win64::lookup(&format!("{face}::{method}")).is_some() =>
        {
            Exactly(Parameter::Opaque)
        }
        ("ID3D11ClassInstance", "GetInstanceName" | "GetTypeName", 1) => Array(At(2)),
        ("ID3D10Query" | "ID3D10Predicate", "GetData", 1) => Array(Argument(2)),
        ("ID3D10Device1", "CreateInputLayout", 1) => Array(Argument(2)),
        ("ID3D10Device1", "CreateInputLayout", 3) => Array(Argument(4)),
        (
            "ID3D10Device1",
            "CreateVertexShader"
            | "CreateGeometryShader"
            | "CreateGeometryShaderWithStreamOutput"
            | "CreatePixelShader",
            1,
        ) => Array(Argument(2)),
        ("ID3D10Device1", "CreateGeometryShaderWithStreamOutput", 3) => Array(Argument(4)),
        ("ID3D10Device1", "CheckCounter", 4 | 6 | 8) => Array(At(index as u8 + 1)),
        ("ID3D10Device1", "CreateBuffer", 2) => {
            Exactly(Parameter::Initial(|call, arguments, index, pitches| {
                initial(call, arguments, (index, pitches), buffer)
            }))
        }
        ("ID3D10Device1", "CreateTexture1D", 2) => {
            Exactly(Parameter::Initial(|call, arguments, index, pitches| {
                initial(call, arguments, (index, pitches), texture_1d)
            }))
        }
        ("ID3D10Device1", "CreateTexture2D", 2) => {
            Exactly(Parameter::Initial(|call, arguments, index, pitches| {
                initial(call, arguments, (index, pitches), texture_2d)
            }))
        }
        ("ID3D10Device1", "CreateTexture3D", 2) => {
            Exactly(Parameter::Initial(|call, arguments, index, pitches| {
                initial(call, arguments, (index, pitches), texture_3d)
            }))
        }
        ("IDXGIDevice3", "CreateSurface", 5) => Array(Argument(2)),
        ("IDXGIDevice3", "QueryResourceResidency", 1) => Array(Argument(3)),
        ("IDXGIDevice3", "QueryResourceResidency", 2) => Array(Argument(3)),
        ("IDXGIDevice3", "OfferResources" | "ReclaimResources", 2) => Array(Argument(1)),
        ("IDXGIDevice3", "ReclaimResources", 3) => Array(Argument(1)),
        _ => return bridge::private_data(method, index),
    })
}

/// The bytes a Direct3D 10 creator reads for one subresource, once its row and
/// slice pitch are known. The description becomes the Direct3D 11 one the creator
/// makes of it, and one it refuses has none.
fn initial<T: Pod>(
    call: &mut Call<'_>,
    arguments: &[u64],
    (index, pitches): (u32, Option<(u32, u32)>),
    describe: impl FnOnce(T, &Report, u64) -> Result<Resource, desc::Error>,
) -> Option<Option<u32>> {
    let desc = call.read(GuestPtr64::new(arguments[1])).ok()?;
    let env = &call.env();
    let device = Interface::from(GuestPtr64::new(arguments[0])).0;
    let device = table(env).canonical(&env.sys.objects, device)?;
    let limit = env.ext.get::<State>().devices.max_buffer_size;
    let resource = describe(desc, device::report(env, device).ok()?, limit).ok()?;
    (index < resource.subresources()).then(|| {
        let (row, slice) = pitches.unwrap_or_default();
        Source::new(resource, index, row, slice)
            .ok()
            .map(|source| source.bytes)
    })
}

fn buffer(desc: D3D10_BUFFER_DESC, report: &Report, limit: u64) -> Result<Resource, desc::Error> {
    Buffer::new(d3d10::buffer_11(desc), true, report, limit).map(Resource::Buffer)
}

fn texture_1d(
    mut desc: D3D11_TEXTURE1D_DESC,
    report: &Report,
    _: u64,
) -> Result<Resource, desc::Error> {
    desc.MiscFlags = d3d10::resource_flags_11(desc.MiscFlags);
    Texture::new_1d(desc, true, report).map(Resource::Texture)
}

fn texture_2d(
    mut desc: D3D11_TEXTURE2D_DESC,
    report: &Report,
    _: u64,
) -> Result<Resource, desc::Error> {
    desc.MiscFlags = d3d10::resource_flags_11(desc.MiscFlags);
    Texture::new_2d(desc, true, report).map(Resource::Texture)
}

fn texture_3d(
    mut desc: D3D11_TEXTURE3D_DESC,
    report: &Report,
    _: u64,
) -> Result<Resource, desc::Error> {
    desc.MiscFlags = d3d10::resource_flags_11(desc.MiscFlags);
    Texture::new_3d(desc, true, report).map(Resource::Texture)
}

/// Storage a method maps or unmaps: that of a resource, or what a deferred context
/// keeps of its next contents.
struct Mapping {
    context: Option<u32>,
    resource: u32,
    subresource: u32,
}

impl Mapping {
    fn of(resource: u32, subresource: u32) -> Self {
        Self {
            context: None,
            resource,
            subresource,
        }
    }
    /// Of `Map` and `Unmap(this, resource, subresource)` of a context.
    fn context(env: &Env<'_>) -> Self {
        Self {
            context: Some(env.arg(0)),
            ..Self::of(env.arg(1), env.arg(2))
        }
    }

    /// The deferred context that records the map, if one does.
    fn recording(&self, env: &Env<'_>) -> Option<u32> {
        self.context
            .filter(|&context| context::is_recording(env, context))
    }

    fn loan(&self, env: &Env<'_>, mode: u32) -> Option<Loan> {
        const READ: u32 = 1;
        const WRITE_DISCARD: u32 = 4;
        let table = table(env);
        let pointer = table.canonical(&env.sys.objects, self.resource)?;
        let object = table.get(&env.sys.objects, pointer)?;
        let storage = match self.recording(env) {
            Some(context) => context::recorded_mapping(env, context, pointer)?,
            None => object.mapped_storage()?,
        };
        if self.subresource >= object.resource()?.subresources() {
            return None;
        }
        let layout = storage.layout(self.subresource);
        Some(Loan {
            owner: storage.allocation(),
            at: layout.slice(storage.pointer(), 0),
            length: layout.size(),
            read: mode != WRITE_DISCARD,
            written: mode != READ,
        })
    }

    /// Lend the caller what a map with `mode` answered it with, in `length` bytes
    /// at `output`.
    fn map(self, env: &mut Env<'_>, mode: u32, (output, length): (u32, usize)) -> u32 {
        let Some(loan) = self.loan(env, mode) else {
            return Error::InvalidArgument.hresult();
        };
        if lend(env, loan).is_ok() {
            return 0;
        }
        // The caller gets no address, so it has no map either.
        let _ = env.cpu.write(output, &[0; 12][..length]);
        let recording = self.recording(env);
        if let Some(resource) = table(env).canonical(&env.sys.objects, self.resource) {
            context::drop_map(env, recording, resource, self.subresource);
        }
        Error::Object(ObjectError::Exhausted).hresult()
    }

    /// Take back what the caller leaves, before the front looks at it.
    fn unmap(self, env: &mut Env<'_>) {
        if let Some(loan) = self.loan(env, 0) {
            // Memory the caller took from itself is its own to miss.
            let _ = reclaim(env, loan.at, loan.length);
        }
    }
}

/// Maps lend the caller the storage until the unmap.
fn storage(face: &str, method: &str) -> Storage {
    let maps = |after| Storage {
        before: None,
        after: Some(after),
    };
    let unmaps = |before| Storage {
        before: Some(before),
        after: None,
    };
    match (face, method) {
        ("ID3D11DeviceContext2", "Map") => maps(|env, answer| match answer {
            0 => Mapping::context(env).map(env, env.arg(3), (env.arg(5), 12)),
            refused => refused,
        }),
        ("ID3D11DeviceContext2", "Unmap") => unmaps(|env| Mapping::context(env).unmap(env)),
        ("ID3D10Buffer", "Map") => maps(|env, answer| match answer {
            0 => Mapping::of(env.arg(0), 0).map(env, env.arg(1), (env.arg(3), 4)),
            refused => refused,
        }),
        ("ID3D10Buffer", "Unmap") => unmaps(|env| Mapping::of(env.arg(0), 0).unmap(env)),
        ("ID3D10Texture1D" | "ID3D10Texture2D" | "ID3D10Texture3D", "Map") => {
            maps(|env, answer| match answer {
                0 => {
                    let name = &env.sys.thunks.get(env.thunk).name;
                    let length = match name.split_once("::") {
                        Some(("ID3D10Texture1D", _)) => 4,
                        Some(("ID3D10Texture2D", _)) => 8,
                        _ => 12,
                    };
                    let output = (env.arg(4), length);
                    Mapping::of(env.arg(0), env.arg(1)).map(env, env.arg(2), output)
                }
                refused => refused,
            })
        }
        ("ID3D10Texture1D" | "ID3D10Texture2D" | "ID3D10Texture3D", "Unmap") => {
            unmaps(|env| Mapping::of(env.arg(0), env.arg(1)).unmap(env))
        }
        ("IDXGISurface2", "Map") => maps(|env, answer| match answer {
            0 => {
                // DXGI_MAP_WRITE | DXGI_MAP_DISCARD
                let mode = if env.arg(2) == 6 { 4 } else { env.arg(2) };
                Mapping::of(env.arg(0), 0).map(env, mode, (env.arg(1), 8))
            }
            refused => refused,
        }),
        ("IDXGISurface2", "Unmap") => unmaps(|env| Mapping::of(env.arg(0), 0).unmap(env)),
        _ => Storage::default(),
    }
}
