# Graphics frames

ID prefix: GFX-PASS
ID prefix: GFX-REC
ID prefix: GFX-PACE
ID prefix: GFX-SWAP
ID prefix: GFX-QUERY

This spec covers GPU render passes, Direct3D 9 and 11 frame recording, frame pacing, swap chains and queries. [graphics.md](graphics.md) covers the rest of the graphics stack, and [README.md](README.md) explains the format.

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

**Rule**: D3D9 MUST validate new recorded commands synchronously and flush before Present, GPU readback, GPU waits, Reset, release, or recording limits. Busy continuations MUST resume the unexecuted suffix without replaying successful commands. Execution-time device failure MUST persist until Reset and be reported by Present or TestCooperativeLevel.
**Verification**: Test

Recorded programmable draws capture guest streams and neutral geometry once, before the guest can mutate or release their sources. Immutable vertices and register snapshots are shared with bounds and sampling analysis. Backend byte packing and point expansion occur only when surviving commands execute. Shader selection and sampler slots can be reused independently of stream layout. The layout fixes the attributes and minimum bytes per stream. Each draw still checks current locks, strides and instance rates. Raster conversion and its fixed parameters may be shared across changes to vertex data, shader registers and image contents. Reuse MUST match the effective fixed state, primitive topology, vertex variant, target extent, depth and stencil availability and depth bias scale. Fixed texture levels, residency LOD and active stages MUST also match. Binding dependencies are cached until binding changes or resource destruction. Content writes resolve a slot once and index its current/base versions directly; retired slots can be reused. An indexed draw can reuse immutable, rebased indices when the guest index bytes and format match. Each draw MUST validate the current guest range, index bounds and signed base vertex. Index streams with no reuse over two sampled frames rest for 1, 2, 4… up to 64 frames. The vertex stream still starts at the adjusted minimum index. Offscreen unlocks may group changed tiles into at most 16 disjoint upload rectangles. Each rectangle MUST stay within the lock.

Flush limits are 4096 commands or 64 MiB of upload and vertex data. GPU readback boundaries include GetRenderTargetData (except a direct copy from an immutable upload under GFX-REC-10), GetFrontBufferData, GPU LockRect and GetDC; GetFrontBufferData captures the presented front surface or rejects invalid destinations.

### GFX-REC-2 Complete content identities and repeated frames

**Rule**: Content identities MUST include every output-affecting command input, exact float bits, and sampled subresource versions. Elision MUST require unchanged predicted contents for every written resource, unchanged presentation parameters, and no intervening presentation from another front. Elided frames MUST preserve guest completion counters, return values and GFX-PACE-1 pacing while issuing no GPU commands or publications.
**Verification**: Test

Full clears and full copies replace previous dependencies; partial clears, partial copies and draws retain them. Whole-image upload snapshots are identified by their texels and replace previous pixel dependencies. Partial uploads receive fresh identities and preserve earlier writes. A partial flush or a private presentation without the shared output prevents elision of that frame. DISCARD presentation may rotate independently reconstructible targets; destination-dependent frames preserve writable contents using an immutable GPU snapshot.
Deferred native presentation MUST check that the same window and front still own the base. A publication by another front or process MUST invalidate the retained output. Guest presentation serials are local to a process.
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

