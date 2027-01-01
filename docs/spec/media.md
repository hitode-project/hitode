# Audio and video API contracts

ID prefix: MEDIA

This spec covers the native audio and video API front ends: DirectSound storage, DirectShow graphs, Media Foundation and Windows Media. `adv-dx` implements them, and FFmpeg decodes through `adv-device` when the `media` feature is built.

## Audio APIs

### MEDIA-AUDIO-3 Deferred DirectSound storage

**Rule**: LOCDEFER buffers MUST retain their flag and share software PCM storage without starting playback during resource acquisition. Fixed-location flags MUST NOT combine with deferred allocation. Hardware requests MUST fail, and empty effect chains MUST NOT create DSP objects.
**Verification**: Test

### MEDIA-AUDIO-4 Buffered lead observations

**Rule**: The mixer MUST observe buffered lead and missing PCM without changing samples, timelines, cursors, notifications, or scheduling. Callback observation MUST allocate nothing, acquire no locks, perform no system calls, and traverse each ring's coverage at most once. Execution MUST read the alarm epoch with one relaxed atomic load, and reports MUST include both lead metrics.
**Verification**: Test

| Observation | Definition |
|---|---|
| Ring lead | Contiguous written duration from the playback phase; only playing streaming voices |
| Owned lead | Unplayed accepted queue duration, excluding ended or paused voices and pending producer commands |
| Refill period | Producer timestamps carried by nonempty Written commands or accepted PCM blocks; EMA weight 1/4, initialized by the first interval |
| Valid period | At least four refills and a positive EMA; the first owned block counts as a refill |
| Low lead | Lead strictly below twice the valid period; one event per normal-to-low transition, rearmed upon recovery |
| Alarm epoch | Increment for each low-lead event and each callback increasing either missing-PCM counter |
| low_lead_events | Cumulative low-lead transitions |
| min_lead_ratio_permille | Lifetime minimum floor(1000 × lead / period); zero before any valid observation |

## Failure and completion

### MEDIA-FAIL-1 Builds without media support

**Rule**: Without the `media` feature, connecting a video source MUST return `VFW_E_UNSUPPORTED_STREAM` and report a capability gap. The graph MUST NOT publish an output pin for it. Undecodable input MUST fail the same way.
**Verification**: Test

### MEDIA-FAIL-2 Stream failure

**Rule**: A decode or seek failure after connection MUST send `EC_ERRORABORT` with the failing HRESULT and a warning. It MUST stop the stream and drop its pending PCM. It MUST NOT send a successful completion.
**Verification**: Test

### MEDIA-FAIL-3 Completion

**Rule**: Completion MUST come only from the actual end of stream or an explicit stop position, after pending PCM has played. Container duration MUST NOT end decoding.
**Verification**: Test

## Filter graphs

### MEDIA-GRAPH-1 Graph interfaces

**Rule**: Graph interfaces MUST share identity and state for connection, playback, events, seeking, position, volume, and event reception. The graph MUST hold one reference to its IObjectWithSite site, which GetSite queries, until replaced or released. System splitting and decoding MUST use the common media decoder.
**Verification**: Test

### MEDIA-GRAPH-2 File sources

**Rule**: AddSourceFilter MUST use ordinary guest file APIs and reject missing files or invalid arguments without publishing a source or touching its output. Its async reader MUST load undecodable contents, which rendering then rejects with `VFW_E_UNSUPPORTED_STREAM`. The WM ASF Reader MUST be this source, loading through IFileSourceFilter before or after graph join, rejecting undecodable files and keeping the file lock.
**Verification**: Test

### MEDIA-GRAPH-3 Render negotiation

**Rule**: Render MUST validate an unconnected output pin's graph ownership and direction before invoking guest Connect. It MUST prefer existing guest video renderers before the built-in renderer and connect audio output.
Render MUST continue through free outputs of a connected guest intermediate filter and undo the connection if enumeration or all downstream connections fail.
Allocator refusal MUST disconnect and release the failed candidate before retrying.
Connected host video outputs MUST enumerate their negotiated type first.
**Verification**: Test

