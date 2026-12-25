# DirectDraw and programmable graphics

ID prefix: GFX

This spec covers shared CPU compositing, the DirectDraw and Direct3D 9 API front ends, and the private Direct3D 11 API front end. It includes capabilities, shaders, vertex input, samplers, buffers, caches and numerical behavior. `adv-dx` and the GPU renderer in `adv-device` implement them.

## DirectDraw

### GFX-BLT-1 Measured DirectDraw Blt rules

**Rule**: DirectDraw Blt MUST select display-driver rules only when both surfaces declare video memory. It MUST use the GPU executor only when both participating rectangles are GPU-current. Both executors MUST match the measured stretch, mirror, conversion, key, fill, bounds and overlap results.
**Verification**: Test
**Basis**: Windows DirectDraw Blt probe

Unclipped out-of-bounds or inverted rectangles return DDERR_INVALIDRECT for Blt and BltFast and leave the destination intact.

### GFX-DDRAW-1 Lock and clipper state

**Rule**: WRITEONLY Lock and Unlock MUST retain shared busy-state and write-version semantics. Primary Blt MUST refresh a window clipper's geometry after window movement without requiring reattachment. GetClipper MUST return the attached clipper with a new reference, or DDERR_NOCLIPPERATTACHED without writing the output.
**Verification**: Test

### GFX-DDRAW-2 Device identity

**Rule**: COM activation and DirectDraw exports MUST share the device owner. Activated devices MUST require Initialize and describe only the virtual adapter.
**Verification**: Test

### GFX-DDRAW-3 Focus window

**Rule**: SETFOCUSWINDOW MUST retain the device's focus HWND.
**Verification**: Review — no dedicated test asserts the stored focus-window identity.

### GFX-DDRAW-4 Source color keys

**Rule**: GetCaps MUST report only DDCKEYCAPS_SRCBLT in dwCKeyCaps. SetColorKey MUST store a raw point for source Blt and reject range, destination and overlay key values with DDERR_NOCOLORKEYHW. Blt and BltFast MUST compare the selected source pixel under its format mask and follow the measured RGB555 storage-bit behavior.
**Verification**: Test
**Basis**: Windows DirectDraw Blt probe

Failed SetColorKey calls retain the previous key. A destination-keyed Blt returns E_INVALIDARG and leaves the destination intact.

### GFX-DDRAW-5 Vertical blank

**Rule**: The virtual adapter MUST complete WaitForVerticalBlank without waiting for host scanout. Event requests MUST return DDERR_UNSUPPORTED.
**Verification**: Review — the return depends only on the event flag.
**Basis**: Wine 11 DirectDraw

### GFX-DDRAW-6 Exclusive mode and primaries

**Rule**: A primary surface MUST outlive the DirectDraw object that created it. Exclusive fullscreen mode of another object MUST detach that primary, whose IsLost then returns DDERR_SURFACELOST. The new object MUST then set display modes and create its own primary.
**Verification**: Test
**Basis**: Measured on Windows 11

### GFX-DDRAW-7 Clip lists

**Rule**: A clip list MUST limit Blt and color fills to its rectangles and allow a destination that extends past the surface. Clipped Blt MUST round each clipped edge into source space before applying the stretch rule. BltFast to a surface with a clipper MUST return DDERR_BLTFASTCANTCLIP, and window clippers MUST refuse clip lists.
**Verification**: Test
**Basis**: Measured on Windows 11

### GFX-DDRAW-8 GDI surface

**Rule**: FlipToGDISurface MUST flip the primary's chain until its front shows the memory the primary was created with, and return DD_OK when it already does. A DirectDraw object without its own primary MUST get DDERR_NOTFOUND.
**Verification**: Test
**Basis**: Wine 11 DirectDraw

### GFX-DDRAW-9 Scan-line queries

**Rule**: GetScanLine MUST validate device state and writable output pointers on legacy and modern vtables. The virtual 60 Hz adapter MUST use display height and machine time that progresses during virtual-time polling. Its scan MUST include one blanking row, returning DDERR_VERTICALBLANKINPROGRESS without writing output.
**Verification**: Test
**Basis**: Microsoft `IDirectDraw7::GetScanLine`; the virtual scan model follows the existing raster-status model.

### GFX-DDRAW-10 Window-backed primary copies

**Rule**: Windowed primary copies without a clipper MUST translate screen coordinates using their owning device's current window content origin. Movement, including ancestor movement for child windows, MUST refresh the screen origin without another SetCooperativeLevel call. Offscreen destinations and exclusive-mode primaries MUST retain surface-local coordinates.
**Verification**: Test
**Basis**: DirectDraw primary screen coordinates mapped onto the virtual adapter's window-backed surface.

### GFX-DDRAW-11 Unspecified cooperative window

**Rule**: Each windowed primary copy with no cooperative window or clipper MUST resolve geometry from the current presented game window. Successful copies MUST submit their frames to that resolved window. Clearing a clipper window MUST NOT resolve a fallback window or resize the primary.
**Verification**: Test
**Basis**: Microsoft `IDirectDraw7::SetCooperativeLevel` permits a null window in normal mode.

### GFX-DDRAW-12 Device timing, memory and status queries

**Rule**: `GetVerticalBlankStatus`, `GetMonitorFrequency` and `GetAvailableVidMem` MUST validate the device and output pointers and agree with the virtual scan and video-memory caps. `Compact`, `TestCooperativeLevel` and `RestoreAllSurfaces` MUST reflect exclusive-mode ownership and restore lost surfaces owned by the device. `GetCaps` MUST report `DDCAPS_READSCANLINE`.
**Verification**: Test
**Basis**: Measured on Windows 11 DirectDraw 7.