Each allocation carries the cells where it differs from its content's current version. Every change marks them in all allocations of that content, and executing an allocation clears its own. An allocation that never held the content, or is stale everywhere, redraws fully. A content's last proven overwrite starts its final chain, which ends the frame settled. Its writes share one scissor set covering the stale cells, cells later writes read from earlier chain versions, and cells earlier versions wrote in place. Earlier versions are transient and execute only the cells their readers need. Reads of the final version need nothing, since the allocation holds it outside the chain's scissors. Writes putting several final chains in one command share their scissors. The plan walks the writes backward once, cutting each write's scissors before asking its inputs. Changes are computed per generation and matched to the previous frame's generation by their first write. A generation appending to a known retained version changes at most where its writes drew. An external read of an intermediate final-chain version executes that storage's chain whole. A late demand on writes the pass already cut executes that chain whole and replans, at most once per chain. Scissors are at most eight disjoint rectangles covering the needed cells; more coarsen the cells, and inputs follow the coarsened scissors. Group execution scissors align outward to `lcm(CELL, granularity)` clamped to the target extent, where `granularity` is the GPU's render-area granularity. Proven reads use the inverse sampling mapping; clamped edges reach every coordinate beyond them, and wrapped reads include both edges. A busy write resumes after the scissors it finished. Nonrotating targets are current after every frame. Clears, including depth and stencil, and copies respect the clip; uploads run without scissors once their written cells are covered by the chain. Early flushes that only execute (readback, waits, the command limit) keep damage history and run their writes whole. The chains those writes belong to execute whole that frame; lock, DC, Reset and Release flushes invalidate the history. A render-target readback executes only the writes the observed version depends on, and those keeping their order with them. Those are reads before their writes and earlier writes of what they write. A clear runs only the aspects needed; the other writes stay recorded, in order, for presentation. After the same sequence of first readback targets repeats twice, the next target's dependencies MAY execute early once its recorded prefix differs. Streaming handoffs count separately from guest readback barriers. Changed draws stream to the graphics worker in batches even if this frame extends past the predicted readback or unrelated work has already executed. A readback still records its position when the last batch emptied the queue. Encoder handoffs preserve the open pass and do not submit it. At a target switch or halfway to the predicted readback, recording may submit early, and may submit once more halfway through a multi-batch tail. After a readback commits the frame, changed offscreen uploads can enter the same queues as soon as their immutable rows are captured. A readback skips the flush when its version repeats the previous frame's final version write for write. None of those writes may have executed yet, and the slot then already holds the version. DISCARD rotation requires an initial full overwrite so replay reconstructs stale slots exactly. Accumulating frames restore the last logical backbuffer when necessary and keep the snapshot path. Early reads restore that baseline too. Diagnostic verification executes full frames while still computing damage and reading the actual presented allocation. Damage analysis MUST NOT change presentation cadence or audio behavior.
Immutable snapshot presentation MUST preserve known color damage, just as rotating presentation does. Draws whose conservative bounds do not intersect the required execution region MUST be omitted before backend submission.
Changes to presentation rectangles MUST preserve rendering history while preventing unchanged-frame elision.
COPY MUST preserve front-buffer pixels outside its destination. It MUST reuse overlap with the same source mapping where the retained front and the backbuffer delta are known. New coverage and a changed mapping require copying the affected destination pixels. A new front or a changed publication source requires full published damage.

Swap repairs from a complete previous image MUST cover the missing cells with disjoint rectangles on the swap copy grid. Mali uses the execution scissor grid for these transfers. Other adapters keep the original cell coverage. Image edges clip the outer tiles. An equal-size D3D9 COPY MAY expand work on that grid within its mapped destination. A partial swap copy that cuts a tile MUST preserve pixels outside the destination and execution clip. Physical alignment MUST NOT widen the published change or the swap's damage history.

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

Direct3D 11 maps MUST return a 16-byte aligned data pointer at feature level 10_0 or higher.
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

A whole, single-slice copy to a CPU-readable staging texture with matching
native layout can snapshot the source directly into a readback buffer.
Map MUST wait for that copy or return DXGI_ERROR_WAS_STILL_DRAWING
for DO_NOT_WAIT while it is pending. It MUST preserve guest row padding.
When a GPU wake and a wait event are available, a blocking immediate-context
Map parks only the calling guest thread. A caller holding the explicit
multithread lock keeps its turn. Completion and cancellation of the GPU
callback MUST both wake the host after publishing the result. On resume,
Map rechecks object identities, output access and the latest copy before
publishing. A protected context waits for a live lock owner to leave or
exit. Cancelling a guest wait leaves the copy with the resource.
A GPU read or partial write before Map uses that snapshot in queue order.
After Map, the guest shadow supplies any image that missed the copy.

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

**Rule**: For plain system-memory surfaces, GetRenderTargetData MUST queue GPU copies in submission order and return before GPU completion. LockRect, GetDC, surface export and another readback into that surface MUST wait for the copy first. Texture-level destinations and a busy readback lane MUST keep the blocking path.
Blocking readbacks MUST preserve the source pixels before another guest context can write them.
**Verification**: Test

A direct copy MAY use the last recorded full UpdateSurface on the same subresource and MUST preserve the target's alpha semantics.