### MEDIA-GRAPH-4 Append-only RenderFile

**Rule**: IGraphBuilder and IMediaControl RenderFile MUST append through the common file-source and Render path without clearing prior graph members. Failure MUST preserve prior connections, and the graph MUST retain source locks. The reserved playlist parameter MUST be ignored.
**Verification**: Test

### MEDIA-GRAPH-5 RenderEx limits

**Rule**: RenderEx with zero flags MUST use normal Render semantics. Existing-renderer mode MAY add intermediate decoders but MUST NOT create renderers and MUST return `VFW_E_RENDERER_NOT_FOUND` when none are available. Other flags or nonnull context MUST return `E_INVALIDARG`.
**Verification**: Test

### MEDIA-GRAPH-6 Failed connection ownership

**Rule**: Total Render failure MUST roll back new connections, members, and references, restoring the source decoder for retry. Removal or termination MUST disconnect every connected pin of each member and its peer, then release readers.
**Verification**: Test

### MEDIA-GRAPH-7 Partial graphs and unsupported automation

**Rule**: Partial rendering MUST return `VFW_S_PARTIAL_RENDER` with a capability warning. Generic external-splitter readers and unsupported filter automation objects MUST fail explicitly.
**Verification**: Review — existing rollback tests do not cover partial-render warnings and both unsupported automation boundaries.

### MEDIA-GRAPH-8 Virtualized file contents

**Rule**: File sources MUST read the host descriptor only while the guest's read path keeps its mapped entry bytes. The read path is kernel32 ReadFile, kernelbase ReadFile and ntdll NtReadFile. Once guest code hooks it, the contents MUST come through the guest's ReadFile, and the handle MUST close through the guest's CloseHandle.
**Verification**: Test

Hooked reads MUST use bounded guest buffers and keep seekable backing bytes on disk.

### MEDIA-GRAPH-9 Event timeouts

**Rule**: GetEvent MUST zero the event code before it waits, so a timeout returns `E_ABORT` with code zero. GetEvent finding no queued event MUST reset the event handle.
**Verification**: Test

### MEDIA-GRAPH-10 Aggregation

**Rule**: An aggregated filter graph or host filter MUST be created only for IUnknown, and any other IID MUST return `E_NOINTERFACE` with a NULL output. Its inner IUnknown MUST keep its own count and answer IUnknown with itself. Except for DMO wrappers, every other interface MUST forward QueryInterface, AddRef and Release to the outer object.
**Verification**: Test

### MEDIA-GRAPH-11 Member names

**Rule**: AddFilter MUST give a nameless filter the graph counter's next free four-digit name, starting at `0001`. A taken name MUST get the counter appended and return `VFW_S_DUPLICATE_NAME`. IGraphVersion MUST change on every membership change.
**Verification**: Test

### MEDIA-GRAPH-12 Reference clock

**Rule**: The graph MUST hold one reference to its reference clock and give it to every member, including later ones. Removal and final release MUST clear a member's clock. Until a clock is set explicitly, leaving Stopped MUST choose the earliest added member's own clock, otherwise a system clock.
**Verification**: Test

### MEDIA-GRAPH-13 Automation and filter mapper

**Rule**: Automation interfaces MUST answer IDispatch through the quartz type library. IFilterMapper, IFilterMapper2 and IFilterMapper3 MUST come from an aggregated system filter mapper.
**Verification**: Review — unit tests cover GetTypeInfoCount only; the type library and the mapper come from Wine's quartz, which unit tests do not load.

### MEDIA-GRAPH-14 Source filter choice

**Rule**: AddSourceFilter MUST take the media type from `HKCR\Media Type\Extensions` when the file extension is registered. Otherwise the first `Media Type` entry whose byte patterns all match MUST decide the type and the source filter. A registered source other than the async reader MUST be created, loaded and added.
**Verification**: Test