### GFX-DDRAW-13 Clipper, DC and surface metadata queries

**Rule**: `DirectDrawCreateClipper` and `DirectDrawEnumerateExA`/`W` MUST construct clippers and enumerate the virtual display. `IDirectDraw7::{GetGDISurface, GetSurfaceFromDC}`, the exported `GetSurfaceFromDC` and `IDirectDrawClipper::{GetClipList, IsClipListChanged}` MUST query live surfaces, leased DCs and clip regions. `IDirectDrawSurface7::{GetDDInterface, PageLock, PageUnlock, GetUniquenessValue, ChangeUniquenessValue, GetCaps}` MUST maintain surface links and counters.
**Verification**: Test
**Basis**: Measured on Windows 11 DirectDraw 7.

### GFX-DDRAW-14 Surface storage

**Rule**: `CreateSurface` MUST map more guest storage when no free block of the surface store holds the surface. It MUST return `E_OUTOFMEMORY` only when no mapping is possible. Released storage MUST be reused before the store maps more.
**Verification**: Test
**Basis**: Windows places system-memory surfaces in the process address space without a fixed pool.

### GFX-DDRAW-15 Surface descriptors

**Rule**: `CreateSurface` MUST check a descriptor's capabilities, counts, size and format in the order Windows does and fail with the same error. Missing caps, size and format MUST come from the display mode, and memory placement MUST be reported as on a hardware adapter. `GetSurfaceDesc`, `GetCaps` and `GetPixelFormat` MUST report the completed descriptor.
**Verification**: Test
**Basis**: Wine ddraw `ddraw1`–`ddraw7` and `dsurface` tests, which pass on Windows.

### GFX-DDRAW-16 Attached surfaces

**Rule**: Complex surfaces MUST build Windows's flip rings and halving mipmap chains, owned by the root and found by capability. `Flip` MUST rotate memory along the ring or swap with a reachable target. Attaching, detaching, enumeration and guest-memory surfaces, including `SetSurfaceDesc`, MUST follow Windows's checks and references.
**Verification**: Test
**Basis**: Wine ddraw `ddraw1`–`ddraw7` tests, which pass on Windows.

### GFX-DDRAW-17 Surface private data

**Rule**: `IDirectDrawSurface7::{SetPrivateData, GetPrivateData, FreePrivateData}` MUST store copied bytes or `DDSPD_IUNKNOWNPOINTER` interfaces per surface and GUID. `GetPrivateData` MUST return `DDERR_MOREDATA` with the required size when the buffer is too small, and `DDERR_EXPIRED` after `DDSPD_VOLATILE` data expires. Stored COM interfaces MUST receive `AddRef` on storage and retrieval and `Release` on replacement, freeing, and surface destruction.
**Verification**: Test
**Basis**: Microsoft `IDirectDrawSurface7::{SetPrivateData, GetPrivateData, FreePrivateData}`.

### GFX-DDRAW-18 Surface duplication, enumeration and managed texture state

**Rule**: `IDirectDraw7::DuplicateSurface` MUST create a distinct surface sharing the source's memory and reject primary, 3D, overlay and complex surfaces with `DDERR_CANTDUPLICATE`. `IDirectDraw7::EnumSurfaces` MUST validate flags and descriptors, enumerate matching existing surfaces with new references, and support `DDENUMSURFACES_CANBECREATED`. `IDirectDrawSurface7::{SetPriority, GetPriority, SetLOD, GetLOD}` MUST retain priority and mipmap-clamped LOD on managed root textures and return `DDERR_INVALIDOBJECT` otherwise.
**Verification**: Test
**Basis**: Microsoft DirectDraw 7 `DuplicateSurface`, `EnumSurfaces`, `SetPriority` and `SetLOD`.

## DirectDraw 3D

### GFX-D3D7-1 Interface identity and reachability

**Rule**: DirectDrawCreate MUST supply three distinct Direct3D 1–3 faces and DirectDrawCreateEx MUST supply Direct3D7, sharing the owning DirectDraw count. Surface-owned textures and Device1 faces MUST share the surface count, and created devices and child objects MUST follow their measured face and attachment ownership rules. The production DirectDraw registry MUST refuse the Direct3D IIDs until the complete front is installed.
**Verification**: Test
**Basis**: Windows Direct3D legacy and Direct3D7 semantics probes

### GFX-D3D7-2 Device classes

**Rule**: Device7 MUST enumerate RGB, HAL and T&L HAL in that order, and legacy Direct3D MUST enumerate RGB then HAL. The RGB device MUST retain its texture limit, point rounding, terminal line pixel and combiner decisions while sharing HAL rasterization. An unsupported RGB texture cascade MUST return D3DERR_UNSUPPORTEDCOLORARG from ValidateDevice and report one pass.
Legacy EnumDevices MUST return the descriptor layout for its interface version. GetCaps MUST report the runtime descriptor size while writing only to the caller's declared extent.
**Verification**: Test
**Basis**: Windows Direct3D7 semantics and pixel probes

### GFX-D3D7-3 Fixed-function state