Readbacks into an unchanged destination baseline MUST transfer only the source damage since that baseline. Unknown damage MUST transfer the whole target. After a complete color clear to the same background as the destination baseline, damage MUST cover both the previous and new writes over that background. Partial clears accumulate with other writes. A different or unknown background requires a whole transfer on a changed version. Reused readback buffers need only invalidate the completed prefix, rounded to cache atoms. For native BGRA, the owner may publish directly from completed staging and MUST retain the mapping until the last checked guest write. The owner can borrow ordinary writable destination bytes once for all packed regions. Shared or watched destinations retain individual backend writes. When conversion is required, GPU completion wakes the owner to dispatch conversion. The background worker MUST copy and convert mapped staging pixels before the owner publishes them to guest memory. It MUST NOT wait for the GPU copy. Execution reports MUST include GPU readback bytes and bytes per completed frame.

### GFX-REC-11 Versioned frame recording

**Rule**: State writes MUST maintain history-independent 128-bit identities, preserving state-block membership and exact values. Eligible unchanged draws MUST reuse previous-frame identities and preparation, checking guest-writable bytes and realigning after insertions or removals. Reuse MUST preserve commands, conservative damage, and pixels, and unavailable histories and flush boundaries MUST retain full preparation.
**Verification**: Test

Steady draws MUST reuse state, command and output-version identities without rehashing draw keys. DrawPrimitiveUP and DrawIndexedPrimitiveUP MUST compare the referenced bytes before reusing their immutable capture. A target whose retained entries are dropped unused, at frame end or by a flush, rests. The first such frame rests for none, later ones for 1, 2, 4… up to 64 frames, while its draws record directly. It then retains entries for one frame and attempts again. Any reuse ends the rest.

Eligible direct fixed-layout captures MUST copy and hash stream bytes and gather bounds and sampling inputs in one visit per vertex. Warmed frame storage MUST admit these draws without allocations, except for the first draw that builds a shared read set.

### GFX-REC-13 Coalesced draw execution

**Rule**: Adjacent commands in the execution plan with equal pipeline state, target and read versions MUST share a GPU draw when none reads an earlier write. Recording, versions and damage MUST stay per command.
**Verification**: Test

A draw MAY join an earlier run past draws with the same inputs. Its conservative bounds MUST be disjoint from each of theirs, and no query may separate them. Overlapping draws MUST keep their order.

Runs require equal effective scissors and fit within the existing neutral draw limits. Inclusive line endpoints keep their ordered submissions. A run of one retains its original topology and indices.

### GFX-REC-14 Repeated D3D11 commands

**Rule**: A D3D11 command MAY be omitted only when the GPU already holds its results.
It MUST repeat the previous frame's command on inputs with the same contents.
Commands MUST be compared field by field and byte by byte, never by a digest alone.
A readback of contents that were already read back MUST publish the same bytes.
Frame verification MUST execute every command.
**Verification**: Test

Each allocation has a version, which names its contents. A command at the same place of the frame, over the same versions, gives its outputs the versions it gave them in the previous frame. Every other write gives an unused version. An allocation that ends a frame with the version the GPU holds needs no writes, unless a command that runs reads an earlier version. Dispatches, query draws and contents the GPU wrote to a bound buffer never repeat.

Frames that change in full are not followed. After one of them, 1, 2, 4… up to 16 frames pass through without comparison, versions or retained commands. A compared frame that mostly repeats resets the count.

### GFX-REC-15 Limited D3D11 execution

**Rule**: When a D3D11 frame changes part of a target, its commands MUST run only where the result can differ from the previous frame.
Every pixel outside that region MUST already hold the frame's final contents. A target whose region cannot be proven MUST be drawn whole.
**Verification**: Test

The region holds the bounds of each command that only one of the two frames has. Bounds come from the vertex shader, which runs on the CPU for at most 512 vertices when a bound is needed. Vertices the CPU cannot place give the scissor. A change in a sampled target moves through copies, resolves, and draws that sample it at an axis-aligned vertex output. Any other read changes the whole draw.

The region is known only if the target's first command replaces it whole. Commands run in at most four rectangles on the render-area grid, and one that touches none is omitted. A target with a command that cannot be divided runs whole, as does one whose earlier contents another command reads. Depth and stencil have separate versions once a command names one of them.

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

After a host-paced D3D9 redraw of the current base is elided under GFX-REC-2,
the presenting thread MAY wait up to seven additional refresh slots. A run
is one changed image and the subsequent identical redraws. Pacing MUST count
Presents in a run independently of host vsync rounding. The first repeat MUST
keep ordinary pacing. Without a prediction, extra waits MAY start only after
the run exceeds both eight Presents and the previous run length.

