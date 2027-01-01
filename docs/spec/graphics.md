# Programmable graphics

ID prefix: GFX

This spec covers shared CPU compositing, the Direct3D 8 and 9 API front ends, and the private Direct3D 11 API front end. It includes capabilities, shaders, vertex input, samplers, buffers, caches and numerical behavior. `adv-dx` and the GPU renderer in `adv-device` implement them. DirectDraw and Direct3D 7 are in [graphics-directdraw.md](graphics-directdraw.md). Render passes, frame recording and presentation are in [graphics-frames.md](graphics-frames.md).

## Direct3D 9 factory

### GFX-D3D9-1 SDK version and debug flag

**Rule**: `Direct3DCreate9` MUST accept SDK versions 31 and 32, with or without the `D3D_DEBUG_INFO` bit `0x80000000`. It MUST reject all other values.
**Verification**: Test
**Basis**: Windows SDK `d3d9.h` defines debug SDK versions as 31 or 32 with bit `0x80000000` set.

### GFX-D3D9-2 Flip presentation

**Rule**: `CreateDevice` MUST accept FLIP and DISCARD for the implemented windowed swap chain, and COPY only when its profile is installed. A successful FLIP `Present` MUST rotate the front and back buffers while preserving back-buffer COM identities. Windowed `Present` MUST accept only the configured window as a destination override, even when both rectangles are null.
**Verification**: Test
**Basis**: Microsoft `D3DSWAPEFFECT` enumeration guarantees that FLIP rotates the front/back queue while preserving presented back-buffer contents.

### GFX-D3D9-3 D3D9Ex factory and device

**Rule**: `Direct3DCreate9Ex` MUST accept the SDK versions in GFX-D3D9-1 and return a factory supporting both base and Ex interfaces on one identity. A null or unwritable output pointer MUST return `D3DERR_INVALIDCALL`. `CreateDeviceEx` MUST expose both device interfaces on one identity.
**Verification**: Test

- Ex mode queries report the adapter's active progressive X8R8G8B8 mode and identity rotation. The factory and device also accept rotation-only queries. `CreateDeviceEx` and `ResetEx` require a matching fullscreen mode or a null mode when windowed.
- DISCARD and FLIP accept up to 30 back buffers on Ex devices. COPY accepts one.
- Ex devices retain resources and render state across reset. Reset rebinds the implicit targets and sizes the viewport and scissor to the back buffer, preserving the depth range.
- Failed `ResetEx` makes `CheckDeviceState` report device loss until a successful reset. `TestCooperativeLevel` still succeeds. Hidden or minimized destinations report `S_PRESENT_OCCLUDED` independently of refresh pacing. When another device owns fullscreen, the occluded device MUST NOT publish a frame.
- Ex render targets, depth surfaces and plain surfaces with zero extra usage follow the base creation rules. A single-level DEFAULT depth texture MUST supply a depth surface whose binding keeps the texture alive.

### GFX-D3D9-4 Pure devices

**Rule**: `CreateDevice` MUST accept `D3DCREATE_PUREDEVICE` with hardware vertex processing and reject it with software or mixed. A pure device MUST answer every call as an ordinary hardware device does, state queries included.
**Verification**: Test
**Basis**: Windows 11 creates the device and returns the same results and values from its `Get*` methods and state blocks with and without the flag.

## Direct3D 8

Direct3D 8 is a dialect of the Direct3D 9 front. The same objects answer the Direct3D 8 interfaces. Only calls whose words or meaning differ have their own handlers.

### GFX-D3D8-1 Factory, identity and slots

**Rule**: `Direct3DCreate8` MUST accept SDK versions 120 and 220, and its objects MUST answer only the Direct3D 8 interface IDs. Every Direct3D 8 slot MUST have a handler, and a slot with the Direct3D 9 method's stack words and meaning MUST use that handler. Device caps MUST be the Direct3D 9 caps prefix, capped at vs.1.1, ps.1.4 and 96 vertex shader constants.
Neither Caps2 nor CheckDeviceFormat may advertise automatic mipmap generation. A compressed texture's top level MUST hold whole blocks. A level's reported Size MUST be its rows at a pitch aligned to four bytes.
**Verification**: Test
**Basis**: d3d8.h (mingw-w64); Windows 11 d3d8.dll dialect probe

### GFX-D3D8-2 Shaders and state blocks

**Rule**: A vertex shader handle MUST bind a declaration, an optional shader and the declaration's constants, which load together when the handle is set. A handle with bit 0 clear MUST bind that FVF instead, and `GetVertexShader` MUST return the bound handle or FVF. Shader handles and state block tokens MUST NOT hold a device reference, and a vertex shader handle MUST survive Reset.
Deleting a bound shader MUST leave its Get method returning 0. Applying a deleted or released state block token MUST succeed without effect.
A fixed-function declaration MUST map registers to their FVF usages, with a FLOAT4 position as POSITIONT. Creation MUST reject a fixed-function register whose type the FVF cannot carry.
A vs.1.0 or ps.1.0 program MUST run as 1.1. `GetVertexShaderDeclaration` and the `Get*ShaderFunction` methods MUST return the caller's tokens.
**Verification**: Test
**Basis**: d3d8.h; Wine d3d8 declaration tests; Windows 11 d3d8.dll dialect probe

### GFX-D3D8-3 Presentation and Reset

**Rule**: A windowed device MUST present immediately, and a nonzero windowed presentation interval MUST be invalid. `D3DSWAPEFFECT_COPY_VSYNC` MUST present as COPY on the next vertical blank. `Reset` MUST report `D3DERR_DEVICELOST` while default-pool resources are outstanding, and a successful Reset MUST release every state block.
**Verification**: Test
**Basis**: d3d8.h; Windows 11 d3d8.dll dialect probe