**Rule**: Device7 MUST preserve raw render-state values and use the measured selector acceptance rules for its device class. State blocks MUST capture and apply only their member slots. Legacy faces MUST translate vertex types, handles and viewport-owned lights into the shared registers.
RGB MUST apply line stipple in least-significant-bit order and respect LASTPIXEL. HAL and T&L HAL MUST retain the line pattern value without stippling.
Legacy viewport transforms MUST preserve the caller's screen XYZ fields for clipped vertices. Unclipped calls MUST preserve the caller's clip flags and homogeneous output.
Execute buffers MUST provide a stable guest address, reject execution while locked, and process state, vertices, branches and primitives in instruction order. SPAN MUST leave pixels unchanged. Execute MUST report the device's clip status and extent after successful playback.
**Verification**: Test
**Basis**: Windows Direct3D legacy and Direct3D7 semantics probes

### GFX-D3D7-4 Texture color keys

**Rule**: Enabled color keying MUST discard a fragment when a contributing filter tap matches the raw source key. HAL MUST compare the bits in the texture's format masks. RGB MUST compare all stored bits.
**Verification**: Test
**Basis**: Windows Direct3D7 color-key probe

### GFX-D3D7-5 Shared surface access

**Rule**: Device7 MUST admit immutable draw inputs and access shared surface residency for every texture read and render-target write. DirectDraw locks MUST see recorded GPU writes. A recorded write MUST make the CPU copy stale only in the cells it executes.
Flip MUST exchange each chain member's memory together with its GPU copy, so a flipped-in target presents what was drawn into it.
Packed targets MUST use native blendable attachments where available. The BGRA fallback MUST convert to the packed precision at surface access. HAL MUST preserve the `DITHERENABLE` value without changing the packed blend result.
**Verification**: Test

### GFX-D3D7-6 Surface loss and restoration

**Rule**: Exclusive mode changes, deactivation and exit from exclusivity MUST lose video memory while preserving system memory and managed textures. Lost surfaces MUST reject Blt and Flip, and Lock MUST accept only primary, back and depth surfaces. On lost targets, Device7 MUST refuse BeginScene and EndScene and suppress Clear, DrawPrimitive and SetTexture until Restore succeeds in the creation mode.
**Verification**: Test
**Basis**: Windows DirectDraw lost-surface probe

### GFX-D3D7-7 Device limits

**Rule**: HAL and T&L HAL creation MUST reject render targets with any dimension over 2048. The texture extent MUST be capped by the device class limit of 1024 for RGB and 16384 for HAL and T&L HAL.
**Verification**: Test
**Basis**: Windows DirectDraw desktop and Direct3D7 semantics probes

### GFX-D3D7-8 Presentation damage

**Rule**: Device7 MUST keep recorded commands queued across EndScene and DirectDraw queries, then plan them at presentation (GFX-REC-5). Flip MUST publish only the cells changed since the previous presentation. Frames with unknown damage MUST execute whole and publish the whole surface.
**Verification**: Test

A Flip of a chain with a recorded target presents. So does a Blt or BltFast of a recorded target to a nonflipping primary. Other DirectDraw calls execute the recording as a surface access.
Draw identities change with every CPU write to sampled textures and their mip levels. A frame repeating the previous one skips execution once every chain image holds it. A Flip then also skips the exchange and publication.
Damage is unknown when a Flip frame does not begin by overwriting its whole target, or writes another chain member. It is also unknown after a CPU write to a surface with damage history or to a chain member.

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

## GPU render passes

### GFX-PASS-1 Deferred full clears

**Rule**: Full-target color clears MUST become load-action clears in the next compatible draw pass. Partial and padded-target clears MUST preserve bounded drawing semantics.
Full-target clips MUST preserve full-clear load actions for equal-sized attachments. Each cleared color attachment MUST use its own alpha mode.
Pending clears MUST resolve before target changes, copies, readbacks, uploads, dispatches, presentation, frame completion, or external queue submissions.
Retained resources MUST keep pending clears valid after callers release their target handles.
**Verification**: Test

### GFX-PASS-2 Optional depth and stencil

**Rule**: Draw passes MUST omit unused depth/stencil attachments unless clearing them or retaining an already attached depth/stencil image. When no depth attachment is bound, Metal fragment pipelines MUST omit fragment-depth output while retaining other outputs.
Fragment-depth outputs MUST retain bound depth attachments.
A draw requiring depth/stencil MUST reopen a color-only pass without adding a submission. Attached contents MUST retain Store actions across frames. Discarded real depth allocations expire after 120 unused frames, including frames without an attachment.
The executor MUST report passes, color loads, depth loads, and clears merged into draw passes.
**Verification**: Test

Consecutive programmable draws may share a pass when the attachment views, area, load and store actions, and backend setup are compatible. Each draw retains its own bindings and raster state. Queries, predication, storage writes, image aliases and packed Vulkan storage windows require separate passes.

### GFX-PASS-3 Deferred depth and stencil clears

**Rule**: Depth and stencil clears MUST wait on their depth image until a pass attaches it. Whole-image clears MUST become that pass's load actions; partial clears MUST execute as bounded draws before the first draw that tests or writes depth or stencil.
A clear that cannot absorb a waiting one MUST execute the waiting one first. Deferring a clear MUST end a pass that already attaches the image. Depth images MUST NOT be observable except through attachment.
Queued clear regions MUST retain their admission-time clip; subsequent drawing clips MUST NOT narrow them when they are materialized.
Clipped clears MUST retain depth/stencil deferral independently of their color writes. Repeated equal clears inside a pending region MUST NOT materialize an otherwise unused attachment.
**Verification**: Test

## D3D9 frame recording

### GFX-REC-1 Ordered recording and flush boundaries

**Rule**: D3D9 MUST validate new recorded commands synchronously and flush before Present, readback, GPU waits, Reset, release, or recording limits. Busy continuations MUST resume the unexecuted suffix without replaying successful commands. Execution-time device failure MUST persist until Reset and be reported by Present or TestCooperativeLevel.
**Verification**: Test

