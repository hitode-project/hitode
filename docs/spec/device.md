# Device services and optical media

ID prefix: DEV

This spec covers the neutral device services behind the API front ends: frames, depth attachments, texture updates, icon raster output, audio, fonts and optical media. `adv-device` and `adv-os` implement them.

## Frames

### DEV-FRAME-1 Shared presentation

**Rule**: DirectDraw and D3D9 MUST use neutral surfaces and drawing services under the same device interface. The mailbox MUST publish complete frames and let the host select the latest completed frame.
**Verification**: Test

### DEV-FRAME-2 Observable work

**Rule**: Discarding a host presentation frame MUST NOT skip guest-visible drawing, locking, or readback.
**Verification**: Test

### DEV-FRAME-3 Exact software damage

**Rule**: Software presentation MUST take clipped destination damage. Same-encoding SRCCOPY MUST compare and copy only changed rows, bounding their damage, while other paths MAY damage the clipped destination. Empty damage MUST update its counter without adding pending damage or producing a frame of its own.
**Verification**: Test

### DEV-FRAME-4 Incremental complete slots

**Rule**: Each mailbox slot MUST retain its last stored serial and complete normalized pixels. The store MUST retain at most sixteen frame-serial/damage entries, copy their union since each slot's serial, and rebuild fully after missing history or source/layout changes. Native software slots MUST accumulate their own damage debt and wait for completed ingest before reuse, even without further guest submissions.
**Verification**: Test

If device loss cancels an explicit flush completion, the owner wakes and closes the stream so blocked slot producers can report the failure.

### DEV-FRAME-5 Consumer damage accumulation

**Rule**: Each consumer MUST accumulate history since its last converted serial, preserve undamaged BGRA pixels, and fully convert when history is missing. Damage MUST be a region of 8x8-pixel cells covering every changed pixel, so distant changes stay apart and no layer merges them into bounds. Bottom-up storage and indexed palettes MUST preserve exact pixels.
**Verification**: Test

### DEV-FRAME-13 Surface residency

**Rule**: Dual copies MUST have disjoint stale regions on the DEV-FRAME-5 cell grid, with empty stale regions for single copies. Access MUST synchronize only stale cells touched by the rectangle. A write MUST mark the other copy stale across its conservative bounds.
**Verification**: Test

### DEV-FRAME-14 Architecture-width surface addresses

**Rule**: The shared surface store MUST name software pixels with guest addresses wider than 32 bits. A 32-bit guest personality MUST reject a store address that does not fit a 4 GiB window.
**Verification**: Test

### DEV-FRAME-15 Win64 fronts use the shared store

**Rule**: A Win64 personality MUST adapt GDI, DirectDraw, Direct3D, DirectSound, DirectShow and input onto the shared surface store. Software pixels those fronts publish MUST keep 64-bit guest addresses. Software D3D9 devices MUST retain correctly sized backbuffers, clip clears to the viewport and rebuild both on windowed Reset.

Software D3D9 textured rectangles MUST preserve point-sample positions across repeated, skipped and reversed texels. Standard source-alpha blending MUST modulate the texture by the vertex color before truncating the source and destination contributions separately. In-place blending and buffered blending MUST produce identical bytes, including for white vertex colors and alpha-only fades.
**Verification**: Test

### DEV-FRAME-16 Win64 DirectDraw software copies

**Rule**: A Win64 DirectDraw software Blt MUST copy the requested source region or fill the destination region with the supplied color. Unsupported effects MUST NOT replace the operation with a fixed color or report a successful copy. A subrectangle lock MUST expose its first pixel and row pitch, excluding Blt until Unlock.
**Verification**: Test

### DEV-FRAME-17 Win64 D3D9 software surface transfers

**Rule**: UpdateSurface MUST copy matching system-memory RGB pixels into a default-pool surface at the specified point. Point and GPU-backed linear stretching MUST preserve pixels outside the destination rectangle without substituting point sampling when linear filtering is unavailable. Incompatible or locked surfaces MUST fail, and readback MUST preserve the full target without scaling or format conversion.