### GFX-D3D8-4 Render and stage state

**Rule**: Direct3D 8 render states without a Direct3D 9 counterpart MUST keep their values. `D3DRS_ZBIAS` MUST offset depth by one step of the bound depth format. `SetIndices` MUST carry its base vertex into indexed draws, `GetIndices` and state blocks.
Texture stage addressing, border, filter and LOD states MUST set the stage's sampler. `D3DRS_POINTSIZE_MIN` MUST start at 0, and reading `D3DRS_DEBUGMONITORTOKEN` MUST succeed without writing.
**Verification**: Test
**Basis**: d3d8.h; Windows 11 d3d8.dll dialect probe

### GFX-D3D8-5 CopyRects

**Rule**: `CopyRects` MUST copy each source rectangle to its destination point, or to its own corner without points. A null rectangle array MUST copy the whole surface. Formats MUST match, and every rectangle MUST lie in both surfaces.
System memory to a default surface MUST upload, and default to default MUST copy on the GPU. A default surface MUST read back into system memory whole. Copies between lockable surfaces MUST copy rows, and other pool pairs MUST be unavailable.
**Verification**: Test
**Basis**: d3d8.h

## Native programmable execution

### GFX-METAL-1 Apple programmable draws

**Rule**: Apple ARM programmable draws MUST use native Metal through `adv-gpu`, preserving shader semantics and command order. The GPU owner MUST make every submission and preserve resource completion dependencies.
**Verification**: Test

### GFX-VK-1 Win64 Vulkan

**Rule**: Win64 Vulkan calls MUST retain full-width guest pointers and report the current Win32 drawable area in pixels. Buffer copies MUST observe coherent mapped writes before submission and expose results after fence completion. Dynamic rendering MUST publish the acquired swap chain image through the shared surface store in queue order.
**Verification**: Test

Buffer updates capture their source bytes when recorded. On Win64, packed A8B8G8R8 UNORM images use the same byte order and image capabilities as R8G8B8A8 UNORM.

The shader front preserves the byte offsets and array strides of push constants and uniform buffers by lowering both to read-only storage bindings. It assembles vectors at scalar-aligned offsets from their individual components.

## DXGI

### GFX-DXGI-1 Factory and adapter

**Rule**: A factory created through `CreateDXGIFactory` MUST refuse the Factory1 IID and accept Factory2. Adapter enumeration MUST put the software adapter last. An untracked CPU allocation MUST NOT be reported as video memory.
**Verification**: Test

### GFX-DXGI-2 Swap capability

**Rule**: The swap capability table MUST intersect each swap model's parameters with the presenter's executing paths and attachment backing.
**Verification**: Test

### GFX-DXGI-4 Display coordinates and modes

**Rule**: Output desktop coordinates MUST follow the caller's DPI awareness. Mode enumeration and matching MUST use physical display modes from the shared display owner.
**Verification**: Test

### GFX-DXGI-5 Interface coverage

**Rule**: Every returned DXGI interface MUST publish its generated vtable slots and register an implementation for each slot. Custom rasterizer DLLs MAY return an unsupported result.
**Verification**: Test

Alt+Enter on an associated swap-chain window uses the shared exclusive-mode owner. Either DXGI window-association flag that disables Alt+Enter handling leaves the event to the application.
A null window clears the association and restores default Alt+Enter handling.
Software swap chains remain windowed and reject exclusive fullscreen.

DXGI output ownership uses the same exclusive-mode owner as DirectDraw and DXGI fullscreen transitions. Output gamma and display-surface access follow that owner. A duplication object reads guest publications from the shared presenter and loses access when the display mode or fullscreen ownership changes.
DXGI fullscreen gamma capabilities write 256 equally spaced control points between zero and one, preserving the unused positions. Gamma programming round-trips the full control structure. Scanout uses the first 256 points without scale or offset. Desktop duplication rejects null metadata buffers with `E_INVALIDARG` and preserves the required-size output.

A Win32 desktop process can create a composition chain with a hardware or software device. Its buffers have no window until a compositor attaches the chain.
Flip-model swap chains MUST keep back-buffer zero identity across presentations. Views created from `GetBuffer(0)` target every subsequent presented frame until `ResizeBuffers`.
The D3D11 device exposes one DXGI device face through IDXGIDevice3.
The session delivers EnqueueSetEvent after the earlier graphics work completes.

### GFX-DXGI-6 Swap chain resize references

**Rule**: `ResizeBuffers` MUST first unbind the back buffers from the device's immediate context as listed below. It MUST then return `DXGI_ERROR_INVALID_CALL` while any other reference to a back buffer remains.
**Verification**: Test

- A bound render target view of a back buffer clears every render target slot.
- Any other view of a back buffer clears only its own slot.
- Views the caller holds, deferred context bindings and command lists remain references.

## Capabilities

### GFX-CAP-1 Honest capabilities

**Rule**: Caps and creation results MUST describe executable guest capabilities. Unsupported shader or declaration combinations MUST fail explicitly. D3D9 MUST report two simultaneous render targets with independent bit depths and post-pixel-shader blending.
**Verification**: Test

For supported sizes, CheckDeviceFormat and DEFAULT pool creation MUST agree on plain surfaces, sampled textures, dynamic textures and render targets. Restoring a managed texture MUST preserve its sampling format and alpha interpretation. D3D9 draws and clears require equally sized, distinct color targets. The viewport follows slot 0, and unbinding slots 2 and 3 is a no-op. Blending MUST use each target’s destination alpha, treating opaque formats as alpha one.