Recorded programmable draws capture guest streams and neutral geometry once, before the guest can mutate or release their sources. Immutable vertices and register snapshots are shared with bounds and sampling analysis. Backend byte packing and point expansion occur only when surviving commands execute. Shader selection and sampler slots can be reused independently of stream layout. The layout fixes the attributes and minimum bytes per stream. Each draw still checks current locks, strides and instance rates. Raster conversion and its fixed parameters may be shared across changes to vertex data, shader registers and image contents. Reuse MUST match the effective fixed state, primitive topology, vertex variant, target extent, depth and stencil availability and depth bias scale. Fixed texture levels, residency LOD and active stages MUST also match. Binding dependencies are cached until binding changes or resource destruction. Content writes resolve a slot once and index its current/base versions directly; retired slots can be reused. An indexed draw can reuse immutable, rebased indices when the guest index bytes and format match. Each draw MUST validate the current guest range, index bounds and signed base vertex. Index streams with no reuse over two sampled frames rest for 1, 2, 4… up to 64 frames. The vertex stream still starts at the adjusted minimum index. Offscreen unlocks may group changed tiles into at most 16 disjoint upload rectangles. Each rectangle MUST stay within the lock.

Flush limits are 4096 commands or 64 MiB of upload and vertex data. Readback boundaries include GetRenderTargetData, GetFrontBufferData, GPU LockRect and GetDC; GetFrontBufferData captures the presented front surface or rejects invalid destinations.

### GFX-REC-2 Complete content identities and repeated frames

**Rule**: Content identities MUST include every output-affecting command input, exact float bits, and sampled subresource versions. Elision MUST require unchanged predicted contents for every written resource, unchanged presentation parameters, and no intervening presentation from another front. Elided frames MUST preserve guest completion counters, return values, and pacing while issuing no GPU commands or publications.
**Verification**: Test

Full clears and full copies replace previous dependencies; partial clears, partial copies and draws retain them. Whole-image upload snapshots are identified by their texels and replace previous pixel dependencies. Partial uploads receive fresh identities and preserve earlier writes. A partial flush or a private presentation without the shared output prevents elision of that frame. DISCARD presentation may rotate independently reconstructible targets; destination-dependent frames preserve writable contents using an immutable GPU snapshot.
Clear identities MUST include only the selected value and extent of each written color, depth or stencil component. Draws MUST read only the enabled depth/stencil tests.
Draws can share ordered whole-subresource reads, versions and producer links until a source is written or forgotten. Replaying a saved draw reconstructs links to the current frame.
Draws MUST track texture dependencies only for samplers read by the active shader pair or fixed stages. POSITIONT bypasses vertex shader reads. Changing an unused texture binding MUST preserve draw reuse.
Unchanged setters MUST preserve their state category generations and keys. State changes MUST advance the affected generations and maintain history-independent category identities. Fixed-state categories retain shared immutable maps and complete content keys. Identical map insertions preserve that category's key; arbitrary mutable access invalidates it.
Fixed-state category reads MUST use dense SDK selector tables, and state-block membership and copying MUST use bounded slot bitmaps without per-member heap allocation.
Fixed draws MUST retain their raw vertex streams and index order. Vertex buffer draws MUST see guest-writable stream contents when they are admitted.

### GFX-REC-3 Asynchronous pixel verification

**Rule**: `ADV_VERIFY_FRAMES=1` MUST execute full frames and asynchronously compare unchanged pixels with the previous readback. Mismatches MUST warn and increment Diagnostics. Diagnostics MUST expose command counts, flush reasons, eliminated frames, verification mismatches, full/clipped executions, and accumulated redraw fractions.
**Verification**: Test

Diagnostics count successful submissions and input vertices, including instances, repeated scissors and early flushes; Busy attempts add nothing. Per-present backbuffer areas distinguish changed cells, executed cells and executed cells outside the change. A captured frame reports these areas and submission counts per allocation, generation and attachment aspect. Whole-chain counts distinguish external reads of intermediate retained versions from late demand.

D3D11 verification reads back the full presentation image on the GPU owner and compares completed frames in submission order. Verification readbacks complete independently of the guest call.

On-demand counters MUST report logical commands, physical draws with and without coalescing, and admissions by recording path per completed frame.

### GFX-REC-4 Conservative damage and bounds

**Rule**: Each target subresource MUST accumulate recording-time differences, including sampled content and retained destination dependencies. Changed, added, or removed entries MUST damage both old and new bounds. Damage MUST be a cell region (DEV-FRAME-5) without promoting bounded damage to the whole target based on coverage alone.
**Verification**: Test