### MEDIA-GRAPH-15 Graph seeking

**Rule**: The graph's IMediaSeeking MUST ask every member exposing IMediaSeeking in media time, newest first, with host playback answering as one more member. Durations and stops MUST take the largest answer, capabilities their intersection, and SetPositions MUST pause a running graph around the seek. Stop MUST re-seek every member to the kept position.
**Verification**: Test

### MEDIA-GRAPH-16 Intelligent connect

**Rule**: Connect and Render of a guest pin MUST try a direct connection, then graph members newest first, then the mapper's matching filters, added on demand.
Recursion MUST stop at depth five, and a connection closing a loop MUST fail with VFW_E_CANNOT_CONNECT. A filter added for a failed attempt MUST be removed again.
When the mapper is unavailable or exhausted, only guest outputs successfully enumerating video MAY use host video fallback under MEDIA-GRAPH-5.
**Verification**: Test

### MEDIA-GRAPH-17 Control delegation

**Rule**: Without a host renderer, the graph's IBasicAudio, IBasicVideo2 and IVideoWindow MUST forward each call to the newest guest member exposing that interface. With no such member, IBasicAudio MUST return E_NOTIMPL and the video interfaces E_NOINTERFACE.
**Verification**: Test

### MEDIA-GRAPH-18 Graph state

**Rule**: Graph transitions MUST return the first member result that is not S_OK, and Stop from Running MUST pause every member first. GetState MUST poll every member and report VFW_S_STATE_INTERMEDIATE until all reach the graph state or the timeout passes. Stop MUST return only after every host stream thread has left the downstream filters.
**Verification**: Test

Withdrawn: MEDIA-GRAPH-19

### MEDIA-GRAPH-20 Asynchronous run

**Rule**: When the pause of IMediaControl::Run from Stopped returns S_FALSE, Run MUST return S_FALSE and report Running unless a member's GetState(0) gives VFW_S_CANT_CUE. A worker MUST then run the members once all have paused unless Pause or Stop comes first, and streams MUST stay paused until then. Otherwise, and for IMediaFilter::Run from any state, the graph MUST run every member at once.
**Verification**: Test

Pause and Stop cancel earlier Run requests even during a guest callback. A canceled request MUST neither call further members nor publish a new running state. Failed asynchronous startup MUST abort the completion wait and leave Run retryable.

While a worker waits for members to pause, IMediaControl::Run and Pause MUST return S_FALSE, call no member and only decide whether the members run afterwards.

### MEDIA-GRAPH-21 Event notification

**Rule**: Default handling MUST consume only EC_COMPLETE and EC_REPAINT, and every other event MUST be queued. While AM_MEDIAEVENT_NONOTIFY is set, events MUST be dropped, and setting it MUST discard the queue and reset the event handle.
**Verification**: Test

### MEDIA-GRAPH-22 Completion

**Rule**: When every renderer has completed, the graph MUST queue EC_COMPLETE, or set only the event handle while notification is disabled. Completion MUST end WaitForCompletion and leave the position at the stop members reported when the run started. Starting a run MUST remove queued EC_COMPLETE events.
**Verification**: Test

### MEDIA-GRAPH-23 Member removal

**Rule**: RemoveFilter MUST disconnect each connected pin's peer and then the pin before the filter leaves the graph. The first failing Disconnect MUST be returned, and the filter MUST stay a member.
**Verification**: Test

### MEDIA-GRAPH-24 Direct connection

**Rule**: Connect and ConnectDirect MUST call Connect on the first pin as given, without reordering the pair. ConnectDirect MUST fail with VFW_E_CIRCULAR_GRAPH when the connection would close a loop.
**Verification**: Test

### MEDIA-GRAPH-25 Transition order

**Rule**: Each Stop, Pause and Run MUST first sort all members by their pins' connections, downstream before upstream, starting from the newest member. Host members MUST take their places by their own pins. Members MUST then change state in that order.
**Verification**: Test