For single-level software textures, `UpdateTexture` MUST copy dirty pixels from a matching system-memory texture to a default-pool texture on the same device. Locked or incompatible textures MUST fail without clearing pending damage.
**Verification**: Test

### DEV-FRAME-6 Full-frame transitions

**Rule**: Writable DirectDraw Unlock MUST damage its locked rectangle, while read-only Unlock MUST NOT publish. Unrestricted locks, palette changes, storage flips, and size/format changes MUST damage the whole surface. Video composition and removal MUST rebuild the full base before unchanged composition.
**Verification**: Test

### DEV-FRAME-7 Software reference comparison

**Rule**: `ADV_VERIFY_SOFTWARE_FRAMES` MUST compare incremental software storage and conversion with full-frame references without changing displayed pixels.
**Verification**: Test

### DEV-FRAME-20 Win64 virtual window drawing contexts

**Rule**: Ordinary context release MUST preserve the window surface, and paint contexts MUST remain until matching paint completion. Resizing after style changes MUST copy only the overlap of actual surfaces and rebind active window contexts. Destruction MUST retire the window surface, its drawing contexts and its queued messages without retiring other windows.
**Verification**: Test

### DEV-FRAME-19 Win64 stock brush drawing

**Rule**: Win64 solid stock brushes MUST keep distinct stable identities and draw their selected colors for supported raster operations. Signed coordinates MUST be clipped against the destination and hollow brushes MUST leave existing pixels unchanged. An unsupported raster operation MUST NOT draw a substitute color.
**Verification**: Test

### DEV-FRAME-18 Windowed D3D9 COPY presentation

**Rule**: Windowed COPY presentation MUST clip translated regions jointly against the backbuffer and window surface, preserving untouched window pixels. Scaled copies MUST use the shared linear sampler or report the unsupported operation.
**Verification**: Test

### DEV-FRAME-8 Software frame boundaries

**Rule**: With a mailbox, software presents MUST accumulate cell-region damage, publishing one serial/history entry per flush. Writer waits/message retrieval MUST flush, and any wait/present MUST flush after 50 ms. Readback, capture, layout/palette/video changes, flips and exit MUST flush first, with immediate headless presents and reason-specific counters.
**Verification**: Test

### DEV-FRAME-12 Unchanged software redraws

**Rule**: Software redraws matching the last publication MUST NOT publish, copy snapshot storage, or wake presentation. This comparison MUST include damage smaller than a damage cell.
**Verification**: Test

### DEV-FRAME-11 Deleted frame sources

**Rule**: Deleting the source of a pending software frame MUST discard that frame. Layer updates MUST NOT republish a deleted source or a replacement target that has never presented.
**Verification**: Test

### DEV-FRAME-10 Content-diff publication damage

**Rule**: A software frame MUST shrink declared damage to the 8x8-pixel cells whose pixels differ from the previous publication. A rectangle with more than three quarters changed MUST keep its declared bounds. The frame cap MUST measure declared damage.
**Verification**: Test

Comparing against the last publication keeps every slot's damage history complete, so incremental slots and consumers stay exact. Packed formats keep their declared damage.

## Depth attachments

### DEV-DEPTH-1 Independent depth

**Rule**: Depth/stencil surfaces MAY exceed color dimensions and MUST retain identity and contents across color-target switches. Drawing and clearing MUST preserve depth/stencil outside the color region.
**Verification**: Test

### DEV-DEPTH-2 Attachment regions

**Rule**: Larger depth attachments MUST preserve the logical color region without padding or copying the color image. Smaller depth attachments MUST fail before encoding.
**Verification**: Test

### DEV-DEPTH-3 Attachment storage