At most 64 vertices supply bounds, or 256 for an image with a tracked readback destination. Placement accumulates screen bounds as each batch finishes. Fixed draws read XYZRHW positions or apply world, view and projection to the position alone. Programmable draws run only the statements their position and point size depend on, in the vertex shader interpreter with float inputs. Programs without branches run 16 vertices at a time, with the scalar interpreter's results; they may address constants relatively, but no other registers. Each batch allocates slots only for referenced registers. Placement reads each selected attribute across the batch and resolves each output field once. Perspective division and viewport mapping precede one-pixel raster margins, point-size expansion, and viewport/guest-scissor intersection. Nonpositive w, nonfinite values, excessive vertices, unsupported inputs or instructions use full-target bounds. Clears, copies and uploads use their destination rectangles. Clear MUST intersect each requested rectangle with the viewport and enabled scissor, preserving pixels between rectangles. An empty intersection writes nothing. Across a suspension, all rectangles MUST retain the original color and depth-stencil bindings. Size/format changes and Reset invalidate history. Reads of targets written in the frame, including targets uploaded after an earlier read, extend their producers' execution instead (GFX-REC-5).
An unmatched full write in an independent generation makes the remaining damage whole. For a predicted readback without a tracked destination, later unscissored draws writing only that target may omit vertex placement. Their complete keys and dependencies remain recorded. An identical draw can refine a conservative full bound on the next frame without creating damage. A bound that skipped placement MUST NOT be retained for replay.
Clears and copies MUST compare their written region independently of its old destination values, including partial clears of padded depth/stencil attachments. Draws bounded inside an earlier clear, copy, or upload in the same generation also compare independently of pre-frame destination values. Proven reads of regions overwritten in both generations, or of a settled target before its first write, propagate those differences. Attachment histories MUST use their own extent; execution clips MUST remain inside the logical color view. Depth and stencil changes MUST contribute to required execution and tested draws without directly enlarging published color damage. A proven attachment read MUST propagate the changes of the version it reads at the same pixel coordinates.
Sampled writes with unchanged command inputs MAY realign past removed writes and compare their source changes, while retaining the removed writes' bounds.

Intermediate color damage MUST propagate through proven axis-aligned copies and texture sampling, including scale, reversal and filter footprints; histories MUST resolve each read against the writes preceding it and accumulate allocation age separately. Local sampling proofs require constant positive homogeneous w and bound the error from axis-aligned interpolation at every vertex. Sampling uses the base level without mip filtering. Mirror addressing is proven within the base period. Fragment coordinates MUST be affine in one direct varying component, through register moves and additions or multiplications by defined or draw constants; mappings may overshoot the source by one texel. Repeat addressing includes the adjacent periods. Fixed-function writes without an alpha test do not depend on sampled color for depth or stencil. Dependent or projected reads, derivatives, control flow, centroid inputs and unsupported geometry MUST retain full consuming-draw bounds.

### GFX-REC-5 Clipped execution and buffer age

**Rule**: Present MUST replay the recording once in record order, running each write once per disjoint scissor of its own plan. Reads MUST bind the version they met when recorded, and every executed pixel MUST read inputs holding those versions there. Clip state MUST clear after execution, including Busy and failure paths.
**Verification**: Test

Each allocation carries the cells where it differs from its content's current version. Every change marks them in all allocations of that content, and executing an allocation clears its own. An allocation that never held the content, or is stale everywhere, redraws fully. A content's last proven overwrite starts its final chain, which ends the frame settled. Its writes share one scissor set covering the stale cells, cells later writes read from earlier chain versions, and cells earlier versions wrote in place. Earlier versions are transient and execute only the cells their readers need. Reads of the final version need nothing, since the allocation holds it outside the chain's scissors. Writes putting several final chains in one command share their scissors. The plan walks the writes backward once, cutting each write's scissors before asking its inputs. Changes are computed per generation and matched to the previous frame's generation by their first write. A generation appending to a known retained version changes at most where its writes drew. An external read of an intermediate final-chain version executes that storage's chain whole. A late demand on writes the pass already cut executes that chain whole and replans, at most once per chain. Scissors are at most eight disjoint rectangles covering the needed cells; more coarsen the cells, and inputs follow the coarsened scissors. Group execution scissors align outward to `lcm(CELL, granularity)` clamped to the target extent, where `granularity` is the GPU's render-area granularity. Proven reads use the inverse sampling mapping; clamped edges reach every coordinate beyond them, and wrapped reads include both edges. A busy write resumes after the scissors it finished. Nonrotating targets are current after every frame. Clears, including depth and stencil, and copies respect the clip; uploads run without scissors once their written cells are covered by the chain. Early flushes that only execute (readback, waits, the command limit) keep damage history and run their writes whole. The chains those writes belong to execute whole that frame; lock, DC, Reset and Release flushes invalidate the history. A render-target readback executes only the writes the observed version depends on, and those keeping their order with them. Those are reads before their writes and earlier writes of what they write. A clear runs only the aspects needed; the other writes stay recorded, in order, for presentation. After the same sequence of first readback targets repeats twice, the next target's dependencies MAY execute early once its recorded prefix differs. Streaming handoffs count separately from guest readback barriers. Changed draws stream to the graphics worker in batches even if this frame extends past the predicted readback or unrelated work has already executed. A readback still records its position when the last batch emptied the queue. Encoder handoffs preserve the open pass and do not submit it. At a target switch or halfway to the predicted readback, recording may submit early, and may submit once more halfway through a multi-batch tail. After a readback commits the frame, changed offscreen uploads can enter the same queues as soon as their immutable rows are captured. A readback skips the flush when its version repeats the previous frame's final version write for write. None of those writes may have executed yet, and the slot then already holds the version. DISCARD rotation requires an initial full overwrite so replay reconstructs stale slots exactly. Accumulating frames restore the last logical backbuffer when necessary and keep the snapshot path. Early reads restore that baseline too. Diagnostic verification executes full frames while still computing damage and reading the actual presented allocation. No presentation cadence or audio behavior changes.
Immutable snapshot presentation MUST preserve known color damage, just as rotating presentation does. Draws whose conservative bounds do not intersect the required execution region MUST be omitted before backend submission.
Changes to presentation rectangles MUST preserve rendering history while preventing unchanged-frame elision.
COPY MUST preserve front-buffer pixels outside its destination. It MUST reuse overlap with the same source mapping where the retained front and the backbuffer delta are known. New coverage and a changed mapping require copying the affected destination pixels. A new front or a changed publication source requires full published damage.