Only two runs without extra waits and with different Present counts MAY
establish a prediction. The earlier change bounds the predicted wake. The
driver MUST keep the ordinary queue lead with only one slot remaining.
Extra waits MUST NOT increase the prediction. If the same Present count
persists across different waits, the driver MUST discard the prediction.
Consecutive changes and changes of output owner MUST clear the history.

Host input MUST interrupt the extra wait. Held input, guest-timed frames,
empty Presents, nonblocking Presents and headless runs MUST NOT incur it.
Ordinary redraws after these exclusions MUST be able to start a fresh run
without a change of image. A context that serviced audio within the
eight-slot wait horizon MUST remain at ordinary pace (EXEC-CORE-4).
Every pending guest audio reference mark MUST renew that protection when
observed (PROC-MACH-8). Contexts feeding active DirectSound buffers MUST
remain at ordinary pace even between widely spaced refills (DEV-AUDIO-1).
An extra wait MUST NOT advance the ordinary queue boundary or delay peer
threads or timers.

`WaitForVBlank` waits for the next refresh. Ex `DONOTWAIT` returns
`D3DERR_WASSTILLDRAWING` when a previous boundary or the frame budget
prevents admission. A busy submission MUST preserve pending commands without
advancing the refresh boundary or replaying completed work. The latency setting accepts 1–30 within the shared
queue limit, with zero restoring the default of three.

### GFX-SWAP-1 Implicit and additional swap chains

**Rule**: `GetSwapChain(0)` MUST return one stable, AddRef'd `IDirect3DSwapChain9` identity retained internally until device destruction. `CreateAdditionalSwapChain` MUST create windowed swap chains with independent back buffers, parameters, front buffers and presentation counts. `GetSwapChain` indices above zero MUST return `D3DERR_INVALIDCALL`.
**Verification**: Test
**Basis**: Observed on Windows 11.

`QueryInterface` supports `IUnknown` and `IDirect3DSwapChain9`. On Ex devices
the same object supports `IDirect3DSwapChain9Ex` and counts successful
presentations independently per swap chain. Fullscreen `DONOTFLIP` waits without
publishing or incrementing the count. Public references
retain the device; `GetDevice` adds a device reference. `GetContainer` on a
back buffer returns its owning swap chain. `GetPresentParameters`
returns the normalized parameters, including after Reset on the implicit chain.
`CreateAdditionalSwapChain` rejects fullscreen requests, null or unwritable
parameters, and unknown windows with `D3DERR_INVALIDCALL`. A size taken from a
window without a drawing area returns `E_INVALIDARG`. Unsupported
presentation parameters return `D3DERR_NOTAVAILABLE`. An additional swap chain
owns its back-buffer surfaces so a held back buffer outlives the chain.
Non-Ex `Reset` rejects live additional swap chains; `ResetEx` preserves them.
An additional swap chain can present inside a scene.
`CreateDevice`, `CreateAdditionalSwapChain` and `Reset` accept and preserve the
advisory `D3DPRESENTFLAG_VIDEO` bit.
Both `GetRasterStatus` methods use the host display phase, or machine-clock
refresh phase, with one modeled blanking line after the visible rows; sustained
busy-wait polling yields in bounded timed steps up to the vertical blank
boundary and delivers `InVBlank` on wakeup so narrow blanking windows are not
missed. Base `IDirect3DSwapChain9::Present` accepts `D3DPRESENT_DONOTWAIT`,
`D3DPRESENT_LINEAR_CONTENT` and `D3DPRESENT_VIDEO_RESTRICT_TO_MONITOR`; other
nonzero flags return `D3DERR_INVALIDCALL`.
After Present, `GetFrontBufferData` methods MUST capture the last successfully submitted image for DISCARD, FLIP and COPY. Later writes stay invisible until submission. The destination MUST be an unlocked A8R8G8B8 system-memory surface matching the submitted extent.
Windowed presentation accepts source and destination rectangles independently of swap effect. Clipping a stretched presentation MUST retain the original sampling coordinates. Partial updates MUST preserve pixels outside the visible destination from the last successful submission, including after a full-frame Present or a failed update.

### GFX-SWAP-2 Interleaved swap chains

**Rule**: A Present MUST publish everything drawn into its back buffer since its own swap chain last presented, including frames that another swap chain ended. Pixel verification MUST compare each swap chain with its own previous pixels.
**Verification**: Test

One recorded frame can draw the back buffers of several swap chains, and any Present ends it. Changes to the other back buffers accumulate until those swap chains present.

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

Withdrawn: GFX-REC-12