### GFX-CAP-2 Shader versions

**Rule**: SM2 MUST be reported by default. The SM3 switch MUST stay independent and default off. Software vertex-processing devices MUST report at most VS2 while the VS3 large constant space is unsupported.
**Verification**: Test

### GFX-CAP-3 Excluded resources

**Rule**: The Direct3D 9 front MUST refuse Shader Model 4+, geometry and tessellation shaders, N-patches, and shader ProcessVertices. It MUST NOT advertise cube textures, volume textures, slots beyond the second render target, or software-VP large constants.
**Verification**: Test

### GFX-CAP-4 Direct3D 11 capability derivation

**Rule**: The Direct3D 11 capability core MUST select the highest level whose mandatory paths execute on the device. Optional compute support and feature queries MUST reflect the selected level and executing paths.
**Verification**: Test

Device and context interfaces through D3D11.2 share their respective base COM
identities. Tiled resource queries report Tier 0.
Input layout creation accepts either a vertex shader or a standalone DXBC input signature.

Modern GPU bindings compact each stage's used registers. Metal binds constant
buffers at their ring offsets, keeps storage images at index 95 and below,
and places overflowing textures and buffers in a Tier 2 argument buffer.
Vulkan uses cached sets when the heap indices exceed the push budget or a push
layout exceeds `maxPushDescriptors`. Descriptor indexing provides the larger
descriptor limits, and read-only storage buffers
can share a packed window on devices without descriptor indexing.
For compact shaders outside the bindless heap, Vulkan numbers descriptors consecutively after packing. Both stages, descriptor writes and dynamic offsets use the same pipeline-wide order. For compact shaders on the Vulkan heap, a runtime array length query uses the bound slice's element count, including when several slices share a descriptor. The heap rewrite converts dynamic array indices to unsigned 32-bit values before adding the slice offset. For fixed-size structures with multiple members, the offset applies to the whole structure, including fields alongside an array. When the device’s storage offset alignment does not guarantee whole blocks, Vulkan uses descriptor sets with byte offsets. Storage atomics and component pointers into writable storage vectors select classic descriptor sets for the pipeline. Whole-vector stores remain eligible for heap binding. Vulkan loads storage structures and arrays member by member, and a vector lane through its whole vector, so every load remains eligible. Constant vector lanes become scalar constants, and clip distances are written in a built-in block. Adreno's compiler requires these forms.

### GFX-CAP-5 Direct3D 11 format capabilities

**Rule**: Reported format and multisample capabilities MUST require an executing path on the resource backing. Queries MUST apply the selected level's restrictions and return the Windows status and output for unsupported formats. Sample counts MUST affect only capability queries and resource validation, except the device-wide 4x attachment requirement of FL 10_0 and above.
**Verification**: Test

Device creation derives format support from the same backing selection used for resource allocation. Typed views reinterpret the stored bits or decode the stored blocks in the view's format. Texture transfers preserve the guest's texel or block layout when the physical backing differs.

Typed UAVs use the native storage view when the format supports the shader's operations. The executor copies between the selected image subresources and a linear buffer around dispatches and draws that require it. An A8 storage view writes alpha through the physical red channel.

Filtering can combine point samples from a format that lacks native linear filtering. Mip generation and resolve can combine texel or sample loads. Vulkan resolves copy between images, and a view in another format averages samples in that format. Expanded packed resolves quantize their result to the guest channel widths.

Vulkan float32 color attachments without native blending use ordered input attachment reads on supporting drivers. This path runs at one sample per pixel and preserves the attachment's float32 storage.

Standard 8x requires the indexed standard sample locations and full raster
coverage in every sample-frequency invocation before applying shader coverage
output. The Metal and Vulkan paths report zero 8x quality levels.

### GFX-CAP-6 Direct3D 7 capability derivation

**Rule**: Direct3D 7 and legacy descriptors MUST report only the fixed-function paths admitted for that device. Texture and depth enumeration MUST use the same admitted paths.
**Verification**: Test

### GFX-CTX-1 Direct3D 11 contexts

**Rule**: Deferred contexts MUST capture commands and CPU inputs, including at feature level 9_3, and require discard on each resource's first map in a list. Command lists MUST preserve order, retain resources, and honor state restoration on finish and execution. Swapping context states MUST restore bindings and their hazard index.
**Verification**: Test

### GFX-INTEROP-1 Direct3D library creation

**Rule**: The D3D10 and D3D10.1 library creation calls MUST use the D3D11 core and return their own interface over the created device. The private core exports MUST use the measured x86 conventions, layer argument handling, and return values. WARP and REFERENCE MUST use the software adapter, and NULL devices MUST validate creation, preserve staging CPU contents, and complete queries without GPU work.
**Verification**: Test

`OpenAdapter10_2` returns nine versions in runtime order and preserves the caller's count and array when the array is too small. Fixed-size capability requests with a mismatched size return `E_UNEXPECTED` without writing the payload.
The adapter's `CreateDevice` callback writes the measured Direct3D and DXGI function-table spans and null entries for the requested interface.

### GFX-INTEROP-2 Direct3D resource interoperability

**Rule**: Shared textures opened within an execution MUST alias one backing allocation. Legacy and NT handles MUST retain their respective lifetimes, and keyed mutexes MUST grant access only after a matching key is released. Packed D24S8 CPU round trips MUST preserve the 24-bit depth code and the 8-bit stencil value exactly.
**Verification**: Test