D3D11 MUST enqueue presentation without waiting for GPU completion. Outside verification, it MUST copy only recorded output damage when the previous publication remains current. A Present without output writes MUST preserve pacing and completion counts without a copy or publication when that publication remains current.
The Wine session publishes DXGI frames through its shared surface store and frame accounting. A present blocked by GPU queue admission resumes on a host wake.

### GFX-REC-6 D3D9 unchanged calls

**Rule**: Binding setters and state-block Capture and Apply that change nothing MUST return D3D_OK before validation, reference transfers or command recording. Calls MUST take their full handler while recording, for invalid objects, and when SetTexture would restore managed residency or flush dirty levels.
**Verification**: Test

| Methods | Unchanged when |
|---|---|
| SetTexture, SetStreamSource, SetIndices, SetVertexShader, SetPixelShader, SetVertexDeclaration, SetFVF | The incoming object identity, and any offset, stride or FVF, equal the bound state. |
| StateBlock Capture, Apply | Every captured value equals the device state. |

Hot setters, getters, scene boundaries and state-block transfers may run as direct bodies over shared device state. Shader and clean texture bindings may use the device's live child identities and shared COM counts (PROC-MACH-8). A transfer acquires every incoming reference before releasing any outgoing reference. Destruction, reference exhaustion and objects without shared counts require the full handler, with the original state intact. State blocks update only changed binding slots and may share a complete constant register file until its next write. The full handler reports the first unavailable rejection of each option. Repeated rejections return directly.

### GFX-REC-7 Shader constant ranges and content hashing

**Rule**: Translation MUST cache external register usage, excluding shader-local definitions. Fingerprints, copies and uploads MUST process only those ranges while preserving exact bits and uniform layout. Recording MUST retain complete xxh3-128 identities, and the executor MUST reserve aligned complete binding windows before writing.
**Verification**: Test

Usage includes implicit matrix rows, int/bool operands and legacy bump parameters. Relative float addressing covers all 256 float registers except local definitions. Constants, vertices and indices use 128-bit content keys. Whole-image upload snapshots hash their texels during capture unless a large texture's sampled probe changed from its previous upload. Partial uploads, changed probes, and fills use admission identities. Insufficient storage wraps before the complete binding window exceeds the buffer. Immutable snapshots retain only used registers, reuse unchanged captures across writes to unused registers and serve CPU damage interpretation directly. Complete constant blocks are materialized only on demand; CPU interpretation agrees with complete constants.

Direct3D 11 constant updates write aligned windows in the upload ring shared
with Direct3D 9. Draws and dispatches retain the selected offset and length
through GPU completion. A binding shorter than the shader's block uses a
zero-padded window in that ring.

Direct3D 11 captures the dynamic index range and the vertex and instance
ranges determined at draw admission in aligned upload ring windows. Read-only
dynamic buffer views with whole-word lengths use the same windows for draws
and dispatches when the shadow is current. Capturing a view leaves pending
native uploads intact. A device reuses a window for the same shadow revision
and byte range until Present.
Recorded commands and submissions hold their own leases through GPU completion.
GPU-resident index buffers and indirect arguments with resource bounds stay on
the GPU. For direct draws, index-only default and immutable buffers up to
64 KiB retain their initial data to bound dynamic vertex captures until the
first write. Expanded indirect draws read arguments at an ordered boundary when one
or both dimensions lack a resource bound and report the readback in diagnostic
builds.

Direct3D 11 dynamic maps preserve untouched bytes in a fixed guest shadow.
A GPU write makes that shadow stale, and the next map refreshes it at an
ordered, counted readback. Maps with a current shadow take constant time.
Sampling uploads a newer dynamic shadow from pooled staging unless its
128-bit key matches the last upload or every byte matches a known fill.
GPU writes invalidate both. Large shadows use a sparse probe to reject
changes before hashing. Motion outside the probe temporarily suspends
full comparisons. Uploads update the same GPU image in draw
order, so earlier draws still read their original contents. Metal and Vulkan
keep native views by description for the lifetime of their texture.
ResolveSubresource requires a default-usage destination.

### GFX-REC-8 Frontend work counters

**Rule**: Diagnostic counter builds MUST report retained bytes and lookups per draw, entries per successful StateBlock Apply, and dead frame/pass eliminations. They MUST report publication damage, queue submissions, upload and readback bytes, and constant-time maps for front-end comparisons. Ordinary builds MUST compile out work instrumentation.
**Verification**: Test

The diagnostic Cargo feature is `adv-dx/d3d9-counters`. Retained payloads are counted per command, including shared snapshots; cumulative recorded bytes do not measure resident memory or memory traffic. Recording limits continue to use the logical upload size. The D3D11 report
also counts shadow bytes copied into the ring, captures reused, and buffer, image
view, and device-memory creations on the shared GPU device since D3D11 attachment.
On Vulkan it counts newly allocated descriptor sets, descriptor update calls
and descriptor push calls. Metal counts memory backing owned buffers, textures
and presentable surfaces. Vulkan counts new allocator blocks and imported
device memory.

### GFX-REC-9 Dead target writes

**Rule**: Only operations whose every output is fully overwritten before any read MAY be eliminated, and a clear MUST drop exactly the components so overwritten. Partial flushes, uploads, partial overwrites, and preserved attachment aspects MUST retain their dependencies. Verification mode MUST execute the complete reference command stream.
**Verification**: Test

