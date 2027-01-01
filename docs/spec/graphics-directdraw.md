# DirectDraw and Direct3D 7

ID prefix: GFX-BLT
ID prefix: GFX-DDRAW
ID prefix: GFX-D3D7

This spec covers the DirectDraw API front end and the Direct3D 7 interfaces behind it. [graphics.md](graphics.md) covers the rest of the graphics stack, and [README.md](README.md) explains the format.

## DirectDraw

### GFX-DDRAW-19 DirectDraw creation parameters

**Rule**: `DirectDrawCreate` and `DirectDrawCreateEx` MUST accept selector values 0, 1 and 2 without dereferencing them. A null selector and an all-zero GUID MUST select the virtual adapter.
An unknown nonzero GUID MUST return `DDERR_INVALIDDIRECTDRAWGUID` and clear a non-null output pointer. A non-null outer MUST return `CLASS_E_NOAGGREGATION` before any other check, without changing the output pointer. A null output pointer MUST otherwise return `E_INVALIDARG`.
`DirectDrawCreateEx` MUST return `E_INVALIDARG` for an IID other than `IID_IDirectDraw7`, without changing the output pointer.

**Verification**: Test
**Basis**: Measured DirectDraw creation behavior on Windows 11.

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

While a DC is leased, another `GetDC` MUST return `DDERR_DCALREADYCREATED` and `Lock` MUST return `DDERR_SURFACEBUSY`.
`ReleaseDC` MUST reject a handle from another surface with `DDERR_INVALIDPARAMS`. Destroying the last owner MUST discard any outstanding DC.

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