### MEDIA-GRAPH-26 Rendered file splitters

**Rule**: RenderFile's splitter outputs MUST carry the media types their stream headers give, as IAsyncReader splitters' do. Each output MUST try the graph's members before a host decoder. A guest input MUST receive the file's demuxed packets.
**Verification**: Test — header types and amstream playback; members-first rendering and packet delivery also require review.

### MEDIA-GRAPH-27 Run start time

**Rule**: `IMediaControl::Run` MUST pass each member the reference-clock time minus stream time elapsed in the current segment. A seek MUST start a new segment at stream time zero. `IMediaFilter::Run` MUST keep its supplied start time, and a successful `IReferenceClock::GetTime`, including `S_FALSE`, MUST provide that time.
**Verification**: Test

### MEDIA-GRAPH-28 Memory the application frees

**Rule**: Task memory and strings that the application frees MUST come from the guest's own allocator. Blocks that guest objects return to the host MUST go back to that allocator.
**Verification**: Test

### MEDIA-GRAPH-29 Pause notification

**Rule**: A successful Pause, even of a paused graph, MUST queue one EC_PAUSED with S_OK once every member has paused or one cannot cue. Run from Stopped MUST queue it before it runs the members, but only when their pause returned S_FALSE. Stop, IMediaFilter::Run, IMediaControl::StopWhenReady and seeks MUST NOT queue it, and the first two MUST cancel one still due.
**Verification**: Test

### MEDIA-STREAM-1 Pull delivery

**Rule**: IAsyncReader sources MUST connect through host filters and negotiate RGB32, RGB24, RGB565, RGB555, even-width UYVY, or PCM with guest renderers and host allocators. Guest delivery MUST use graph time on dedicated guest threads, one per guest audio renderer, feeding it paused or running with EndOfStream after its samples. Host-rendered audio MUST enter the shared mixer, and rewinding MUST restart decoding at the first packet of every container.
**Verification**: Test

### MEDIA-STREAM-2 Rejected push

**Rule**: System splitter input pins MUST reject Receive and ReceiveMultiple with `E_NOTIMPL` and a capability warning. ReceiveMultiple MUST zero a valid processed output and return `E_POINTER` for an invalid output.
**Verification**: Test

### MEDIA-STREAM-3 Audio lead and pause

**Rule**: Audio-only streams MUST decode about one second ahead, matching the quartz DirectSound renderer's buffer. A paused graph MUST pause its queued PCM, and resuming MUST shift that PCM by the paused time. Pausing from Stopped or Running MUST present the first picture at or after the position, which the stream then holds.
**Verification**: Test

### MEDIA-STREAM-4 Decoding off the execution thread

**Rule**: Each movie source MUST decode on a host thread of its own and answer every request exactly as decoding on the caller's thread would. Between requests it MAY decode and convert the next frames ahead. Production MUST wait for queued updates when a downstream renderer or mixer cannot accept more data.
**Verification**: Test

### MEDIA-STREAM-5 MPEG media types

**Rule**: Guest-created MPEG filters MUST enumerate and validate Windows' MPEG stream and decoded output formats, while Render's splitter MUST accept any decodable container without demuxing it. Splitter audio types MUST preserve MPEG frame header fields and offer payload, elementary payload, and MP3 formats when applicable. Media negotiation MUST validate explicit output formats and prioritize downstream types for wildcard requests.
**Verification**: Test

For MPEG-1 audio in a program stream, the splitter MUST derive the audio type from the first demuxed audio frame header. Splitter audio offers to guest pins MUST include a `WAVEFORMATEX` block.

### MEDIA-STREAM-6 Filter pin ownership

**Rule**: MPEG pins MUST count public references on their owning filter while retaining their own IUnknown identity. Pin enumerators MUST retain their filter and snapshot its pins until Reset. Pin enumerators MUST use the argument and cursor results below.
**Verification**: Test