A pass is a contiguous group of writes to one target allocation. Backward
liveness tracks logical resource levels and attachment aspects. Dead frames use
GFX-REC-2; these and dead writes are the only whole-frame/operation omissions.
Damage clipping remains a conservative region optimization under GFX-REC-4/5.

### GFX-REC-10 Detached render-target readback

**Rule**: GetRenderTargetData into a plain system-memory surface MUST queue its copy in submission order and return before completion. LockRect, GetDC, surface export and another readback into that surface MUST wait for the copy first. Texture-level destinations and a busy readback lane MUST keep the blocking path.
Blocking readbacks MUST preserve the source pixels before another guest context can write them.
**Verification**: Test

Readbacks into an unchanged destination baseline MUST transfer only the source damage since that baseline. Unknown damage MUST transfer the whole target. After a complete color clear to the same background as the destination baseline, damage MUST cover both the previous and new writes over that background. Partial clears accumulate with other writes. A different or unknown background requires a whole transfer on a changed version. Reused readback buffers need only invalidate the completed prefix, rounded to cache atoms. For native BGRA, the owner may publish directly from completed staging and MUST retain the mapping until the last checked guest write. The owner can borrow ordinary writable destination bytes once for all packed regions. Shared or watched destinations retain individual backend writes. When conversion is required, GPU completion wakes the owner to dispatch conversion. The background worker MUST copy and convert mapped staging pixels before the owner publishes them to guest memory. It MUST NOT wait for the GPU copy. Execution reports MUST include GPU readback bytes and bytes per completed frame.

### GFX-REC-11 Versioned frame recording

**Rule**: State writes MUST maintain history-independent 128-bit identities, preserving state-block membership and exact values. Eligible unchanged draws MUST reuse previous-frame identities and preparation, checking guest-writable bytes and realigning after insertions or removals. Reuse MUST preserve commands, conservative damage, and pixels, and unavailable histories and flush boundaries MUST retain full preparation.
**Verification**: Test

Steady draws MUST reuse state, command and output-version identities without rehashing draw keys. DrawPrimitiveUP and DrawIndexedPrimitiveUP MUST compare the referenced bytes before reusing their immutable capture. A target whose retained entries are dropped unused, at frame end or by a flush, rests. The first such frame rests for none, later ones for 1, 2, 4… up to 64 frames, while its draws record directly. It then retains entries for one frame and attempts again. Any reuse ends the rest.

Eligible direct fixed-layout captures MUST copy and hash stream bytes and gather bounds and sampling inputs in one visit per vertex. Warmed frame storage MUST admit these draws without allocations.

### GFX-REC-13 Coalesced draw execution

**Rule**: Adjacent commands in the execution plan with equal pipeline state, target and read versions MUST share a GPU draw when none reads an earlier write. Recording, versions and damage MUST stay per command.
**Verification**: Test

Runs require equal effective scissors and fit within the existing neutral draw limits. Inclusive line endpoints keep their ordered submissions. A run of one retains its original topology and indices.

### GFX-PACE-1 Vsync-locked refresh boundaries

**Rule**: Host-paced Present boundaries MUST fall on host vsyncs without repaying missed frames, and guest-timed Presents MUST skip the refresh wait. At display rates within 1% of a whole multiple of the guest rate, on-time boundaries MUST be exactly that many vsyncs apart. Other rates MUST snap the guest's rational cadence to the nearest vsync after now.
**Verification**: Test

A Present is guest-timed when its thread armed a one-shot WinMM event since
the previous Present and its latest message wait in that interval waited for
either that event or mouse button messages. The compositor still presents on its
own refresh cycle. A surface supplying the compositor's base image uses visible
refresh pacing even when its device window is hidden. As a driver queues
frames, a D3D9 Present waits only for the boundary its previous frame took:
the first one in a display slot returns at once, and so does a late one, whose
wait for the next vsync would only delay the frame after it.
`D3DPRESENT_INTERVAL_IMMEDIATE` follows the same slots while a host frame clock
is attached and no input is held, which throttles uncapped render loops without
double-pacing self-timed 60 Hz games or headless runs.

`WaitForVBlank` waits for the next refresh. Ex `DONOTWAIT` returns
`D3DERR_WASSTILLDRAWING` when a previous boundary or the frame budget
prevents admission. A busy submission MUST preserve pending commands without
advancing the refresh boundary or replaying completed work. The latency setting accepts 1–30 within the shared
queue limit, with zero restoring the default of three.

### GFX-SWAP-1 Implicit swap chain

**Rule**: `GetSwapChain(0)` MUST return one stable, AddRef'd `IDirect3DSwapChain9` identity retained internally until device destruction. Its presentation, backbuffer, display mode and front-buffer capture methods MUST use the device's existing behavior, including pacing and damage. Higher indices MUST return `D3DERR_INVALIDCALL`, and additional swap chains MUST return `D3DERR_NOTAVAILABLE`.
**Verification**: Test