`GetSharedHandle` succeeds with a null handle on private textures. It returns `E_INVALIDARG` on NT-only textures without writing the output. `CreateSharedHandle` requires the NT handle flag.
A legacy handle retires with the last resource alias, as on RTX after a completed flush. WARP can retain an unreferenced legacy handle until creator-device release.
`GetSharedResourceAdapterLuid` leaves the output untouched on null or unknown handles and returns `DXGI_ERROR_INVALID_CALL` or `D3DERR_INVALIDCALL`, respectively.

Texture gathers use the top mip regardless of sampler filter. Two-dimensional gathers
apply the border color per tap, and cube gathers address across face boundaries.

### GFX-RES-1 Resource common methods

**Rule**: Resource interfaces MUST share per-object private data, priority, device ownership, and type queries. Private interface pointers MUST receive reference transfers on storage, retrieval, replacement, freeing, and object destruction. Stored-only device state MUST round-trip without changing rendered output.
**Verification**: Test

| State or operation | Contract |
|---|---|
| Private data | GUID keys own copied bytes or a `D3DSPD_IUNKNOWN` interface; insufficient buffers return `D3DERR_MOREDATA` and the required size; null outputs query size successfully. |
| Priority | SetPriority returns the previous value; default-pool resources always return zero. PreLoad is a no-op. |
| Device and parent queries | GetDevice and GetDirect3D return AddRef'd interfaces; resource type matches the concrete object. |
| Texture levels | GetLevelCount reports the stored mip count, or one for AUTOGENMIPMAP, whose sublevels have no interface, lock or description. Managed LOD clamps to the mip range and returns its previous value; other pools return zero. |
| Mipmap generation | Caps2 advertises automatic mipmap generation. The default filter is LINEAR and both POINT and LINEAR round-trip. CreateTexture accepts AUTOGENMIPMAP with zero or one level for sampled textures in the default and managed pools and render-target textures in the default pool. BGRA8 and BGRX8 storage get a full chain. Other supported formats keep one level and CheckDeviceFormat reports `D3DOK_NOAUTOGEN`. After a level-zero write or a filter change, the sublevels reflect the new contents and filter by the next draw that samples mipmaps. GenerateMipSubLevels regenerates AUTOGENMIPMAP chains from level zero; other textures and single-level chains are unchanged. |
| Device queries | `GetNumberOfSwapChains` counts only the implicit swap chain. ValidateDevice checks the same active texture operations and arguments as drawing. It reports one pass or rejects an unsupported active argument. |
| Stored-only state | Gamma ramps, clip status, palettes, current palette, cursor visibility and cursor position belong to the device. ShowCursor returns previous visibility. |
| Exclusions | Software rasterizer registration returns `D3DERR_NOTAVAILABLE`; P8 textures and GFX-CAP-3 exclusions remain unsupported. |

## Shaders and state

### GFX-SHADER-1 Bounded bytecode

**Rule**: SM1–3 parsing MUST validate version-specific tokens, register bounds, comments, modifiers, relative addressing, predicates, and control flow without panicking on malformed input.
**Verification**: Test

### GFX-SHADER-2 Creation translation

**Rule**: Shader creation MUST resolve translation before drawing, including reuse of successful cached results. An untranslatable object MUST retain an explicit draw failure instead of producing a successful no-op. A draw MUST decline an unproven color output mask rather than writing a default value.
**Verification**: Review — parser and binding tests do not cover creating an accepted but untranslatable object and then drawing it.

### GFX-SHADER-3 Objects, constants and color outputs