**Rule**: Depth attachments MUST use their original images without allocating padded color scratch storage.
**Verification**: Review — native render areas attach the original images without allocating color scratch storage.

## Texture updates

### DEV-UPDATE-1 Transactional texture updates

**Rule**: UpdateTexture MUST validate and snapshot matching mip levels before submission. Busy or failed updates MUST retain reservations and restore dirty marks for retry. Completion MUST update guest shadows.
**Verification**: Test

An AUTOGENMIPMAP destination takes only the source level that matches its level zero. The transaction completes after its sublevels are derived.

### DEV-UPDATE-2 Snapshot semantics

**Rule**: BGRA8 and A8 upload and shadow writeback MUST share an immutable snapshot; A8 texels MUST expand to black BGRA on the GPU. X8R8G8B8 MUST preserve original X bytes in the shadow while normalizing GPU alpha separately.
**Verification**: Test

### DEV-UPDATE-3 Completed buffer retention

**Rule**: Completed raw and converted upload buffers MUST each retain at most 8 MiB. Larger updates MUST remain usable without retaining their buffers.
**Verification**: Review — existing update tests exercise changing sizes and formats without asserting the completed-buffer retention limit.

### DEV-UPDATE-4 Dirty rectangle updates

**Rule**: Each matched mip level MUST upload and write back only its dirty rectangle, preserving texels outside it; clean levels MUST be skipped. Updates MUST NOT introduce GPU waits or readback.
**Verification**: Test

## Image services

### DEV-IMAGE-15 Icon and image list raster output