`QueryInterface` supports `IUnknown` and `IDirect3DSwapChain9`. On Ex devices
the same object supports `IDirect3DSwapChain9Ex` and counts successful
presentations through both interfaces. Fullscreen `DONOTFLIP` waits without
publishing or incrementing the count. Public references
retain the device; `GetDevice` adds a device reference. `GetPresentParameters`
returns the normalized device parameters, including after Reset. `CreateDevice`
and `Reset` accept and preserve the advisory `D3DPRESENTFLAG_VIDEO` bit.
Both `GetRasterStatus` methods use the host display phase, or machine-clock
refresh phase, with one modeled blanking line after the visible rows; sustained
busy-wait polling yields in bounded timed steps up to the vertical blank
boundary and delivers `InVBlank` on wakeup so narrow blanking windows are not
missed. Nonzero Present flags are unsupported.
After Present, both GetFrontBufferData methods MUST capture the last successfully submitted image for DISCARD, FLIP and COPY. Later writes stay invisible until submission. The destination MUST be an unlocked A8R8G8B8 system-memory surface matching the submitted extent.
Windowed presentation accepts source and destination rectangles independently of swap effect. Clipping a stretched presentation MUST retain the original sampling coordinates. Partial updates MUST preserve pixels outside the visible destination from the last successful submission, including after a full-frame Present or a failed update.

### GFX-QUERY-1 Nonblocking queries

**Rule**: `CreateQuery` MUST support EVENT, OCCLUSION, TIMESTAMP, TIMESTAMPFREQ and TIMESTAMPDISJOINT, including support probes with a null output pointer. `GetData` MUST return `S_FALSE` until issued recording work is submitted, with `D3DGETDATA_FLUSH` attempting submission without blocking the guest thread. Other query types MUST return `D3DERR_NOTAVAILABLE`.
**Verification**: Test
**Basis**: Microsoft Direct3D 9 [queries](https://learn.microsoft.com/en-us/windows/win32/direct3d9/queries).

| Query | Issue flags | Result |
|---|---|---|
| EVENT | END | BOOL TRUE after submission of all work recorded through Issue, including work deferred by selective readbacks. |
| OCCLUSION | BEGIN, END | DWORD sum of render-target pixel areas for accepted draws inside the bracket, rather than depth-tested fragment counts. Clears and copies do not contribute. |
| TIMESTAMP | END | UINT64 host monotonic nanoseconds, sampled at Issue. |
| TIMESTAMPFREQ | END | UINT64 frequency of 1,000,000,000 Hz. |
| TIMESTAMPDISJOINT | BEGIN, END | BOOL FALSE. |

Queries expose their type, data size and AddRef'd owning device through COM.
Repeated BEGIN restarts the bracket; GetData during a bracket returns S_FALSE.
Zero-size GetData polls status without copying data. Nonzero sizes match the
query's data size, and only zero or D3DGETDATA_FLUSH is accepted for GetData flags.
New queries are signaled with an unspecified initial answer. Completed queries
retain their answer until reissued; later recorded work does not delay them.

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

**Rule**: The Direct3D 9 front MUST refuse Shader Model 4+, geometry and tessellation shaders, N-patches, and shader ProcessVertices. It MUST NOT advertise cube textures, volume textures, additional swap chains, slots beyond the second render target, or software-VP large constants.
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
For compact shaders outside the bindless heap, Vulkan numbers descriptors consecutively after packing. Both stages, descriptor writes and dynamic offsets use the same pipeline-wide order. For compact shaders on the Vulkan heap, a runtime array length query uses the bound slice's element count, including when several slices share a descriptor. Storage atomics and component pointers into writable storage vectors select classic descriptor sets for the pipeline. Whole-vector stores remain eligible for heap binding. Vulkan loads storage structures and arrays member by member, and a vector lane through its whole vector, so every load remains eligible. Constant vector lanes become scalar constants, and clip distances are written in a built-in block. Adreno's compiler requires these forms.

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
| Mipmap generation | Caps2 advertises automatic mipmap generation. The default filter is LINEAR and both POINT and LINEAR round-trip. CreateTexture accepts AUTOGENMIPMAP for sampled textures in the default and managed pools with zero or one level, and builds a full chain. Formats that do not store BGRA8 texels keep one level, and CheckDeviceFormat reports them as `D3DOK_NOAUTOGEN`. Updating level zero derives the sublevels. GenerateMipSubLevels regenerates AUTOGENMIPMAP chains from level zero; other textures and single-level chains are unchanged. |
| Device queries | One implicit swap chain. ValidateDevice checks the same active texture operations and arguments as drawing. It reports one pass or rejects an unsupported active argument. |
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

**Rule**: Each primitive MUST use the viewport, scissor and attachment slice selected by the leading geometry shader output vertex. For a Texture3D render-target view, attachment indices MUST be relative to the view’s first W slice at its mip. A render-target clear MUST cover every W slice in the view.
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

Plain surfaces with native texels stage dirty regions in packed rows. An outstanding upload MUST NOT require a copy of the entire CPU baseline to update a smaller region. Pending uploads MUST retain immutable pixels through GPU completion. Whole tiles may share immutable rows from up to 16 retained uploads per surface for the next CPU comparison. A partial tile update MUST preserve the baseline outside the lock. Retained staging capacity for these comparisons MUST stay within twice the total size of the covered tiles, counting edge tiles at full size.

R5G6B5 render targets MUST retain 5/6/5 precision for GPU sampling and CPU readback. Clear and ColorFill MUST truncate the same channel bits. Capability checks and creation require backing that supports rendering, blending and filtered sampling.

### GFX-STATE-1 Neutral fixed state

**Rule**: Defaults, setters, and queries MUST agree for DITHERENABLE, COLORVERTEX, WRAP0–WRAP7, and AMBIENT. Enabling dithering or texture-coordinate wrapping MUST fail explicitly. AMBIENT MUST accept and preserve every DWORD value.
**Verification**: Test

Withdrawn: GFX-CACHE-6, GFX-NUM-2, GFX-NUM-3, GFX-NUM-4, GFX-NUM-5, GFX-REC-12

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