**Rule**: Shader binding MUST validate stage and device ownership while retaining bound objects independently of public references. GetFunction and constant access MUST validate complete ranges and preserve stored bits, including BOOL words. [ps_3_0](https://learn.microsoft.com/en-us/windows/win32/direct3dhlsl/dx9-graphics-reference-asm-ps-registers-output-color) MUST preserve bound attachments unwritten on the active static path without discarding other color, depth or stencil effects.
**Verification**: Test

### GFX-SHADER-4 State blocks and Reset

**Rule**: State blocks MUST preserve recorded stage membership without changing live state during recording. On non-Ex devices, Reset MUST clear bindings, constants, and recording while preserving independently referenced shader objects.
**Verification**: Test

Capture and Apply track versions per state category and inspect values only in
changed categories. They copy only differing captured entries, preserving exact
float bits, uncaptured state and COM ownership. Capturing a complete state category shares its immutable map and content key. An unchanged Capture reuses its
snapshot storage; an unchanged Apply performs no state writes. Redundant fixed-state and constant setters preserve category revisions while recording still captures their membership. Matching Capture/Apply bypass binding preparation and reference transfers; changes outside the captured subset refresh its observed revisions. Applying only shader or buffer changes MUST preserve the fixed-state key cache.

### GFX-SHADER-5 DXBC token coverage

**Rule**: Each accepted SM4 and SM5 opcode, declaration, operand modifier and opcode extension MUST have a Windows fixture. Fixtures accepted by the DXBC parser MUST round-trip byte for byte, and their disassembly MUST match `D3DDisassemble`. Executable value cases MUST agree with the scalar interpreter and the applicable Windows measurements.
**Verification**: Test

The shader-core fixture directory holds the token ledger, Windows shader-creation HRESULTs
and measured readbacks. The guest tests execute captured geometry, hull, domain and class
linkage programs. Residency feedback and double precision have Windows bytecode oracles. The shader core does not report tiled resources or emit
64-bit floating-point operations. Vulkan compares sampled color texels in the shader
when a D3D11 comparison instruction uses a color view. Depth views use depth
comparison sampling where the format supports it.

### GFX-SHADER-6 Expansion order

**Rule**: Expansion MUST preserve primitive order, the leading vertex and winding. It MUST append complete stream-output primitives in order and derive filled sizes from the append scan. Tessellated draws MUST preserve that order across scratch chunks without reading mesh counts back to the CPU.
**Verification**: Test

### GFX-SHADER-7 Pipeline statistics

**Rule**: Pipeline statistics MUST combine recorded work with raster and expansion counts for the stages below. Rasterization-disabled draws MUST contribute zero clipping and fragment counts.
On Metal, multisampled pixel-frequency shaders MUST elect the lowest covered sample of each rasterized primitive piece for the fragment count.
**Verification**: Test

| Stage | Work counted |
|---|---|
| Vertex | Invocations within the Direct3D cache bounds |
| Hull | Submitted patches |
| Domain | Shaded domain points |
| Geometry | Shader instances and emitted primitives |
| Pixel | Invocations within the Direct3D depth and stencil bounds |
| Compute | Threads in direct and indirect dispatches |

Metal keeps query-only tests late for the election. Guest-forced early tests can undercount when the elected sample fails and another covered sample passes.

## Tessellation

### GFX-TESS-1 Fixed-function patch tessellation

**Rule**: The tessellator MUST cull a patch if any edge factor is zero, negative or NaN. It MUST match the Direct3D 11 reference for domain-location bits, primitive counts, connectivity and winding. Primitive order and the first vertex of each triangle MAY vary.
**Verification**: Test
**Basis**: [Direct3D 11.3 functional specification §11.7](https://microsoft.github.io/DirectX-Specs/d3d/archive/D3D11_3_FunctionalSpec.htm#TessellationPattern)

The GPU path counts and emits domain points and indices from the hull shader's output.
The domain shader consumes those points in the same expansion chunk.

## Vertex and raster input

### GFX-INPUT-1 Declarations

**Rule**: Programmable input MUST fetch all 17 supported D3DDECLTYPE formats from raw multistream bytes with D3D component defaults.
**Verification**: Test

### GFX-INPUT-2 Mixed pipelines

**Rule**: VS-only and PS-only draws MUST preserve the fixed stage's supported inputs and outputs. Programmable rasterization MUST apply D3D9 half-pixel, depth, fog, point-size, and clip-plane conventions.
**Verification**: Review — native shader and raster scripts cover these combinations, but no annotated test covers the full mixed-stage raster contract.

### GFX-INPUT-3 Pretransformed vertices

**Rule**: XYZRHW and POSITIONT draws MUST bypass the bound vertex shader while preserving its binding identity and continuing pixel shading. POSITIONT declarations MUST use offset-ordered stream 0 inputs. The generated vertex stage MUST map XYZRHW from raw streams and interpolate only the varyings the pixel stage reads.

Pretransformed draws MUST retain index order. COLOR0 MUST preserve the declared FLOAT4 or D3DCOLOR format.
**Verification**: Test

### GFX-INPUT-4 Fixed texture coordinates

**Rule**: FVF and equivalent declarations MUST preserve eight FLOAT1–4 texture-coordinate sets and D3D default components through mixed pixel shading. Fixed vertex processing for FVF UP draws MUST omit trailing texture coordinates starting outside the guest stride. Fixed UP draws MUST preserve unaligned guest strides by padding captured records for GPU fetch.
**Verification**: Test

### GFX-INPUT-5 Fixed raster limits

**Rule**: Fixed drawing MUST reject unsupported user clipping or point-size effects instead of silently ignoring them.
**Verification**: Test

### GFX-INPUT-6 Expanded upload bound

**Rule**: Expanded fixed-function vertex uploads MUST remain within 16 MiB.
**Verification**: Review — no test reaches the upload limit.

### GFX-INPUT-7 Stream frequencies and instancing

**Rule**: Indexed draws MUST honor stream-zero INDEXEDDATA instance counts and INSTANCEDATA divisor one using instance-step streams and one instanced draw. Declarations and FVF MUST support instancing in programmable and fixed paths. Non-indexed draws MUST ignore stream frequencies.
**Verification**: Test

| State | Contract |
|---|---|
| Set/Get and state blocks | MUST preserve stream frequency values. |
| Unsupported divisors | MUST return D3DERR_NOTAVAILABLE. |
| Reset | MUST restore every stream frequency to one on non-Ex devices. |

### GFX-INPUT-8 FVF state and implicit declarations

**Rule**: SetFVF MUST store any nonzero FVF as state, replacing a bound declaration, and zero MUST succeed without change. After SetFVF, GetVertexDeclaration MUST return one device-retained declaration per FVF, built by the D3D9 FVF element mapping. Draws MUST reject an FVF without a supported layout.
**Verification**: Test
**Basis**: Wine d3d9 `test_fvf_decl_conversion` and `test_fvf_decl_management`, which pass on Windows.

## Direct3D 11 stages

### GFX-STAGE-1 Stream output

**Rule**: Each stream output buffer MUST track its own filled byte size and preserve it on append bindings. Stream-output queries MUST distinguish complete primitives written from those that exceed available storage. `DrawAuto` MUST consume the filled byte size using the input assembler offset and stride from slot zero.
**Verification**: Test

An unbound target counts as full when calculating primitives written.
The overflow predicate compares storage needed with primitives written for its selected stream or for every stream in the unqualified query.
Stream-specific overflow selectors are accepted by `CreateQuery` and refused by `CreatePredicate`.

### GFX-STAGE-2 Indirect dispatch

**Rule**: Indirect dispatch MUST consume its group counts at execution in recording order.
**Verification**: Test

### GFX-STAGE-3 Class linkage

**Rule**: Each draw MUST use the class instances captured at shader binding to select the interface function tables. Reads through `this[]` MUST use the constant, texture and sampler offsets of the bound instances. Named array elements MUST advance each offset by its class stride.
**Verification**: Test

Named lookup returns a name and index even without a matching shader declaration. A named instance reports zero offsets and an empty type name. Binding resolves its class and offsets against the selected shader. Name getters terminate truncated strings and report the full size including the terminator.

### GFX-STAGE-4 Output merger UAVs

**Rule**: At feature level 11_0 pixel shaders MUST access their bound output-merger UAVs and execute UAV writes even without color or depth attachments.
Independent Metal multisample pixel-frequency shaders MUST restrict UAV stores and atomics to the lowest covered sample of each rasterized primitive piece.
Dependent Metal multisample pixel-frequency pipelines MUST retain native UAV execution and be counted and warned once.
**Verification**: Test

A shader is dependent when a UAV load or atomic result influences an output, a discard or a later UAV operation.

### GFX-STAGE-5 Geometry shader raster routing

**Rule**: Each primitive MUST use the viewport, scissor and attachment slice selected by the leading geometry shader output vertex. Unread viewport and render-target array indices in a pixel shader signature MUST NOT require fragment inputs. Texture3D attachment indices MUST be relative to the view’s first W slice at its mip, and clears MUST cover all its slices.
**Verification**: Test

### GFX-STAGE-6 Output merger sample mask

**Rule**: A draw MUST intersect raster coverage with the low bits of the output-merger sample mask for the bound sample count. Pixel shader input coverage includes the mask, and at one sample only bit 0 applies. Pixel shader output coverage further limits the written samples and disables alpha-to-coverage.
**Verification**: Test — private D3D11 color, depth and coverage draws at one and four samples.

Vulkan uses the pipeline sample mask. Lavapipe can report shader input coverage for a subset of the covered samples. Metal uses fragment output coverage for partial masks. Metal can narrow shader input coverage and run UAV operations on excluded samples. Forced early depth and stencil writes can precede the shader mask.

A clipped primitive can execute whole or in pieces. Each invocation sees the coverage of its piece. Half-coverage UNORM8 resolves permit either adjacent integer result.

### GFX-STAGE-7 Unbound shader resources

**Rule**: Reads, samples, queries and returning atomics on unbound Direct3D 11 shader resource or unordered access slots MUST return zero in every channel. Stores and non-returning atomics on unbound unordered access slots MUST complete without effect.
**Verification**: Test
**Basis**: [Direct3D 11.3 functional specification §4.2.5](https://microsoft.github.io/DirectX-Specs/d3d/archive/D3D11_3_FunctionalSpec.htm#NullResource)

## Samplers

### GFX-SAMPLER-1 Addressing

**Rule**: Every sampler slot MUST preserve U/V/W address defaults, queries, and state-block values. Two-dimensional sampling MUST NOT consume W coordinates.
**Verification**: Test

### GFX-SAMPLER-2 Neutral values

**Rule**: Sampler state MUST preserve zero LOD bias including negative zero, anisotropy 1, and zero sRGB, element-index, and displacement-offset values. Setters, queries, and state blocks MUST agree, while unsupported nondefault effects MUST fail explicitly.
**Verification**: Test

### GFX-SAMPLER-3 Locked textures

**Rule**: Draws MUST sample a CPU-locked texture's last unlocked GPU contents instead of failing. DC leases and pending texture transfers MUST still reject sampling.
**Verification**: Test

### GFX-SAMPLER-4 Staged uploads

**Rule**: Pixels in formats stored by the GPU MUST be copied once from guest memory into GPU staging memory, reaching textures by GPU copy. Replayable snapshots MUST own their buffers independently of command chunks and upload-ring capacity. Buffers MUST be reused only after GPU completion.
**Verification**: Test

- The staging pool MUST choose the smallest free buffer that fits and has the required memory class.
- The pool MUST retain at most 64 MiB of free buffers. Optional shader copies MUST leave the ordinary storage descriptor budget available.

### GFX-SAMPLER-5 Luminance textures

**Rule**: Sampled `D3DFMT_L8` textures MUST store one byte per guest texel and sample that byte in all three color channels with opaque alpha.
**Verification**: Test

### GFX-SAMPLER-6 Compressed textures

**Rule**: Sampled `DXT1` through `DXT5` textures MUST use 4×4 block pitch and length in guest memory and decode block updates to BGRA8 on upload.
**Verification**: Test

## Bounded buffers

### GFX-BUFFER-1 Constant layout

**Rule**: Each stage's uniform block MUST contain 256 float4, 16 int4, 16 Boolean-vector slots, and bump state within 4864 bytes. Draw parameters MUST occupy at most 640 bytes.
**Verification**: Review — the fixed layouts match these sizes, but no size assertion or test pins both byte limits.

### GFX-BUFFER-2 Upload bounds

**Rule**: Uniforms MUST use 256-byte alignment in a shared fixed/programmable batch of at most 32 draws. Batches MUST flush before storage reuse, external writes, readback, frame publication, producer changes, and oversized draws, which MUST submit immediately. Buffers MUST receive at most one queue write per batch, and adjacent identical constants MUST reuse their offset.
**Verification**: Test

### GFX-BUFFER-3 Version limits

**Rule**: Pixel shader register access MUST obey its shader version even when the neutral constant block has greater capacity.
**Verification**: Test

## Caches

### GFX-CACHE-1 Pipeline variants

**Rule**: Pipeline keys MUST include immutable program identity, texture visibility, vertex layout, and blend, depth, and raster state. Program construction MUST assign an identity retained by clones. The pipeline cache MUST retain at most 2048 entries with LRU eviction.
**Verification**: Test — identity and LRU eviction are covered, but complete key-component coverage also requires review.

D3D11 caches translated and parsed stage variants per device. Entries compare the shader
objects, resolved linkage, and all code-generation inputs, and retire when a referenced shader
object is destroyed. The depth-only mask variants live with the device. Draw offsets, strides
and primitive counts are uniform data. Graphics counter builds report variant hits, misses and
the D3D11 frame of the last miss.

### GFX-CACHE-2 WGSL cache validity

**Rule**: Disk WGSL cache keys MUST include bytecode SHA-256 and translator ABI. Disk reads MUST validate checksums and WGSL with naga, regenerating corrupt or incompatible entries.
**Verification**: Test

### GFX-CACHE-3 Disk cache bounds

**Rule**: WGSL disk caching MUST enforce a total byte limit and atomic replacement. Vulkan cache blobs MUST be adapter-keyed, bounded to 32 MiB, and SHA-256 checked, with incompatible driver data discarded.
**Verification**: Test — byte and partition budgets, corruption, native driver-size boundaries and incompatible-header fallback.

### GFX-CACHE-4 Cache location

**Rule**: Disk caches and Vulkan health sentinels MUST write only under an explicitly selected host cache directory. Backends without native pipeline caching MUST retain portable WGSL caching. Checksum-validated Vulkan health archives MUST partition by adapter identity, cap at four partitions, and mask crashing probe steps.
**Verification**: Test — health sentinel recovery and partition caps; filesystem-write absence across all backends also requires review.

### GFX-CACHE-5 Repeated shader creation

**Rule**: Identical bytecode MAY reuse successful translations while preserving independent shader objects and exact GetFunction bytes. Each process translation cache MUST retain at most 1024 entries, with at most 32 MiB of bytecode, WGSL, and sampler payloads. Translation and assembled-program caches MUST evict oldest entries individually instead of clearing unrelated entries.
**Verification**: Test

### GFX-CACHE-7 Background compilation

**Rule**: Shader translation and module preparation MUST start at resource creation on a separately bounded, lower-priority worker. Demand MUST take queued work or join its existing compilation, preserving identical source and results. The worker MUST retain at most 64 queued jobs and 32 MiB, leaving work demand-driven if reversible priority reduction fails.
Foreground waits MUST temporarily raise the compiler's priority on Apple, Linux and Android hosts and restore it after the final waiter resumes.
Binding changes MUST NOT start speculative preparation for transient shader pairs. Shader and declaration creation MUST anticipate driver pipelines from bound draw state, sharing recipe jobs with demand. Anticipated recipes MUST retain at most 16 jobs and 32 MiB, be evicted before demanded pipelines, and persist only after demand.
**Verification**: Test — queue takeover, running-work joins and priority-donation lifetime; platform priority selection also requires review.

## Numerical comparisons

### GFX-NUM-1 Floating-point semantics

**Rule**: D3D9 shader arithmetic MUST use f32 and preserve reference behavior for special values, including zero multiplication, reciprocal zero, and logarithm zero.
SM1–3 programs MUST reach WGSL emission and scalar execution through one lowering into the shared register IR, so both apply one set of rules; predication MUST select each destination component by its predicate component.
SM4–5 WGSL emission and scalar execution MUST apply the same DXBC arithmetic rules.
DXBC floating-point arithmetic MUST flush denormals to sign-preserved zero where the instruction requires it.
DXBC `f32tof16` MUST round toward zero and clamp finite overflow to the largest finite half.
SM4–5 WGSL emission and scalar execution MUST agree on typed view values, resource queries, and UAV counter operations.
**Verification**: Test

## Surface copies

### GFX-COPY-1 Texture destinations and RGBX

**Rule**: Texture surfaces used by `StretchRect` MUST retain their container ownership until asynchronous completion. RGBX-to-ARGB copies MUST produce opaque alpha and preserve pixels outside the destination rectangle. Copies MUST NOT consume or modify guest drawing state.
Copies MUST track reads and writes at the selected mip levels. StretchRect MUST reject copies within one allocation before recording.
StretchRect MUST scale in-bounds source rectangles into render targets with NONE, POINT or LINEAR. NONE and POINT use nearest sampling. StretchRectFilterCaps MUST report point and linear filtering for both minification and magnification.
**Verification**: Test

### GFX-COPY-2 Lockable render targets

**Rule**: Standalone non-multisampled render targets created with Lockable MUST support CPU locks through ordered GPU readback and writable unlock uploads. Targets created without Lockable MUST reject CPU locks. Read-only unlocks MUST preserve GPU contents.
**Verification**: Test
**Basis**: Microsoft Direct3D 9 `IDirect3DDevice9::CreateRenderTarget` and `IDirect3DSurface9::LockRect`.

CPU-only surfaces and managed texture-level locks preserve pending recorded commands; only GPU-backed locks require a readback barrier.

### GFX-FIXED-1 Lighting and materials

**Rule**: Fixed vertex processing MUST apply directional, point and spot lighting, material sources, ambient, emissive and enabled specular contributions using D3D9 equations. Light and material setters, queries and state blocks MUST preserve their values, with arbitrary light indices and at most eight active lights per draw. `MultiplyTransform` MUST premultiply the stored transform by the supplied matrix.
**Verification**: Test
**Basis**: Microsoft Direct3D 9 mathematics of lighting and `IDirect3DDevice9::MultiplyTransform`.

### GFX-FIXED-2 Fog, texture factor and shading

**Rule**: Fixed draws MUST implement D3D9 fog and point scaling as exceptions to GFX-INPUT-5, plus texture factor, shading, blend factors, depth bias and sRGB. Fog and specular MUST follow texture combining without changing the combined alpha. Fixed vertex stages MUST run on the shared GPU shader path and specialize on layout, lighting, fog and point-scaling inputs.
Fixed texture stages MUST apply supported operations to their selected arguments, including when both arguments use the same source. D3D9 MUST advertise DISABLE, SELECTARG1, SELECTARG2, MODULATE, MODULATE2X, MODULATE4X, ADD, SUBTRACT, BLENDDIFFUSEALPHA and BLENDTEXTUREALPHA. Both stages MUST interpolate color and alpha from argument two to argument one. BLENDDIFFUSEALPHA MUST use the original diffuse alpha. BLENDTEXTUREALPHA MUST use the current stage's sampled texture alpha.
**Verification**: Test
**Basis**: Microsoft Direct3D 9 fog formulas, texture arguments and shading modes.

A disabled color operation or an unbound texture selected by the first color argument ends the cascade before that stage, including its alpha operation. Unused arguments and disabled stages MUST remain readable through getters and state blocks without affecting sampling, validation or draw reuse.

### GFX-COPY-3 System-memory surface uploads

**Rule**: UpdateSurface MUST upload matching-format SYSTEMMEM surfaces or texture levels into DEFAULT destinations, honoring optional source rectangles and destination points. Invalid pools, formats, locked surfaces, depth/stencil, multisampling, and out-of-bounds rectangles MUST return D3DERR_INVALIDCALL. Uploads MUST preserve pixels outside the destination rectangle and track resource-level writes.
**Verification**: Test

### GFX-COPY-4 Plain-surface formats and color fills

**Rule**: DEFAULT offscreen plain surfaces MUST accept every format CheckDeviceFormat advertises for plain surfaces. ColorFill MUST store the D3DCOLOR truncated to the surface format, as a locked write of that texel would. Lock readback MUST return exactly those packed texels.
**Verification**: Test
**Basis**: Wine d3d9 `colorfill_test`, which passes on Windows.

Even-sized DEFAULT plain surfaces in I420, IYUV, YV12 and NV12 expose contiguous planes in guest memory with a luma pitch equal to the width. Unlock converts the sampling image even when the planes span several host allocations, preserving the original bytes for subsequent locks. StretchRect accepts these sources for A8R8G8B8 and X8R8G8B8 destinations.

Plain surfaces with native texels stage dirty regions in packed rows. An outstanding upload MUST NOT require a copy of the entire CPU baseline to update a smaller region. Pending uploads MUST retain immutable pixels through GPU completion. Whole tiles may share immutable rows from up to 16 retained uploads per surface for the next CPU comparison. A partial tile update MUST preserve the baseline outside the lock. Retained staging capacity for these comparisons MUST stay within twice the total size of the covered tiles, counting edge tiles at full size.

R5G6B5 render targets MUST retain 5/6/5 precision for GPU sampling and CPU readback. Clear and ColorFill MUST truncate the same channel bits. Capability checks and creation require backing that supports rendering, blending and filtered sampling.

### GFX-COPY-5 Scaling into plain surfaces

**Rule**: StretchRect MUST return `D3DERR_INVALIDCALL` when it would scale into an offscreen plain surface. `IDirectXVideoProcessor::VideoProcessBlt` MUST scale into the surfaces of its video service, whose descriptions report no render-target usage.
**Verification**: Test
**Basis**: Observed on Windows 11.

The host draws `VideoProcessBlt` in place of Wine's `dxva2` (NAT-BODY-23).

### GFX-STATE-1 Neutral fixed state

**Rule**: Defaults, setters, and queries MUST agree for DITHERENABLE, COLORVERTEX, WRAP0–WRAP7, and AMBIENT. Enabling dithering or texture-coordinate wrapping MUST fail explicitly. AMBIENT MUST accept and preserve every DWORD value.
**Verification**: Test

Withdrawn: GFX-CACHE-6, GFX-NUM-2, GFX-NUM-3, GFX-NUM-4, GFX-NUM-5

### GFX-CACHE-8 Persistent pipeline identity

**Rule**: Actual pipeline recipes MUST persist per game, partitioned by backend, driver identity and target format. Recipes MUST include shader content, texture visibility, vertex layouts and immutable render state. Missing, corrupt or incompatible archives MUST fall back to identical demand compilation.
**Verification**: Test — warm restart, content keys, corruption and version/driver rejection.

Every save writes the current recipes. A supported driver archive unchanged since its last serialization, or loaded and unextended, repeats that payload.

### GFX-CACHE-9 Recipe budgets

**Rule**: Versioned, checksum-validated archives MUST retain at most 512 recipes and 8 MiB per partition. Oldest recipes and driver partitions MUST be evicted, retaining at most four partitions.
**Verification**: Test

### GFX-CACHE-10 Prebuilding and counters

**Rule**: Prebuilding MUST share one result with demand and yield at pipeline boundaries during foreground compilation. Reports MUST count foreground waits and nanoseconds, anticipated pipeline draws, prebuild hits and misses, persisted recipes and discarded archives.
**Verification**: Test — shared prebuild/demand results and warm restart; report assembly also requires review.