**Rule**: Icon and image list drawing MUST apply packed AND/XOR masks or premultiplied source-over through shared surfaces, mappings and clipping. Icon extraction MUST preserve independent pixels and monochrome double-height mask layout. Invalid destination storage MUST preserve pixels and damage versions.
**Verification**: Test
**Basis**: [DrawIconEx](https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-drawiconex), [ICONINFO](https://learn.microsoft.com/windows/win32/api/winuser/ns-winuser-iconinfo), Microsoft ImageList_Draw and ImageList_GetIcon contracts.

## Audio ownership

### DEV-AUDIO-1 Shared playback

**Rule**: DirectSound and waveOut MUST share mixing and playback time. Stable PCM views, generations, and retirement acknowledgments MUST prevent reads from retired or reused storage.
With live output, the mixer MUST stage up to 30 ms or half the buffer, and write MUST follow committed bytes. Without live output, a playing write cursor MUST lead play by that window, and an ended buffer's cursors MUST match.
An explicit Unlock MUST replace unconsumed staged PCM in the committed range only when the original Lock starts ahead of play and excludes play. Its exclusive end MAY equal play. Both pieces of a wrapped Lock MUST use that same range test.
A stopped buffer's cursors MUST both hold where it stopped, and Play MUST resume there.
A one-shot buffer MUST report itself stopped, with both cursors at 0, once the mixer's end for its playback reached the device position.
DirectShow graph time and WASAPI's IAudioClock MUST follow the heard position: the device position less the output latency, never stepping back. Graph time MUST count from the device position at its start or seek, so video waits out the output latency. Host-rendered graph audio MUST be timed by the device position since that start, a latency ahead of graph time. IAudioClock MUST stay within the frames written.
On every platform the device position MUST trail the mixed frames by one callback buffer, the largest the stream has asked for; frames a native clock reports queued beyond it count as output latency. The position MUST follow the device's steady rate, not the bursts in which a native clock reads.
Started sources and the device position MUST hold while a real output has no running device. After 500 ms, or once a device fails to open, they MUST play out by time. Without a real output, such as in a headless run, they MUST play on guest time at once.
A device stream opening MUST wait for the execution thread to release the mixer, without giving up. A running stream whose callbacks stop for 500 ms MUST close as failed, returning the mixer to the execution thread.
With a real output, creating a buffer, voice or stream, or opening an output, MUST open the device ahead of playback. A source waiting for a device MUST request it at once, and without audio calls the device MUST stay closed.
A device block MUST visit only the sources it renders or still owes a pass, so stopped buffers cost the callback nothing.
For an all-zero stream since converter initialization or reset, the resampler MAY omit filter products. It MUST consume the same input and advance the same fractional phase. Silence after a signal MUST preserve the filter tail.
**Verification**: Test

A process's first CoreAudio query takes 100 to 200 ms. On macOS, mounting a real output makes that query on a short-lived thread, keeping it out of the first device open.

DirectSound cursors, natural ends and notifications come from the mixer in every timeline, with or without a device. Until the mixer mixes a new generation, its play cursor holds at the generation's start.
For GFX-PACE-1, DirectSound MUST track contexts supplying partial preloads or
writing during playback, including through another buffer sharing the storage.
A full preload while stopped MUST NOT identify a refill writer.
Protection MUST last while any buffer the context feeds is playing and end
on stop, natural end or release of the last such buffer.

The device worker publishes the output latency beyond the callback buffer on each open and check, never from the callback. On macOS it sums the device latency, safety offset and output stream latency. iOS reads the audio session's output latency. Android takes the frames AAudio read less its presented timestamp carried forward to now, and 0 until the stream has one; each callback adds the frames AAudio holds beyond its own buffer.

### DEV-AUDIO-2 Control delivery

**Rule**: Sending an audio command MUST neither fail nor block. Notifications MUST return through machine-owned events.
The execution thread MUST keep in order the commands the mixer's queue cannot hold. An item whose source's lane is full MUST follow as a command. A duplicate MUST publish its initial frequency and gain with its voice.
Locks, unlocks and rate changes MUST reach the mixer in order with their buffer's commands, without taking command queue slots.
A timed stream's PCM, pauses and end MUST reach the mixer in order with its commands.
A loop break MUST end only a loop group handed over before the break.
A rate change MUST keep the playback generation, so the play cursor runs on and crossed notifications stay due.
A refused rate change MUST keep the rate. A playing buffer's output MUST run on through a rate change, without a dip or skipped frames.
A gain MUST take effect after the commands sent before it, without taking a command queue slot.
A playing buffer's play cursor MUST move in 10 ms steps of device time, as on Windows, while natural ends read the unstepped time. A position notification MUST reach the guest only once the play cursor it reads has passed the notification's offset. A natural stop's notification MUST reach it once the buffer has played out, when its status reports it stopped, and no earlier.
An explicit stop MUST discard that source's pending samples. A running source MUST NOT delay the start of another source at the same sample rate.
**Verification**: Test

### DEV-AUDIO-3 Vorbis callbacks

**Rule**: Host Vorbis implementations MUST read packets through the guest callback contract and preserve seek, lifetime, and PCM semantics.
**Verification**: Test

### DEV-AUDIO-4 Codec admission

**Rule**: Static codec kernels MUST require matching signatures, calling conventions, and bounded inputs. Native acceleration MUST preserve library-level numerical tolerances and MUST NOT authorize arbitrary function replacement.
**Verification**: Test

### DEV-CODEC-1 Integer byte kernels

**Rule**: PNG row and LZ77 kernels MUST implement the byte semantics below without guest state, allocation, callbacks or I/O. Invalid sizes or distances MUST be rejected before writing.
**Verification**: Test

| Computation | Byte semantics |
|---|---|
| PNG Sub/Up/Average/Paeth | In-place modulo-256 output; zero left and upper-left before the first pixel |
| PNG Average | Widen the sum before division |
| PNG Paeth | Break ties in left, above, upper-left order |
| LZ77 | Ordered reads include newly written history for overlapping matches |

### DEV-VIDEO-1 Native packet decoding

**Rule**: Whole-packet Theora replacements MAY own opaque decoder state after complete library-family admission.
They MUST preserve output pixels, return values, counters, seek controls, lifecycle and callback order.
Guest stream I/O and presentation clocks MUST remain guest-controlled.
Recognition MUST validate complete function/table fingerprints and relocation relationships, independent of game addresses.
Callback continuations MUST publish completed rows before returning control to guest code.
Workers MAY stage packets, reconstruct disjoint fragment bands, and filter disjoint native planes.
Workers MUST finish a frame before guest observation and MUST NOT access guest CPU state or memory.
Architectural state MUST follow the admitted library ABI, without instruction-level execution accounting inside native calls.
Changed library code MUST NOT execute against stale native or guest decoder state.
Unmatched libraries MUST execute their guest implementations.
**Verification**: Test

### DEV-AUDIO-6 DirectSound 3D

**Rule**: Primary buffers MUST expose the 3D listener and secondary buffers created with 3D control a 3D buffer interface. Defaults, parameter ranges, orientation normalization, creation rules and deferred settings MUST match Windows. Sources MUST pan by bearing, fade with distance and cones, and shift pitch with relative velocity.
**Verification**: Test

### DEV-AUDIO-7 DirectSound buffer sizes

**Rule**: `CreateSoundBuffer` MUST accept nonempty secondary buffers up to `DSBSIZE_MAX` (0x0FFFFFFF) bytes that are whole blocks of their format, and MUST reject other sizes with `DSERR_INVALIDPARAM`.
Software buffer creation MUST NOT fail solely because the mixer has registered a fixed number of sources.
**Verification**: Test
**Basis**: Windows DirectSound limits; games create static buffers holding whole tracks.

### DEV-AUDIO-8 DirectSound capture without devices

**Rule**: `DirectSoundCaptureCreate`, `DirectSoundCaptureCreate8` and `DirectSoundFullDuplexCreate` MUST check their output and aggregation arguments as Windows does, then fail with `DSERR_NODRIVER`. The capture and full-duplex classes MUST create uninitialized objects whose `Initialize` finds no driver. `IUnknown` on these objects MUST count apart from their interface.
**Verification**: Test
**Basis**: Wine dsound `capture` and `duplex` tests, which pass on Windows; the built-in stack has no capture devices.

### DEV-AUDIO-9 DirectSound playback devices

**Rule**: `DirectSoundEnumerate` MUST list the primary driver entry with a null GUID and empty module first, then the playback device under its fixed GUID. That GUID, null pointers, `GUID_NULL` and the default playback aliases MUST open and initialize the same device, while `GetDeviceID` MUST reject `GUID_NULL` with `DSERR_NODRIVER`. A primary buffer MUST ignore `DSBCAPS_LOCHARDWARE`, and class factories MUST refuse a null output before clearing it and checking the interface.
**Verification**: Test
**Basis**: Wine dsound `dsound`, `dsound8` and `propset` tests, which pass on Windows.

### DEV-AUDIO-13 DirectSound capabilities

**Rule**: `IDirectSound::GetCaps` MUST report Windows 11's flags, rates and buffer counts for its playback device. `DSCAPS_EMULDRIVER` MUST stay clear, because games warn about an emulated driver.
**Verification**: Test
**Basis**: Windows 11.

### DEV-AUDIO-10 DirectSound buffer descriptions

**Rule**: `CreateSoundBuffer` MUST reject inconsistent descriptions with `DSERR_INVALIDPARAM` in Windows's order, keeping `DSERR_BADFORMAT` for consistent unmixable formats. Lengths MUST round up to whole frames, and `GetFormat` MUST return formats as given, set on primaries only from DSSCL_PRIORITY. Each device MUST keep one primary buffer, without `IDirectSoundBuffer8`, alive at zero references until the device ends.
**Verification**: Test
**Basis**: Wine dsound `dsound` and `dsound8` tests, which pass on Windows.

### DEV-AUDIO-11 DirectSound locks

**Rule**: A buffer MUST hold any number of disjoint locks, refusing an overlapping one after clearing every output given. `DSBLOCK_ENTIREBUFFER` MUST lock the whole length from the offset, wrapping to the start. `Unlock` MUST end the locks starting at each address in turn, ignoring sizes and stopping at the first that matches none.
**Verification**: Test
**Basis**: Wine dsound `dsound` test `test_lock`, which passes on Windows.

### DEV-AUDIO-12 DirectSound buffer controls

**Rule**: Volume, pan and frequency methods MUST fail with `DSERR_CONTROLUNAVAIL` when the buffer lacks the control, in Windows's order of checks. A primary buffer's frequency MUST be unavailable, and a deferred buffer MUST report `DSBSTATUS_LOCSOFTWARE` once its voice is acquired. A listener MUST reject front and top vectors at no angle to each other.
**Verification**: Test
**Basis**: Wine dsound `dsound`, `ds3d` and `ds3d8` tests, which pass on Windows.

### DEV-AUDIO-14 DirectSound effect sound

**Rule**: Gargle, chorus, flanger, echo, distortion, compressor, parametric equalizer and Waves reverb MUST sound as Windows 11's do for the same parameters. Each effect's output MUST stop at full scale before the next effect.
**Verification**: Test
**Basis**: Windows 11, by its output for synthetic signals.

### DEV-AUDIO-15 DirectSound effect chains

**Rule**: A buffer's effects MUST process each source frame once, before its playback rate, volume and pan. Their past MUST last across the loop's end and end at each start and seek. New parameters MUST act at once on a playing buffer.
**Verification**: Test
**Basis**: Windows 11.

### DEV-AUDIO-16 DirectSound effect objects

**Rule**: `SetFX`, `GetObjectInPath` and `AcquireResources` MUST return Windows 11's results, which leave out the I3DL2 reverb. A failed effect MUST remove the whole chain. An effect object MUST keep its parameters while held, refuse any outside the documented limits, and lower filter frequencies to a third of the rate.
**Verification**: Test
**Basis**: Windows 11.
### DEV-AUDIO-17 Win64 secondary PCM buffers

**Rule**: A Win64 software PCM buffer MUST commit unlocked sample bytes to its own shared mixer ring and retain its rate and channel layout. Looping, stopping and seeking MUST operate on that same voice. Classic and extensible mono/stereo PCM (8/16/24/32-bit integer or 32-bit IEEE float) MUST retain their encoding in format queries and in the mixed output.

An extensible format MUST include a complete extension with a supported subtype.
**Verification**: Test

### DEV-AUDIO-18 Win64 DirectSound position notifications

**Rule**: Win64 DirectSound buffers MUST expose `IDirectSoundNotify` for position notifications. Crossed notification offsets MUST signal the registered guest events.
**Verification**: Test

### DEV-AUDIO-5 Owned PCM timing

**Rule**: Owned PCM clock conversion MUST use guest and device readings from the same synchronization point. Decode duration MUST NOT shift a continuous audio stream's presentation timestamps. Queue-depth metrics MUST measure total queued duration per stream.
A stream's PCM, pause and end MUST reach the mixer in the order handed over, outside the shared command queue.
Timed streams, MIDI stream events and DirectMusic reference times MUST map onto device time through one offset each. The offset MUST change only when the clocks drift apart past the mixer's splice tolerance. While a device plays, a synthesizer stream MUST render on its mixer's low water, off the execution thread. Otherwise the execution thread MUST render it.
**Verification**: Test

## Fonts

### DEV-FONT-1 Font selection

**Rule**: Font services MUST preserve guest-font priority and code-page rules unless the host explicitly selects a replacement family. Host replacements MUST match families ignoring case and a vertical `@`, and apply consistently to metrics, drawing and enumeration. Cubic outlines requested as quadratic MUST use uniform midpoint quadratics within 1/16 pixel, using at most 16 pieces per cubic.
**Verification**: Test

Replacement caches stay below observable API entry points and drop on any change. A vertical face's replacement is the target's vertical face.

### DEV-FONT-2 Font resource budgets

**Rule**: Guest font resources MUST remain within 64 MiB. System, installed and controlled font files MUST individually remain within 128 MiB, with 128 MiB aggregate budgets for their respective stores. A system or installed font file over its limit MUST be left out of discovery, so fallback never selects it.
**Verification**: Test

### DEV-FONT-3 Legacy family names

**Rule**: Portable matching and enumeration MUST accept a face's legacy family name in every language it provides, as GDI does. Enumeration MUST report that name in the guest UI language when present, otherwise in English. Faces that cannot be measured MUST be left out rather than failing the enumeration.
**Verification**: Test

### DEV-FONT-4 Missing family fallback

**Rule**: Portable enumeration and logical font queries for a missing named family MUST keep the requested name while reporting the substitute face. Hosts MUST record a diagnostic when this happens. A full enumeration MUST likewise report each standard Windows family the host lacks, named in the guest UI language when Windows localizes it.
Outline metrics MUST name the family as enumeration does, except for the aliases Windows registers as font substitutes, which report the real family.
A catalog substitute missing the requested CJK charset’s sample glyph MUST lose its catalog priority in both selection and enumeration.
When generic fallbacks tie for that request, a face mapping the sample glyph MUST take precedence over one that lacks it.
An automatic substitute for a standard Windows family MUST use regular weight for lighter requests.
This weight rule MUST also cover Shift JIS family names decoded under ANSI code page 936 without changing the requested name or charset.
**Verification**: Test

### DEV-FONT-5 Full family enumeration

**Rule**: Enumerating without a family name MUST report each family once, preferring its regular style, and once per character set for extended enumeration. Host-private families, whose names start with a period, and unnamed faces MUST be left out.
**Verification**: Test

### DEV-FONT-6 Windows font layer

**Rule**: Fonts shipped with the Windows installation MUST be discovered only for families that no host font provides, after every host face. Glyph association MUST NOT draw from a symbol-encoded face that the request did not select.
**Verification**: Test

### DEV-FONT-7 Synthetic bold

**Rule**: A bold request for a face without a bold design MUST widen each glyph by exactly one pixel to the right at every size. The box width, cell advance, average and maximum character widths grow by one; glyph height, both origins and the font's ascent stay.
**Verification**: Test

### DEV-FONT-8 Glyphs inside the cell

**Rule**: An upright glyph's box and bitmap MUST be clipped to its font's cell: the box never reaches above the ascent or below the descent.
**Verification**: Test

### DEV-FONT-9 Cell metrics of CJK replacements

**Rule**: Font cells and glyph baselines MUST use the selected face's own metrics. Automatic CJK substitutes MUST use their one-em typographic box when it is enclosed by a larger Windows cell. Exact matches and explicit host choices MUST use the selected face's Windows cell.
**Verification**: Test

### DEV-FONT-10 Vertical faces

**Rule**: An `@`-prefixed face MUST rotate vertical-eligible glyphs ninety degrees counterclockwise into the horizontal cell using their vertical origin and typographic descender. This rotation and cell translation MUST precede glyph orientation and any caller glyph matrix. ASCII and halfwidth glyphs MUST remain unrotated and keep horizontal advances.
**Verification**: Test

### DEV-FONT-11 Halfwidth and fullwidth CJK substitutes

**Rule**: Automatic substitutes for fixed-ratio CJK Windows families MUST use half-em average and halfwidth advances, full-em fullwidth advances, and fixed-pitch metrics. Mapped glyph outlines MUST fit horizontally within their target advance before synthetic bold, italic, orientation, and caller transforms, centering narrower glyphs without stretching. Exact matches and explicit host overrides MUST keep their own advances and outlines unchanged.
**Verification**: Test

### DEV-FONT-12 Installed font files

**Rule**: Faces of installed font files MUST outrank host and Windows-layer faces of a requested family, and resources MUST outrank installed files. A better installed layer MUST outrank a worse one whatever the weight, and enumeration MUST report the face selection draws. Installed faces MUST NOT stand in for other families, and a missing, incomplete or replaced file MUST add no face, or its current faces.
**Verification**: Test

Among a family's faces, a process's own resources come first, then the session's resources, then installed files, then host faces. Enumeration reports the family through the face that selection takes.

### DEV-FONT-13 Unresolved families

**Rule**: Font services MUST record each realized family that no face or catalog replacement provides, keeping at most 32. They MUST NOT record Windows bitmap families. A session MUST keep the families its exited processes recorded.
**Verification**: Test

A player can supply only outline fonts, so the bitmap families every Windows installs as `.fon` files stay out. A vertical request records its family without the `@`.

## Optical media

### DEV-DISC-1 Mount configuration

**Rule**: Startup configuration MAY mount multiple disc images on distinct drive letters. Mounts MUST NOT replace the system drive or the game-root drive.
**Verification**: Test

### DEV-DISC-2 Installation and authentication

**Rule**: Mounting MUST NOT install the game, change host registry state, or manufacture authentication results. Guest authentication MUST use actual medium contents, and host image paths MUST NOT become guest paths.
**Verification**: Review — these isolation and authorization boundaries require inspecting all mount-to-guest integration paths.

### DEV-DISC-3 Inherited lifetime

**Rule**: Children MUST inherit the same read-only medium owner. Open files and mappings MUST retain the medium after the parent exits.
**Verification**: Test

### DEV-DISC-4 Supported image data

**Rule**: Optical media MUST support ISO9660, Joliet, and read-only UDF with 2048-byte logical sectors, including noncontiguous multi-extent files. Reads MUST honor file bounds and independent cursors. The volume MUST be the first track of a container below, and a first track without data MUST fail the mount.
**Verification**: Test

| Container | First track |
|---|---|
| `.iso`, or any image without a sync pattern | 2048-byte user data |
| `.bin`, `.img`, `.mdf` | Mode 1, Mode 2 Form 1, or Mode 2 sectors of 2352, 2368, 2448 or 2336 bytes (including zeroed/Mode-0 system sectors, 150-sector pregaps, sibling `.mds`, and split `.md0`+ parts) |
| `.cue` | The named file at `INDEX 01` with the declared sector size |
| `.ccd` | The same-stem `.img` |
| `.mds` | Parsed first track offset, sector size and data files (including split `.md0`+ parts), falling back to same-stem `.mdf` |
| `.nrg` | The first `DAOX`, `DAOI`, `ETN2` or `ETNF` track |

### DEV-DISC-5 Bounded image access

**Rule**: Optical access MUST reuse the shared ISO and UDF parsers without unpacking images or loading an entire image into memory. Section mappings MUST read pages on demand.
**Verification**: Test

### DEV-DISC-6 Volume identity

**Rule**: A/W drive, DOS-device, volume, and capacity queries MUST use shared medium metadata. Volume serials MUST use the selected descriptor's byte-column checksum, and volume flags and name limits MUST follow MS-FSA CDFS or UDFS definitions.
**Verification**: Test

### DEV-DISC-7 Read-only files

**Rule**: Optical reads, seeks, enumeration, attributes, copying, INI access, and mapping MUST reuse VFS and section ownership. Writes and medium modifications MUST fail without entering the game overlay.
**Verification**: Test

### DEV-DISC-8 Unsupported media operations

**Rule**: Sessions after the first track, subchannel data, raw device IOCTLs, CD audio, and physical-medium information MUST NOT be inferred from optical data support. Runtime eject and media-change notifications MUST remain unavailable.
**Verification**: Review — no test enumerates all unsupported formats and device operations or runtime media-change requests.

Withdrawn: DEV-CODEC-2