| Operation | Result |
|---|---|
| Next of multiple pins with valid output and no fetched count | `E_INVALIDARG`, unchanged position |
| Skip beyond the remaining pins | `S_FALSE`, unchanged position |

### MEDIA-STREAM-7 MPEG decoder delivery

**Rule**: MPEG decoders MUST retain notified input allocators and negotiate output allocators with the downstream input. Output allocators MUST commit during Pause or Run and decommit during Stop. Decoder inputs MUST decode pushed samples, forward stream events, reject stopped delivery, and return `S_FALSE` during flushing.
**Verification**: Test

### MEDIA-STREAM-8 MPEG splitter streams

**Rule**: Direct MPEG splitter outputs MUST deliver compressed packets and end-of-stream while paused, using the selected segment positions. Splitter output seeking MUST expose media time, capability mask `0x37`, duration, positions, and a positive playback rate. IAMStreamSelect MUST describe each output's type, group, name, and pin identity.
**Verification**: Test

### MEDIA-STREAM-9 Streams without a clock

**Rule**: After SetSyncSource(NULL), a running video-only stream MUST present each picture without waiting for its time. GetCurrentPosition MUST report 0 while such a graph runs and the stop once it completes.
**Verification**: Test

### MEDIA-STREAM-10 Sample pool capacity

**Rule**: Host sample allocators MUST report the configured capacity for supported requests. Externally configured pools MUST allocate buffers on demand and reuse returned samples.
**Verification**: Test

### MEDIA-STREAM-11 Audio decoder drain

**Rule**: After audio decoder drain, DirectShow MUST hand the mixer one end marker after the last accepted PCM block, independently of video completion. A seek MUST reset this state.
**Verification**: Test

### MEDIA-STREAM-12 ASF audio timing

**Rule**: Decoded ASF WMA audio, including WMA Pro, MUST follow sample counts across missing timestamps and packet jitter within 100 ms. Larger discontinuities MUST establish a new anchor.
**Verification**: Test

### MEDIA-STREAM-13 Audio sample events

**Rule**: `IStreamSample::Update` on a running audio sample MUST clear a supplied event and return `MS_S_PENDING`. The event MUST be signalled once the sample is filled. At the end of the stream the call MUST return `MS_S_ENDOFSTREAM` and signal the event, and a stopped stream MUST leave it alone.
**Verification**: Test
**Basis**: Windows 11.

## Media Foundation playback

### MEDIA-MF-1 Session ownership

**Rule**: A session MUST play direct edges from one resolved byte stream to standard audio and video activations through the native graph. Topologies with custom transforms, sinks, mixers or presenters MUST use Wine processing on the same session interface. Replacing a topology MUST retire the old graph without removing the new video layer.
**Verification**: Test
**Basis**: Windows 11 (10.0.26300), [IMFMediaSession::SetTopology](https://learn.microsoft.com/en-us/windows/win32/api/mfidl/nf-mfidl-imfmediasession-settopology) and Wine 11 `dlls/mf/tests/mf.c`.

The resolver retains the original stream and supplies presentation descriptors. Host decoding reads it through IMFByteStream on a guest thread. This leaves source readers and custom topologies their original source.

### MEDIA-MF-2 Session commands and events

**Rule**: A session MUST serialize topology resolution, start, pause, stop and close, including commands received during resolution. Synchronous and asynchronous reads MUST share one event queue. Natural completion MUST report MEEndOfPresentation, MF_TOPOSTATUS_ENDED and MESessionEnded after playback drains (MEDIA-FAIL-3).
**Verification**: Test
**Basis**: Windows 11 (10.0.26300), [Topology status](https://learn.microsoft.com/en-us/windows/win32/api/mfapi/ne-mfapi-mf_topostatus) and [BeginGetEvent](https://learn.microsoft.com/en-us/windows/win32/api/mfobjects/nf-mfobjects-imfmediaeventgenerator-begingetevent).

The queue reports topology set before ready. Failed transitions report their matching session event with the failing status. Closing detaches the video layer and stops audio before MESessionClosed. Shutdown rejects further commands and waits for active event delivery before releasing the queue.

### MEDIA-MF-3 Clock and renderer services

**Rule**: The presentation clock MUST report MF_E_CLOCK_NO_TIME_SOURCE before start, follow the host graph, freeze on pause and seek in 100 ns units. Session volume controls MUST apply to its mixer stream. Standard video services MUST share EVR placement and snapshot behavior (MEDIA-VIDEO-17).
**Verification**: Test
**Basis**: Windows 11 (10.0.26300), [IMFMediaSession::Start](https://learn.microsoft.com/en-us/windows/win32/api/mfidl/nf-mfidl-imfmediasession-start) and Wine 11 `dlls/evr/tests/evr.c`.

Clock commands use the session command queue. Applications obtain the clock through GetClock and video or volume interfaces through GetService, while rate interfaces are also exposed directly on the session. Previously acquired interfaces follow the session when it switches to Wine.

## Windows Media decoder wrappers

### MEDIA-DMO-1 Decoder admission

**Rule**: DMO wrappers MUST publish input/output pins only after Init, using a built-in Windows Media decoder or an aggregated registered media object.
Wine decoder capability probes MUST succeed for available codecs before stream sequence headers are supplied; decoder opening MUST wait for the first sample.
**Verification**: Test

### MEDIA-DMO-2 Push ownership and preroll

**Rule**: Built-in DMO decoders MUST accept only host samples, while registered media objects MUST receive buffers wrapping upstream samples. Decoded video MUST follow graph time with one paused preroll frame. Decoded audio MUST reach connected guest renderers during preroll and playback, or use the shared mixer for host renderers.
**Verification**: Test

A flush MUST discard decoded samples from earlier deliveries.

### MEDIA-DMO-3 End-of-stream ordering

**Rule**: DMO EOS MUST drain the decoder before downstream forwarding. Audio-only completion MUST wait for queued PCM playback.
**Verification**: Test

### MEDIA-DMO-4 Upstream seeking and control

**Rule**: Connected DMO graphs MUST derive duration from upstream IMediaSeeking and forward seeks to that source. Pause and Run MUST invoke the upstream source last, and Stop MUST invoke it first.
**Verification**: Test

Before stopping a guest source that feeds a DMO, wake the host waits and begin flushing connected guest outputs so any blocked Receive can return. End this flush after the members stop.

### MEDIA-DMO-5 Wrapper identity and state

**Rule**: DMO wrappers MUST validate aggregation requests but retain their own controlling identity, exposing additional interfaces through the aggregated media object. Leaving Stopped MUST allocate streaming resources and commit connected output allocators, preserving Stopped when allocation fails. Stop MUST wait for active reception, decommit outputs, flush the media object, and free streaming resources.
**Verification**: Test

### MEDIA-DMO-6 Media object streaming

**Rule**: Registered DMOs MUST negotiate types through IMediaObject, including allocator sizes, alignment, and dynamic output types. Reception MUST translate timestamps and flags, drain incomplete connected outputs, and propagate downstream failures. EOS MUST drain once before flushing and forwarding, and flushing MUST reject samples until EndFlush resets EOS and flushes the media object.
**Verification**: Test

## Synchronous Windows Media reader

### MEDIA-WMV-1 Compressed samples

**Rule**: WMCreateSyncReader MUST deliver compressed samples with timestamps and clean-point flags, and reconstruct missing decoded WMA Pro timestamps by counting samples. Without Wine assembly, requests for decompressed output MUST return `E_NOTIMPL`. Builds without media support MUST fail reader creation.
**Verification**: Test

### MEDIA-WMV-2 Input and allocation

**Rule**: Synchronous readers MUST limit complete guest IStream input to 512 MiB. Stream and output allocators MUST remain separate, receive zero flags and timestamps, and own compressed and decoded buffers respectively. Once used, both allocator slots for that stream MUST reject changes, and allocation failure MUST return `NS_E_NO_MORE_SAMPLES`.
**Verification**: Test

### MEDIA-WMV-3 Output properties

**Rule**: Synchronous readers MUST number audio outputs before video and return independent output-property snapshots. Readers MUST enumerate PCM audio and RGB24 then RGB32 video with full source and target rectangles. Format negotiation MUST reject incompatible major types, unsupported video layouts, changed video dimensions, and audio channel expansion with Windows HRESULTs.
**Verification**: Test

### MEDIA-WMV-4 Reader arguments

**Rule**: `GetStreamSelected` and compressed-sample mode methods MUST return `E_INVALIDARG` for invalid stream numbers, and nonexistent profile stream numbers MUST return `NS_E_NO_STREAM`. Invalid selections MUST preserve the previous selection, and end-of-stream MUST preserve timestamps while reporting an explicitly requested stream number. Reading any stream MUST require an output number or stream number destination.
**Verification**: Test

### MEDIA-WMV-5 Header metadata

**Rule**: ASF duration MUST come from the header's play duration minus preroll, and compressed ASF video samples MUST report one-millisecond durations. Missing attributes MUST leave destinations unchanged, and `WM/VideoFrameRate` MUST return `ASF_E_NOTFOUND` when absent. Insufficient attribute buffers MUST update the required size without changing the attribute type or value.
**Verification**: Test

### MEDIA-WMV-6 Reader settings and identities

**Rule**: Synchronous readers MUST expose profile, header, language-list, packet-size, playlist-burn, and timecode interface identities. Output settings MUST follow Windows defaults and applicability for audio and video, retain assigned values, and return `E_UNEXPECTED` before opening.
**Verification**: Test

## Embedded video

### MEDIA-VIDEO-1 Window state

**Rule**: Connected built-in video renderers MUST preserve guest Owner, child styles, position, visibility, AutoShow, and cursor state. Invalid inputs MUST leave window state unchanged.
**Verification**: Test

### MEDIA-VIDEO-2 Geometry and outputs

**Rule**: Video interfaces MUST preserve independent source cropping and destination rectangles, border color, native dimensions, and actual frame time. All outputs MUST be validated before any write.
**Verification**: Test

### MEDIA-VIDEO-3 Snapshots and interface failure

**Rule**: Paused snapshots MUST return cropped RGB32 DIBs with checked capacity. Missing renderers MUST return `E_NOINTERFACE`, and disconnected renderers MUST return `VFW_E_NOT_CONNECTED`.
**Verification**: Test

### MEDIA-VIDEO-4 Independent composition

**Rule**: Video MUST update through the bounded frame mailbox independently of game Present while retaining an immutable game frame. GPU composition MUST avoid game-frame readback, and software rendering and explicit capture MUST use the same geometry. When no game surface has a published frame, video MUST compose over a blank base.
**Verification**: Test

### MEDIA-VIDEO-5 Layer retirement

**Rule**: Owner hiding or destruction, explicit hide or detach, and graph release MUST remove video and restore the retained game frame. Paused service MUST recheck geometry. Stop MUST retain the final image until hidden or detached.
**Verification**: Review — existing composition and window tests do not exercise every graph-driven owner and Stop transition through the presentation service.

### MEDIA-VIDEO-6 Window limits

**Rule**: Host video windows other than VMR windows, `IVideoWindow` fullscreen activation, and unsupported input-message forwarding MUST fail explicitly without altering embedded geometry.
**Verification**: Test

### MEDIA-VIDEO-7 Native video planes

**Rule**: With GPU rendering, decoded host pictures MUST use four reusable presentable buffers per stream: NV12 on Apple, NV21 on Android. Display MUST transfer each picture's presentable lease at most once. Guest pixels MUST use the stream matrix and range, converted on demand or ahead into the negotiated RGB layout.
**Verification**: Test

### MEDIA-VIDEO-8 VMR configuration and interfaces

**Rule**: VMR rendering mode MUST default to windowed and lock after its first explicit setting. Interfaces MUST follow the selected mode, and stream-count queries MUST fail before mixing is enabled.
**Verification**: Test

### MEDIA-VIDEO-9 VMR pins and enumeration

**Rule**: Mixing MUST publish the requested numbered input pins. VMR pins MUST share their filter's reference count, and pin enumerators MUST retain their filter. Enumerators MUST observe added pins after Reset.
**Verification**: Test

### MEDIA-VIDEO-10 VMR bitmap negotiation

**Rule**: VMR connection MUST interpret supported bitmap depths independently of subtype labels, while rejecting paletted RGB subtypes. QueryAccept MUST accept a null subtype with a video information format. A sample without a stop time MUST retain its start timestamp.
**Verification**: Test

### MEDIA-VIDEO-11 VMR readiness and paused samples

**Rule**: Connected VMR transitions MUST return S_FALSE before receiving a sample, and paused GetState MUST report an intermediate state. Paused Receive MUST publish and hold the first sample until Run, Stop, or flushing, including samples marked preroll. Flush completion MUST require a new sample, while end of stream MUST complete readiness.
**Verification**: Test

### MEDIA-VIDEO-12 VMR guest windows

**Rule**: Windowed VMR MUST own a guest USER window and honor its caption, styles, owner, geometry, visibility, and message forwarding. Graph startup MUST show windowed VMR windows only when AutoShow is enabled. Windowed and windowless rendering MUST use the existing video provider.
**Verification**: Test

### MEDIA-VIDEO-13 VMR video outputs

**Rule**: VMR basic-video getters MUST validate required outputs before checking connection. VMR snapshots MUST retain the last RGB32 image across playback states and preserve a supplied size when copying pixels.
**Verification**: Test

### MEDIA-VIDEO-14 Renderless VMR ownership

**Rule**: Renderless VMR MUST retain the guest allocator-presenter and DirectDraw device and allocate RGB32 surfaces during allocator configuration.
It MUST retain shared surfaces until the last input disconnects and MUST NOT publish frames through the host video provider.
Samples MUST populate those surfaces and invoke PrepareSurface followed by PresentImage with their timestamps.
**Verification**: Test

Withdrawn: MEDIA-VIDEO-15

### MEDIA-VIDEO-16 Enhanced Video Renderer

**Rule**: `CLSID_EnhancedVideoRenderer` MUST expose `IMFGetService`, `IEVRFilterConfig`, `IEVRFilterConfigEx`, and `IMFVideoRenderer` directly. `IMFVideoDisplayControl` and `IMFVideoMixerControl[2]` MUST come only from its services, as separate objects that may outlive the filter. Display configuration MUST persist across `AddFilter` and pin connection.
**Verification**: Test

### MEDIA-VIDEO-17 EVR placement

**Rule**: The EVR MUST show nothing before the application sets a destination rectangle, then keep the picture's proportions between black borders unless stretching is selected. Fullscreen MUST cover the whole canvas. `GetCurrentImage` MUST return the presented picture and borders at their size, or `MF_E_INVALIDREQUEST` before a run's first frame.
**Verification**: Test

### MEDIA-VIDEO-18 Custom EVR mixers and presenters

**Rule**: An EVR given a custom mixer or presenter MUST keep its identity and let Wine's EVR host those objects. Until a pin connects, `InitializeRenderer` MUST replace them, restoring default ones for null or refused objects. A custom presenter MUST be told when the filter starts, pauses, restarts and stops the clock.
**Verification**: Test

### MEDIA-VIDEO-19 YUV video input

**Rule**: Native VMR and EVR inputs MUST also accept YUY2, UYVY, NV12, YV12, AYUV and P010, with even sizes where chroma is subsampled. Conversion MUST follow the color information a `VIDEOINFOHEADER2` states. EVR substreams MUST refuse every type, because the native renderer does not mix them.
**Verification**: Test
