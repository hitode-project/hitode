# Host shells

ID prefix: HOST

This spec covers the host shells. It includes launcher overlay input, the game view, sessions, macOS lifecycle and packaging and host persistence. The Android player has its own spec, [android.md](android.md). `adv-shell` implements the shared parts, and `apps/adv-launcher` and `apps/adv-run` are the entry points. Devices, fonts and media have their own specs.

## Overlay input

### HOST-OVL-1 Overlay message

**Rule**: The overlay MUST publish its input state through `set_overlay_input` as regions, `modal`, `wantsKeyboard` and `visible`. Regions MUST be rectangles in webview logical pixels with a top-left origin. Messages with unknown fields MUST be rejected, and empty regions MUST be dropped.
**Applies to**: Launcher
**Verification**: Test

### HOST-OVL-2 Press routing

**Rule**: A press MUST go to the webview when it falls inside a region or the overlay is modal. Every other press MUST go to the game. Region edges MUST be half-open.
**Verification**: Test

On macOS the cursor follows the same regions. The host MUST restore the arrow as soon as the mouse is back over the game, and MUST NOT unhide a cursor the guest hid. WebKit ignores moves and skips cursor changes where `hitTest:` names another view, so the page cannot do it.

### HOST-OVL-3 Press capture

**Rule**: A press MUST keep its target until its release, even if a modal opens under it. A repeated press without a release MUST be routed again. A release without a known press MUST be routed by the regions.
**Verification**: Test

### HOST-OVL-4 Multiple pointers

**Rule**: Each pointer MUST be routed on its own.
**Verification**: Test

### HOST-OVL-5 Keyboard

**Rule**: Keyboard input MUST go to the webview when `wantsKeyboard` is set and to the game otherwise.
**Verification**: Test

### HOST-OVL-6 Exclusive outside the game

**Rule**: `OverlayState` MUST start exclusive, so the webview owns all input until a game view is shown. It MUST notify the native view only when the input state changes.
**Applies to**: Launcher
**Verification**: Test

### HOST-OVL-7 Pause without Esc

**Rule**: The overlay MUST NOT intercept Esc, because games use it. On macOS the application menu item Pause (⌘.) MUST send a `pause` event to the webview.
**Applies to**: Launcher
**Verification**: Review — the menu item lives in the Tauri setup, which no test runs.

### HOST-OVL-8 Game title bar

**Rule**: In windowed mode the game screen MUST show the game's title in an opaque title bar above the game. Full screen MUST hide the title bar and system menu bar until the pointer reaches the top edge. Leaving the game screen MUST restore the transparent title bar.
**Applies to**: Launcher, macOS
**Verification**: Review — AppKit title bars need a headed window, which no test runs.

The window MUST remain opaque. The title bar's pause button MUST send the same `pause` event. The overlay MUST NOT float a pause button over the game.

### HOST-OVL-9 Hidden overlay

**Rule**: On macOS the webview MUST be hidden over a running game while `visible` is false, and shown otherwise. The host MUST show it before emitting `pause` or a subtitle shortcut and when the game ends. Changes published before that event MUST NOT hide it again.
**Applies to**: Launcher, macOS
**Verification**: Test

`visible` is true while the overlay has a region, a modal layer or other content such as the FPS readout. A hidden WKWebView leaves the window's composition and runs no animation frames, so it cannot publish the change that would show it again.

### HOST-OVL-10 Original text subtitles

**Rule**: A live subtitle reader MUST distinguish GDI sources by drawing thread and font, and hook sources by registration, context and split value. It MUST emit each completed hook buffer, discard the old hook's sources when replaced and stop recording when unsubscribed. The overlay MUST receive only source kind, identifier, an opaque matching hint, Unicode text, the settling delay and the fast-forward state.
**Applies to**: Launcher
**Verification**: Test

The execution owner reads the foreground process's live records (WINE-UNIX-8). Changing foreground processes resets the reader and removes the old process's probes. A subscription opened during startup attaches the automatic provider on the first presented frame. An invalid replacement leaves the current hook in place. Automatic probes take priority at a shared address. A conflicting manual request leaves the previous manual hook in place. Replacing a registration clears its partial text even if the identifier is reused. The overlay registers a distinct reading listener before enabling each subscription. Late batches from a previous subscription cannot reach the new reader. Subscription changes and manual hook changes take effect in order. Each subscription starts with fresh direct readings. Each hook source appends decoded characters and strings in arrival order, including repetitions. Two single-byte hits forming a double-byte character decode together. A full string longer than one UTF-16 unit adds a trailing newline. The reader emits the buffer when silence exceeds the selected merge delay or the buffer exceeds 3,000 UTF-16 units. The delay defaults to 500 ms and is stored locally per game. Changes apply on the next hook hit without resetting sources. It preserves control characters, including embedded NULs, and skips empty buffers. GDI sources emit only changed text. The overlay receives one batch per slice with ready readings ordered by each source's last observation. The reader keeps the 128 most recently observed sources. The overlay may show the source's engine name. A matching hint combines the hook name, image-relative site when available and low context and split words, or the GDI face and height. Source hints use fixed SipHash-1-3 with zero keys, little-endian numbers and terminated UTF-8 strings. A saved choice requires unique matches. While any match is missing or ambiguous, automatic selection cannot substitute another source. A group joins selected sources in player order within 150 ms of the latest burst start. Prefix extensions arriving before settling keep their burst start. Source preview and optional cleanup do not issue translation requests during selection. The translation boundary takes owned Unicode readings and never needs access to guest memory.

A native text selection holds the displayed original and translation while the reader and translation stream continue. Clearing the selection shows the latest text. Only selections within the original offer launcher translation and vocabulary actions. The native menu receives action identifiers and localized titles. The overlay owns the selected text and resolves the action against the current selection. Controller selection and hosts without an extensible menu use overlay actions. On the unlocked bar a touch drag before a long press moves the bar, and a drag on the resize grip scales it. Locking always disables dragging and resizing. The default locked mode clears the selection and limits interactive regions to the two side buttons. With selection enabled while locked, the text and translation actions stay interactive.

### HOST-OVL-11 Subtitle translation

**Rule**: Automatic translation MUST require in-game or saved game-specific consent for this provider connection and translate only settled readings using player vocabulary and bounded context. New readings MUST supersede unsent requests, and the HUD MUST show updates only for its current request. Only complete results MAY be reused, within one game session and configuration.
**Applies to**: Launcher
**Verification**: Test

The local reader switch and position override persist per game. Automatic translation starts off unless the player explicitly authorized future sessions for this game and saved provider configuration. That permission stays on this device. A connection is the profile's protocol, endpoint, key and model. Automatic source selection checks each reading, including updates from the same source. Japanese hooks and punctuated Japanese GDI readings qualify as candidates. Established hook candidates retain punctuation reactions and short mixed-script dialogue. An unpunctuated GDI caption alone requires player selection before automatic translation. During initial detection, conflicting candidates pause automatic translation while they coexist. Matching draws within 150 ms count as one after Unicode, spacing and punctuation normalization. When one candidate repeats every glyph of another after normalization, automatic selection prefers the original reading. After three settled lines, the reader keeps the established source active when another appears. A suggested source is preselected for confirmation. Unconfirmed previews neither replace a saved choice nor trigger translation. A unique match for each saved source bypasses confirmation. It skips GDI batches with multiple menu accelerators. Within 150 ms it favors a punctuated reading over an unfinished one and rejects shorter subsequences from other hooks. The source picker retains the original readings. All three filters default to enabled unless the player has saved a selection. Filters derive display and translation text from the original reading. Disabling them restores the current reading without waiting for another hook hit. The repeat filter also removes duplicate speaker names after a doubled multi-character Han name before a Japanese quotation on that source. A completed hook buffer needs no further settling delay. GDI readings wait 500 ms before automatic translation. History keeps quick replies before translation settles. Prefix extensions before settling and same-source replacements within a 150 ms burst share a history entry. The target follows the app language unless the player enters a language. The overlay submits the resolved target and its merged tables together. Game entries override inherited global entries. Holding Ctrl or hiding the bar suspends automatic requests and cancels pending automatic work. Capture and history continue. Resuming considers only the current reading. The system message includes the target in the default or custom prompt and keeps the full term and character-name tables in a stable order.

Each request appends the current reading after the previous user and assistant turns. The player can select a limit of 0–16 pairs (default 4) within 4 KiB of UTF-8 dialogue. Zero omits history. On overflow the launcher keeps the newest whole pairs fitting half the turn limit (rounded up) and 2 KiB. Local hits, cancelled work and incomplete responses do not append turns. Changing the resolved target, vocabulary or translation configuration clears both the conversation and cached results.

The overlay registers the translation listener before submitting text. It orders submissions, cancellations and context clears by command acknowledgement, independently of network completion. A cancelled request cannot commit a result to the cache or conversation. When a new line replaces a request already sent for a line in the history, that request finishes without previews. Its result fills the history entry and takes the line's place in dialogue order in the conversation. At most four such requests remain, and the oldest is cancelled first. Every request ends with one final update, also when it is cancelled, so a history entry shows whether its request is still running. Requests to loopback and private network addresses are always cancelled, because a local model often serves one request at a time.

An explicit retry bypasses local reuse and omits the current text from its own context. Translating a history entry or a text selection neither reads nor updates the live conversation. A history entry carries the translated lines before it that were made for the same target, within the player's context limit and 4 KiB. Lines translated before the context was cleared or the connection changed are left out. A selection carries the whole line it was taken from, and that line's translation if the context limit is not zero. The session retains at most 64 previous display lines separately from the local result cache. Clearing context cancels pending work and clears the conversation and results.

Translation and cloud save credentials share device-backed storage. On first read the launcher validates legacy JSON and verifies an encryption round trip before replacing it atomically. Private plaintext storage remains available when system protection fails, with a notice in settings. A failed unlock returns an error and leaves the protected file intact.

The native launcher requires fresh device owner authentication before showing, copying or exporting saved translation keys. It checks the selected profile and revision after authentication. Only an explicit reveal returns a plaintext key to the webview, for up to 15 seconds or until focus changes. Copy uses the native clipboard. Password-protected provider transfers use Argon2id and XChaCha20-Poly1305 with a separate domain from cloud bundles. Import assigns fresh identifiers and commits all profiles together without replacing existing credentials.

The native launcher keeps API keys out of settings responses and scopes each key to a profile, protocol and endpoint. Changing a connection or switching providers requires renewed activation of automatic translation. Other profile settings keep it. The overlay then offers activation in one step. Resuming at the same protocol and endpoint restores the game's permission for later sessions. Plain HTTP beyond loopback requires explicit per-endpoint consent and a literal private IPv4 or unique local IPv6 address. Imports do not grant consent. Authentication and payment errors stop automatic requests and keep the player's permission. The player resumes with or without changing the profile. Rate limiting defers subsequent dispatches. Requests sent before a limit neither extend the backoff step nor clear it. A named unsupported reasoning or stream usage option may be omitted and retried once per option after HTTP 400 or 422. Only successful fallbacks are remembered. Session usage counts actual translation attempts and reported tokens independently of the result cache. A connection test sends only a fixed sample with built-in instructions. Model discovery uses authenticated GET requests to the configured models endpoint without prompts or readings. Only model identifiers cross into the overlay. Each profile stores reasoning effort and an optional output token limit. Provider default omits the effort parameter. Prompt expansion substitutes target, terms and names once without evaluating placeholders in vocabulary entries. OpenAI Chat Completions, Gemini GenerateContent and Claude Messages send only visible assistant text to the requesting window. Reasoning blocks, refusals and truncated responses never enter the translation history. Errors carry a code without service messages, URLs or subtitle text.

### HOST-OVL-12 Dictionary lookup

**Rule**: A lookup MUST list the longest word at the tapped character first and match inflected forms only by the entry's word class. An import MUST accept only Yomitan format version 3 within fixed size limits, and a failed import MUST leave the installed dictionaries unchanged. The overlay MUST receive definitions only as text and a fixed set of plain elements without attributes.
**Applies to**: Launcher
**Verification**: Test

An archive is untrusted input. The import unpacks one bank at a time and writes one file per dictionary, with compressed entries and sorted keys. An archive with the title of an installed dictionary replaces it. The launcher keeps only the first key of each page in memory. It reads the rest from the file, which leaves the memory to the running game. Lookups never use the network.

A lookup covers up to 24 characters and stops at punctuation, but continues over a line break. It also tries katakana as hiragana. Forms that need fewer rules come first, then the order of import, then the score of the entry. Spellings with the same reading and definitions share one entry. Links, images, scripts and styles in definitions are dropped, and an image leaves its description.

The displayed line stays in place while a lookup is open. The overlay is modal then, so a tap outside closes the lookup without reaching the game. A tap that clears a selection looks nothing up. The lookup switch is on by default and takes effect once a dictionary is installed. It then shows the original text even with only the translation enabled, and a locked bar takes taps.

### HOST-OVL-13 Anki cards

**Rule**: Anki cards MUST start off, and a card MUST be added only when the player asks for it. It MUST quote the line with the word marked and carry every text as escaped HTML. A word that Anki already has under the launcher's note type MUST NOT be added again, and the overlay MUST say so.
**Applies to**: Launcher, macOS and Android
**Verification**: Test — adding through AnkiDroid also requires device review.

On Windows and macOS the launcher uses the AnkiConnect add-on at its default address, `127.0.0.1:8765`, without a proxy. On Android it uses AnkiDroid's content provider, and turning cards on asks for AnkiDroid's permission. Both get the same note type, `Hitode`, which the first card creates along with the deck. The launcher never changes an existing note type, so the player can restyle it.

Windows uses the same dictionary and note type for pasted lines and also accepts a saved glossary entry as the marked word and its translation. Neither has a game frame. The player chooses the entry and requests the card. Dictionaries, decks, cards and review progress stay outside save sync.

A card holds the word, reading, pitch accent, definitions of the first dictionary that has the word, line, translation, game name and a screenshot. The screenshot is the game's frame without the overlay, as a JPEG with a longest edge of up to 1280 pixels. Only the current line gets one, because for an older line the frame shows a later scene. A card is still added if the screenshot fails. Errors carry a code without the text of the card.

## Game view

### HOST-VIEW-1 Drawable size and letterbox

**Rule**: The native frame size MUST use physical pixels: content points multiplied by `backingScaleFactor` on macOS. Native GPU presentation MUST default to preserving aspect ratio and black bars, using sharp-bilinear sampling unless the host selects an upscaler or display style. Pointer positions MUST map back through the same letterbox.
**Verification**: Test

The planner MUST choose fit, integer, stretch or custom placement. The compositor MUST own the black letterbox. Pointer mapping MUST use the exact rectangle returned by presentation feedback.
Resizing a visible view MUST redraw retained content without waiting for a guest frame. Repeated redraws on a static frame MUST reuse the unresampled source without compounding resampling or repeating super-resolution. The display MUST use the next guest frame to replace the whole resampled output.

### HOST-VIEW-3 One composition path

**Rule**: Video MUST share the base frame's geometry and filter policy. CPU video composition MUST run only for captures and guest pixel requests. Composition MUST preserve encoded colors, write opaque alpha and keep the letterbox black.
**Verification**: Test

The planner MUST select video layers or canvas composition, preserve fractional source crops, and draw each video's border below its picture. Cursor feedback MUST preserve video ordering, hide-cursor flags and occlusion; requested captures and debugger pixel gates MUST read the owner's last presented composition.

### HOST-VIEW-4 GPU ownership

**Rule**: The UI MUST create the device and layer compositor, while the GPU owner MUST encode stages and submit frames.
**Applies to**: macOS
**Verification**: Review — the thread affinity of AppKit callbacks is not observable in a test.

Settings and compositor notifications MUST poke the owner even without guest commands.

### HOST-VIEW-5 Key translation

**Rule**: Physical and overlay keys MUST be delivered as US virtual keys with set 1 scan codes, with distinct scan codes per key. Key messages MUST follow the Win32 `lParam` layout.
**Verification**: Test

### HOST-VIEW-6 Embedded window sizing

**Rule**: A windowed game container MUST fit the content area to the game canvas aspect ratio when mounting or changing canvas dimensions. Removing a windowed game MUST restore the previous window frame. Full-screen presentation MUST retain aspect-preserving letterboxing.
**Applies to**: macOS
**Verification**: Test

### HOST-VIEW-7 Spatial upscaling

**Rule**: Selected upscalers MUST process the composed game frame on the host GPU without modifying guest pixels. Software, GPU and sub-720p video inputs MUST share the same filter. Native-size, downscaled and 720p or larger video frames MUST bypass super-resolution.
**Verification**: Test

Models whose upstream source declares FP16 compute in half precision when the GPU offers shader f16. Otherwise their passes run in single precision with the same f16-rounded weights. Before a half-precision model is shown, it runs once against its single-precision form on a small canvas. If half-precision compilation fails or any channel differs by more than 8/255, the device computes every model in single precision.

Optimized kernels MUST retain the selected model, weights and arithmetic precision. Final 8-bit display channels MUST differ by at most 2/255 from the unfused model. Adjacent layers share quantized workgroup storage; no intermediate tensor precision is discarded. Devices offering half-precision 8×8 cooperative matrices use tiled RGB input convolutions for Anime4K and k7; their Metal backend uses SIMD-group matrices. CuNNy keeps its vector input convolution and 8-bit intermediate storage, fusing only the final intermediate pair. ArtCNN keeps its FP32 graph.

### HOST-VIEW-8 Upscaling preferences

**Rule**: The launcher MUST persist a global upscaling choice and per-game overrides, including an explicit off choice. Games without overrides MUST inherit the global choice. Changes during play MUST apply without restarting the guest.
**Applies to**: Launcher, macOS
**Verification**: Review — persistence and live switching require the launcher webview and a running native game session.

## Session

### HOST-VIEW-9 Compositor scaling

**Rule**: Compositor capabilities and display settings MUST select direct scaling or a damage-limited output pass on every platform. Scaling without upscaling or display styles MUST preserve sharp-bilinear sampling over the compositor's black base.
**Verification**: Test

Output rectangles MUST stay disjoint and aligned to the output tile grid when coarsened to the rectangle limit. The outermost tiles stop at the image edges.

The executor MUST use one render pass per target, including every composed video draw. Its recorder MUST hold pass counts and supported GPU timestamps.

### HOST-VIEW-10 Damage-limited upscaling

**Rule**: Upscaling MUST match a whole-frame run bitwise while limiting model work to cells reached by changed input cells. Each pass MUST read only values computed in the same run or left valid by earlier runs. GPU filters MUST compact producer-damage lists into indirect dispatches without CPU readback.
**Verification**: Test

Producer damage S covers every changed pixel in 8×8 input cells. Two inputs alternate: composition writes the older one over this change and the last, so each holds a whole encoded frame. Conservative damage is refined by comparing S against the newer input, which stamps changed cells with the encode's epoch and forms Δ; exact software damage seeds Δ from S. Rebuilds initialize the whole input; unknown damage and composed video use whole-frame S. Whole-canvas changes walk every cell instead of listing them.

One bookkeeping dispatch per encode covers the 128-pixel tiles this change or the last reaches. Each tile reads Δ and the validity the last encode left over itself and a halo of the workgroup-rounded reach. It writes only its interior. A tile whose margin meets no Δ selects nothing and carries its validity over. The last pass computes output cells whose field meets Δ and that no offset copies (HOST-VIEW-13). Every earlier pass computes the cells meeting those cells' need, grown in pixels by each later reader's radius, that hold no exact result; a cell's outer pixels may stay inexact. Affected cells lose validity. A computed cell becomes valid only where every producer cell it read was valid. Shared tensor storage holds no valid results for selection, and a pass's writes invalidate the cells of passes sharing its storage. Lists compact into indirect dispatches of at most 65535 workgroups per slice. Empty Δ launches no model workgroups; empty S encodes nothing. Reported pixel counts remain an upper bound.

A 3×3 convolution reaches one input pixel. A linear tensor sample reaches one texel, including samples aimed at texel centers; other pointwise operations have no reach. Reach follows the tensors each pass reads, so passes of one layer count once; the final layer's bilinear sample of the input reaches one pixel beside that chain. Fused passes retain the sum of their layer radii. Each earlier pass covers what later readers need of its tensors, in pixels, plus its radius; workgroup rounding enters only the tile halo.

Linear samples load texels and weigh them by phases snapped to 1/256, so equal phases weigh alike at every position. Integer translations then preserve interior output bits in every form on every backend.

| Frame source | Damage since the last upscaled frame |
|---|---|
| Software | The snapshot's damage, when the previous consumed frame was upscaled and de-dithering is off |
| D3D9 rotating Present | Union of the recorded changes of each publication since the last upscaled one |
| D3D9 copy Present, a switch between publication sources, more than eight publications, or a skipped frame | Unknown |

### HOST-VIEW-11 Shared display targets

**Rule**: Display targets MUST use presentable pools shared with the platform compositor. Layers MUST receive frames after GPU completion and retain them until the system compositor releases their surfaces. Direct presentation MUST preserve opaque RGB, color space, scaling and frame cadence.
**Verification**: Test

Each planner pool MUST use indexed leases from one presentable pool in the backend's native color format. Compositor detach and rebuild MUST preserve the same base and video leases without drawing, and releases MUST order pool reuse after their fences; completion notifications MUST wake the owner without polling.

### HOST-VIEW-12 Debug damage overlay

**Rule**: Debugger damage visualization MUST mark producer damage and recomputed upscale output in physical view coordinates. Diagnostic presentation MUST preserve normal picture layers, retained content, damage, upscale work and content statistics. Disabled visualization MUST preserve ordinary plans, pixels, leases, pacing and GPU work.
**Verification**: Test

`damage on|off` applies at the next presented frame without changing guest execution. Pink marks presented-record damage, including merged publications and whole-frame invalidation, united with changed video rectangles. Blue marks the last upscale pass's compacted output cells. Marks map through placement, scaling and rotation. Outside macOS, green marks GPU input delta, stripes distinguish overlap, and histories fade over eight presented frames.

On macOS, a solid pink contour and dashed blue contour mark the affected areas without filling the picture. Blue shading is confined to the edge. On each present, marks use elapsed time: hold for 150 ms, then fade for 150 ms; continued updates renew the hold. The launcher replaces the FPS badge with one HUD for the same pink and blue areas as fractions of the canvas. The readout samples at most once per 250 ms and reads back only the aggregate upscale area asynchronously; no damage mask is read back.

A transparent host layer places the tints above the normal picture and video layers. Base and video layers, retained images, damage, buffer reuse, captures, redraws and content counters keep their ordinary path. Diagnostic resources are allocated on first use and discarded when disabled; outstanding host-image leases remain valid until release.

### HOST-VIEW-13 Verified reconstruction

**Rule**: An output cell MAY copy the previous output at twice an offset only when its whole field matches the previous input at that offset. The field MUST stay clear of canvas borders the offset crosses, and its source cells MUST be exact. Candidates MUST cost work, never pixels.
**Verification**: Test

Only changes covering an eighth of the canvas's cells or more seek offsets. Each such encode holds at most eight offset hypotheses. They are zero, the offsets that copied a cell in the last encode, and up to four offsets with two votes or more. Votes come from anchors. An 8×8 cell's anchor is its unique least hash of 4×4 pixel windows; flat areas, lines and periodic texture have none. Cells whose windows meet S recompute their anchors and look them up in an index of the previous input's anchors. Encodes seeking no offsets instead drop the anchors of cells whose windows meet Δ. Without exact damage, the same pass finds the changed cells of S, and a cell whose window pixels all match keeps its anchor. An index entry counts only while the cell holding it still anchors there, so collisions and overwrites lose votes but never cast wrong ones. An anchor whose lookup validates votes for its offset and records the vote on its cell. Bookkeeping commits new anchors after every lookup. One workgroup chooses each encode's hypotheses.

Compare verifies each hypothesis pixel by pixel over its domain. A nonzero hypothesis's domain is the cells sharing an output field with both S and a cell voting for it. Outside its domain a hypothesis does not match, so domains bound work without changing which copies are exact. An affected output cell copies under the first hypothesis that matched every source cell its field meets. Along an axis the offset does not move, clamped samples move with the content, so the field may meet that border. Gather reads copied cells from the previous output into scratch before any pass writes the output, and scatter writes them back. Copied cells leave their tensors invalid. Work per hypothesis grows with its votes, so scattered votes in fades cost little.

### HOST-VIEW-14 Game picture filters

**Rule**: Adaptive de-dithering MUST blend low-contrast checkerboards before scaling and preserve isolated one-pixel strokes. Display styles MUST affect only the final picture, preserving the unfiltered canvas for redraws and captures. Partial updates MUST match whole-frame rendering.
**Verification**: Test

De-dithering expands source damage by two pixels before model and output damage propagation. The model compares the filtered inputs. CRT and LCD grids use physical viewport pixels, with CRT scanlines following the original canvas rows. Warm paper changes color without a grid. Video that bypasses super-resolution due to its resolution bypasses both filters.

### HOST-SES-1 Embedding

**Rule**: Embedded sessions MUST use the shared shell execution and background services. A session MUST NOT take over the host `NSApplication` delegate or the host window.
**Applies to**: macOS
**Verification**: Review — no test can start AppKit on the main thread.

### HOST-SES-12 Player execution lifetime

**Rule**: The player MUST run at most one Wine session on its persistent execution owner and block without polling while idle. Off the UI thread before startup, it MUST prepare all Wine names, startup files and identity tables without falling back to the built-in stack. Preparation MUST validate every compressed stream before publishing the installation's ready marker.
**Verification**: Test

Streams of the bundled Wine are decoded completely. Those of a downloaded Win64 half are checked against the digests that its archive lists.

### HOST-SES-15 Deferred Wine files

**Rule**: Deferred Wine files MUST retain length and identity across prefix aliases and return to sparse storage after failed publication. The player MUST verify block and file contents before granting read access and prepare files before opens permitting data, permission or ownership changes. Cache reclamation MUST spare the startup set and MUST NOT run while a session uses the installation.
**Verification**: Test

This covers the bundled Wine and the downloaded Win64 half (HOST-LIB-17), each with a size limit of its own. Reclamation also spares verified files that the guest marked read-only, and preparation replaces damaged ones. Both limits are higher while the Win64 half is installed.

### HOST-SES-16 Wine module history

**Rule**: The player MUST record the finished session's module usage in memory before the next launch. Background saves MUST NOT change active tracking or overwrite newer history with older observations.
**Verification**: Test

### HOST-SES-13 Interactive scheduling

**Rule**: The execution owner, the GPU owner and guest computation workers MUST request user-interactive QoS on Apple hosts, in headless runs too. On Android they MUST use nice −2, −4 and −2.
Android MUST keep every such live thread in the performance hint session. Compilation workers MUST run below them. Apple bundles MUST declare the games category and Game Mode support.
**Applies to**: macOS, iOS, Android
**Verification**: Test — registration and the Apple QoS class; Android priorities also require device review.

Default-class background work can otherwise occupy every performance core and leave the execution owner on an efficiency core.

### HOST-SES-2 Wakeups

**Rule**: Real input MUST wake guest execution. Repaints and telemetry MUST NOT wake it. The tick deadline MUST be armed only for a pending refresh of a visible view.
**Verification**: Test

### HOST-SES-3 Input capacity

**Rule**: Saturated telemetry MUST NOT consume the capacity reserved for input, and dropped telemetry MUST be counted. Menu events MUST coalesce and use the existing input channel.
**Verification**: Test

### HOST-SES-4 Posted text

**Rule**: `post_text` MUST deliver text through the session input channel and MUST return the count the guest accepted.
**Verification**: Test

### HOST-SES-5 Finish callback

**Rule**: The finish callback MUST run once, on the main thread, with `Finished { exit_code, summary }`. It MUST wait for session execution, background services, guest files, and registry finalization.
**Applies to**: macOS
**Verification**: Review — no test can run the AppKit main loop.

### HOST-SES-6 Launcher game lifecycle

**Rule**: `start_game` MUST mount the game view on the main thread and MUST create at most one session. When the game ends, the launcher MUST remove the view and emit `game_finished` with the exit code or error and the summary.
**Applies to**: Launcher
**Verification**: Review — `game.rs` drives AppKit and has no tests.

### HOST-SES-7 Launcher pause

**Rule**: A paused session MUST NOT run guest code, MUST freeze guest time and MUST suspend audio output until it resumes. A close request MUST resume the session first so the guest can answer. System sleep MUST still suspend only audio output.
**Applies to**: Launcher, macOS
**Verification**: Test

### HOST-SES-14 Screenshots

**Rule**: A screenshot MUST hold the game's latest frame as the game drew it, without the overlay or touch controls. It MUST work while the session is paused. It MUST be saved in that game's screenshot folder, which storage management measures, opens and deletes.
**Applies to**: Launcher
**Verification**: Test

The folders sit in `screenshots/<game id>` of the app data directory, or `Documents/Screenshots` on iOS so the Files app shows them. Android's Files app reaches them through the provider's screenshots root. A game's files page and Settings' screenshots page open or delete screenshot folders. The storage summary counts them, and a removed game's folder is listed as unlinked. The quick radial's ↗ slot, the pause menu, a bound controller button and a controller's share button take one. On Apple devices the system's capture gesture is turned off for that button. Android reports it as `KEYCODE_MEDIA_RECORD` where the key layout maps it. A notice at the top says whether it worked.

## Desktop game library

### HOST-SES-8 Presentation rate
**Rule**: Displays faster than 60 Hz MUST cap average presentation at 60 Hz, using fixed whole-multiple vsync steps within 1% and nearest-vsync rational snapping otherwise. Software frames rely on DEV-FRAME-8 boundaries for this cap. Slower displays MUST cap presentation at their own rate.
**Applies to**: macOS, Android
**Verification**: Test

On integer multiples of 60 Hz, presentation counts strictly every whole-multiple vsync to stay at 60 Hz. On non-integer rates above 60 Hz, snapping the rational 60 Hz cadence to the nearest host vsync aligns with GFX-PACE-1 without repaying missed frames. When the host display period is unknown, presentation enforces at least 90% of 1/60 s between counted refreshes to avoid 120 Hz boundary jitter.

### HOST-SES-10 Submit before refresh
**Rule**: Published frames MUST schedule upload, scaling and presentation outside guest execution as soon as the presentation cap permits. Display links MUST publish refresh timing without gating submission or running without pending content. Hosts without display links MUST retain deadline timers.

The executor MUST keep at most two unlatched transactions and one newest held frame. Replacing a held frame MUST merge its damage and retire its software, swap and video resources after their reads. Latch notifications MUST submit the held frame without a timer.
**Verification**: Test

### HOST-SES-11 Requested display rate
**Rule**: Apple display links and the Android base layer MUST request 60 Hz once, when created. The request MUST NOT follow publication cadence.
**Verification**: Review — the request is a platform call with no observable result off device.

The request is the presentation cap of HOST-SES-8, not an estimate of the guest's rate. A cadence estimate under load moves every few frames: SurfaceControl honors each value, and the display switches refresh rate on every change. A layer that posts nothing lets its request lapse, so the display still idles.

Android MUST issue that one-time 60 Hz request through runtime-resolved `ASurfaceTransaction_setFrameRate` on the SurfaceControl base layer using `ANATIVEWINDOW_FRAME_RATE_COMPATIBILITY_FIXED_SOURCE`.

### HOST-LIB-1 Storage and removal
**Rule**: The version 1 library MUST use camelCase fields in `<app_data_dir>/library.json`, atomically replaced through `library.json.tmp`, and retain local-date `daily` totals permanently. Corrupt files MUST be renamed to `library.json.bad-<unix ms>` and logged, then startup MUST use an empty library. Removal MUST leave game files and saves intact, and old libraries lacking `daily` MUST backfill sessions once.
**Applies to**: Launcher, desktop and Android
**Verification**: Test

Removing a game with play history or saves archives it under `records`, keeping its `daily` totals and cached cover.

An empty folder means unlinked. Linking MUST validate the executable and preserve the game ID and history. Batch linking MUST apply the confirmed selection atomically.

### HOST-LIB-10 Library order
**Rule**: The order of `games` in `library.json` MUST be the launcher's custom order. `library_reorder` MUST accept only a list naming every game exactly once and MUST otherwise leave the order unchanged. Games added later MUST be appended.
**Applies to**: Launcher, desktop and Android
**Verification**: Test

### HOST-LIB-11 Registry file discovery
**Rule**: Folder inspection MUST list top-level `.bat`, `.cmd` and `.reg` files case-insensitively. Ordering MUST place registry-named scripts before registry `.reg` files and other entries.
**Applies to**: Launcher
**Verification**: Test

### HOST-LIB-2 Executable candidates
**Rule**: Top-level `.exe` candidates, all listed in scan results, MUST use case-insensitive extensions, decreasing size, automatic code pages and Machine mappings `0x14c=x86`, `0x8664=x64`, otherwise `other`. Suggestion MUST return the largest supported program or null, excluding `setup*`, `install*`, `unins*`, `config*`, `unitycrashhandler*` stems, NSIS and mostly-appended-payload packages, and console programs. Candidate and scan `inLibrary` MUST match canonical folder and case-insensitive exe, while inspection-level `inLibrary` MUST match any entry in the folder.
**Applies to**: Launcher, desktop and Android
**Verification**: Test

Windows native imports, scans, linking and launches MUST leave architecture support to the Windows loader. Other hosts MUST support x86 and x64 programs, whether or not the components these need are installed (HOST-LIB-17, HOST-LIB-18). They MUST suggest an x64 program only when no x86 one qualifies.

A scan MUST visit visible subdirectories up to the selected depth, even if an ancestor has executable candidates.

### HOST-LIB-16 Windows native sessions
**Rule**: Native launches MUST resolve a regular top-level executable in its registered folder. Only one session MAY own game tracking at once. Only an installed x86 main program MAY launch through Locale Emulator.
**Applies to**: Launcher, Windows
**Verification**: Test

Use ordinary Win32 paths for native commands, working directories and shortcut targets when the path fits below MAX_PATH and all components retain their meaning. Keep canonical paths for containment and process tracking. Desktop shortcuts MUST pass only --launch and a registered, installed game ID to Hitode. Profile discovery reads only the selected tool’s adjacent configuration and never starts it. An auxiliary program MUST retain the registered main program's save identity. A launch tracked by a Windows job MUST wait for game-folder descendants even when their intermediate launcher exits first. After a successful launch from Hitode, the visible manager minimizes until the tracked game processes have exited. Restore only the same, still-minimized window. External launches and failed starts leave the manager alone.

External tool paths stay on this PC. Automatic discovery MUST check only the Explorer context menu registration and validate `LEProc.exe` beside the registered handler. Removing the path MUST suppress discovery until manual selection. Without a shared path, the Windows encoding row offers that selection. Otherwise it shows the standard encoding choices plus non-preset profiles from `LEConfig.xml`. Game settings also expose per-game Locale Emulator overrides: automatic, off, a profile or a custom GUID. Hitode MAY append missing Japanese (932), Simplified Chinese (936) and Traditional Chinese (950) preset profiles to `LEConfig.xml` without modifying existing entries. An x86 main program MUST launch directly without a tool path, when turned off, or in auto mode when its code page matches `GetACP()`. Otherwise it MUST use an explicit valid profile GUID when set. Without one, it uses the matching preset profile, the first matching location or the tool default. Japanese locations map to 932, Simplified Chinese to 936 and Traditional Chinese to 950. An explicit profile, enable or per-program path forces Locale Emulator even on a matching system code page. Preset insertion MUST preserve existing GUIDs and their case, avoid collisions and leave invalid configurations unchanged. Automatic selection MUST recheck a missing executable against the registration unless discovery was dismissed. Explicit encoding and profile choices MUST clear stale per-program tool paths. LunaTranslator and Magpie run on request or after a main game starts, including detected external sessions. Each of these two tools has an independent automatic start switch, initially off, and a per-game override. Use only registered executables without arguments, skip tools already running in this player session and never count their lifetime as play time.

### HOST-LIB-15 Windows companion
**Rule**: External sessions MUST match a registered executable by canonical path, and exiting Hitode MUST leave native games running. Closing the manager with background service enabled MUST leave tracking and synchronizing available. Tray sync requests received during play MAY be combined and MUST run when the activity lease becomes available.
**Applies to**: Launcher, Windows
**Verification**: Test

The launcher MUST treat a running native session as active even while the library is visible. The tray MUST show read-only sync status and report manual sync results when notifications are enabled. Recent games MUST offer at most three played, installed games without adult flags, newest first, using shortcut launch checks. The Windows tray menu keeps a fixed **Saves & sync** entry. The tooltip can show both game activity and pending transfers without revealing a game title or file path. Toast text MUST also omit titles and paths. Activation opens the affected game’s Saves page, falling back to Saves & sync if the game is gone.

### HOST-LIB-3 Launch and play sessions
**Rule**: `start_game` MUST resolve the id's executable, code page and independent `<app_data_dir>/games/<id>` directory. Completion MUST update `lastPlayed` and persist nullable `lastRun` with end time, summary and any error. The library MUST be saved before emitting `game_finished`, whose exit and error payloads MUST include `gameId`.
**Applies to**: Launcher, macOS
**Verification**: Test

### HOST-LIB-9 Missing modules
**Rule**: A program that ends with `STATUS_DLL_NOT_FOUND` MUST fail its launch with the first module in its static import closure that is missing. The closure MUST follow modules beside the program, and the launcher MUST word the error for the player. When a known redistributable supplies that module, the launcher MUST offer one-step installation into `syswow64` without overwriting Wine CRT modules.
**Applies to**: Launcher, macOS
**Verification**: Test

A program whose image has a CLR header MUST fail before it starts with `missing_component:wine-mono` while its session would find no Wine Mono. Any other non-zero zero-frame exit caused by the unbundled `.NET` runtime MUST fail with `missing_dll:mscoree.dll`. Both offer Wine Mono (HOST-LIB-17). After an installation the launcher MUST start the program that failed, which need not be the game's main one.

### HOST-LIB-4 Stop game
**Rule**: `stop_game` MUST request normal session closure, and force closure only when the game screen's explicit 强制结束 passes `force`. With no running session it MUST return `no game is running`. Completion MUST use the existing finish callback and `game_finished` event without quitting the launcher.
**Applies to**: Launcher, macOS
**Verification**: Review — the command runs on the AppKit main thread and requires a native session.

### HOST-LIB-5 Drive C:
**Rule**: Games MUST write their own folders in place, and every 32-bit game MUST share one Wine prefix in the app data directory. The launcher MUST open the shared drive C:, which holds what games write elsewhere, in the system file manager. iOS MUST keep drive C: in the app's Documents, and Android MUST serve it through a documents provider.
**Applies to**: Launcher
**Verification**: Review — the file managers run on a device.

### HOST-LIB-6 Playtime tracking
**Rule**: With playtime tracking enabled, active play MUST accumulate `playSeconds`, retain 30-day sessions and split `daily` at local midnights across incremental checkpoints and completion. Disabled tracking MUST preserve existing statistics without adding sessions, duration or daily totals. Tracking preferences MUST persist across launcher restarts.
**Applies to**: Launcher
**Verification**: Test

Incremental checkpoints on pause, backgrounding, sleep and power-off MUST update one `sessions` entry per run without double-counting. Active play MUST count toward its own local date. Paused and sleeping intervals MUST NOT accrue duration.

### HOST-LIB-7 Managed game copies
**Rule**: Game storage MUST enumerate complete copies below `<app_data_dir>/imports`. Deleting a copy MUST retain library entries and separate save data. Export MUST retain its source.
**Applies to**: Launcher
**Verification**: Test

On iOS, startup MUST rebind missing managed paths after container changes by matching copy IDs and preserving relative locations. Installed-game executables MUST remain inside the same copy after rebinding. Pending setup entries MUST have an empty executable and rebind only at their copy root. Cleanup MUST protect a missing path only when its iOS container differs and its copy ID matches. Relinking MUST validate every affected executable.

### HOST-LIB-8 Cache clearing
**Rule**: Clearing the launcher cache MUST remove rebuildable graphics caches, obsolete runtimes and crash staging directories without following symbolic links. It MUST NOT modify game files, saves, covers, library records or installed components.
**Applies to**: Launcher
**Verification**: Test

### HOST-LIB-13 Cover storage
**Rule**: Cover cleanup MUST preserve originals referenced by games or archived records and MUST NOT follow symbolic links. Smart cleanup MUST retain upscales needed by any owner under its effective filter and resolution threshold. Single-game cleanup MUST keep shared upscales.
**Applies to**: Launcher
**Verification**: Test

### HOST-LIB-14 External storage
**Rule**: `library_list` MUST mark games on removable volumes and mounted network shares as external. It MUST also mark managed copies that a server backs. Other folders MUST count as local, and `library.json` MUST NOT hold the mark.
**Applies to**: Launcher
**Verification**: Test

A disconnected volume and a network game downloaded in full stay external. Android's built-in shared storage is local. iOS mounts the drives and SMB shares of the Files app below `Library/LiveFiles`. It gives no way to tell third-party file providers from local storage, so their folders count as local.

### HOST-LIB-12 Wine environment maintenance
**Rule**: Wine environment cleanup MUST measure and remove selected prefix areas without following symbolic links or double-counting temporary directories. Non-temporary resets while the Wine server has started MUST be deferred to the next launch before server startup.
**Applies to**: Launcher
**Verification**: Test

The backup of an upgraded win32 prefix (WINE-SES-3) counts as temporary: it goes only when the player cleans temporary files.

### HOST-LIB-17 Downloadable components
**Rule**: The launcher MUST NOT bundle Wine Mono. Only local builds with a unified `ADV_WINE_DIST` may bundle the Win64 half of Wine. The launcher MUST install either component on request by download or from a picked file.
**Applies to**: Launcher, macOS, iOS and Android
**Verification**: Test

The launcher MUST show progress and offer cancellation for each HTTPS download, use only the component's hosts and verify the pinned SHA-256 of downloaded archives. Unpacking MUST bound sizes and counts, reject links and outside paths, and replace the component only once complete.

| Component | Publisher | Folder in the app data directory |
| --- | --- | --- |
| `vc140-mfc` | Microsoft | None: its DLLs go into `syswow64` (HOST-LIB-9) |
| `wine-mono` | WineHQ | `components/mono` |
| `wine-x64` | Hitode's GitHub Releases | `components/wine-x64` |

Every component's download MUST show its progress and let the player stop it.

The Win64 component carries the optional LunaHook64 reader and its corresponding source and license. A picked archive is checked by its contents. Wine Mono MUST have its required files, and the Win64 half the Wine version, block digests and startup files that it lists. Its archive stays installed, and the modules that startup does not need stay deferred (HOST-SES-15). Runtime cleanup MUST NOT remove installed components. The player can install, replace or uninstall either whenever no session runs, without a restart.

### HOST-LIB-18 64-bit programs
**Rule**: 32-bit and 64-bit programs MUST run on the player's one prefix (WINE-SES-1), on both halves of Wine whenever the Win64 half is installed. Without it, a launch that needs it MUST fail with `missing_component:wine-x64`, for which the launcher offers installation and a retry. Installing, replacing or removing it MUST take effect at the next launch in the same process, and MUST keep the prefix.
**Applies to**: Launcher, macOS, iOS and Android
**Verification**: Test

When neither source provides Win64, import MUST offer the download first and still allow adding a 64-bit program alone. This includes a game whose 32-bit launcher starts a 64-bit program (PROC-CREATE-6), and a disc's 64-bit setup. The combined Wine installation links the bundled i386 half and the downloaded Win64 half without copying either, and follows updates of both.

Import and launch MUST recognize a bundled Win64 half before the first run and after removal of a separate layer. Neither operation may prompt for a Win64 download while either source is available.

### HOST-RUN-1 Presentation controls
**Rule**: Host volume MUST scale device output without modifying source samples. Fit, integer, stretch and custom modes MUST use the same physical-pixel rectangle for presentation and pointer mapping. Integer mode and the command-line window MUST show each game pixel as the most whole device pixels that fit, else shrink proportionally.
**Applies to**: Launcher, macOS
**Verification**: Test

### HOST-RUN-2 Toggle fast-forward
**Rule**: Toggle mode MUST alternate guest Ctrl presses and releases on physical Ctrl presses, ignoring physical releases. Both Ctrl keys MUST toggle the same guest key. Losing focus or changing modes MUST release latched input.
**Applies to**: Launcher, macOS
**Verification**: Test

### HOST-RUN-3 Scripts on the run page
**Rule**: A script started from the run page MUST run there, its console output shown and a line of input sent on Return. The game screen MUST take over only once the guest shows a frame or a dialog. Play time MUST count from then, and a script that never shows anything MUST NOT count.
**Applies to**: Launcher
**Verification**: Review — the run page and the game screen need the launcher's views, which no test drives.

### HOST-VNDB-1 Metadata association
**Rule**: Links to a work MUST preserve game files, identifiers and display names unless the user explicitly edits the display name. Import MUST list candidates, default to no link and link only the work the user chooses. Links MUST resolve only entries of VNDB, Bangumi and NextMoe on their own sites, and only verified VNDB work IDs may supply reports.
**Applies to**: Launcher
**Verification**: Test

### HOST-VNDB-2 Lookup consent
**Rule**: The launcher MUST NOT look works up by itself before the user allows it in a one-time guide or in Settings; the guide MAY preselect sources, MUST keep an earlier refusal of VNDB and MUST change no source when dismissed. Character lookup MUST require a separate user action and preserve manually entered names.
**Applies to**: Launcher
**Verification**: Review — the launcher frontend has no test that drives the prompt or glossary.

### HOST-VNDB-3 Work key
**Rule**: The VNDB identifier MUST be the key of a linked work. Without one, the entry the user linked at another source MUST be the key. Saved libraries without other sources MUST load unchanged, and entries of unknown sources MUST be skipped.
**Applies to**: Launcher
**Verification**: Test

### HOST-VNDB-4 Matching between sources
**Rule**: The launcher MUST add an entry of another source by itself only on a shared identifier or a confident match. A confident match is the only entry with the exact normalized title and the same year or developer.
**Applies to**: Launcher
**Verification**: Test

### HOST-VNDB-5 Consent for other sources
**Rule**: Consent for VNDB MUST NOT extend to Bangumi or NextMoe: each MUST have its own switch and stay off until the user allows it. The place that allows a source MUST say which identifiers, titles and game names it receives. A search the user starts MUST name the source it asks.
**Applies to**: Launcher
**Verification**: Test

### HOST-VNDB-6 Later VNDB entries
**Rule**: A game linked at another source MUST take a VNDB entry by itself only when identifiers lead there. Joined entries that name different VNDB entries MUST NOT change the key, nor may one matched by title. Taking the entry MUST keep the display name and the cover.
**Applies to**: Launcher
**Verification**: Test

### HOST-VNDB-7 Account connections and play records
**Rule**: Each source MUST have its own account connection and keep its existing metadata consent. Reading or publishing records MUST use the linked work ID and current account. A manual write MUST check for remote changes and preserve fields outside the confirmed edit.
**Applies to**: Launcher
**Verification**: Test

- Bangumi MAY use its account for searches, entry details and character queries only at its API.
- Secrets MUST stay in host memory or device-protected storage and MUST NOT enter save synchronization.
- Only per-game NextMoe opt-in with tracking enabled MAY automatically upload a higher cumulative playtime.
- VNDB notes MUST remain separate from reviews.

### HOST-VNDB-8 Cross-device playtime
**Rule**: Save sync MUST include cumulative and daily playtime by default for matching work keys. Disabling tracking or playtime sync on the device or excluding a game MUST suspend sharing for affected games. Each device MUST publish only its own counters over paired LAN or end-to-end encrypted cloud storage.
**Applies to**: Launcher
**Verification**: Test

- Statistics MUST count each device once across transports and ignore older totals and invalid counters.
- Imported counters MUST leave local sessions and third-party uploads unchanged.
- A failed tracking change MUST leave the last saved setting in effect. Unreadable or unsupported sync state MUST prevent publication and MUST NOT be overwritten with defaults.
- A game without a work key MAY store a sharing preference. It MUST wait for a work key before sharing.

### HOST-UPDATE-1 Update check
**Rule**: The launcher MUST offer manual checks in Settings and check at most once per day in the foreground library when automatic checks are enabled. The check MUST read only the latest hitode-project release and compare its numeric version. External links MUST open only the following destinations.
**Applies to**: Launcher
**Verification**: Test

- VNDB pages
- Bangumi subjects and the personal token page
- NextMoe works on kungal.com and the NextMoe account authorization page
- hitode-project repository, author and community pages

### HOST-UPDATE-2 Signed macOS in-app update
**Rule**: In-app updates MUST download only HTTPS GitHub assets matching the verified release tag. An archive MUST pass hybrid Ed25519 + ML-DSA-87 signature, bundle metadata, and codesign checks before replacing the running bundle. Bundle replacement MUST roll back on failure.
**Applies to**: Launcher, macOS
**Verification**: Test

## Network games

A network game is a folder of sparse files with a server's names, sizes and times. `adv_nt::file::network` fetches what the guest reads, in blocks of 64 KiB.

### HOST-NET-1 Reads on demand

**Rule**: Listing or opening a network game MUST NOT download file contents, except files the host reads itself. A read or a read-only view MUST return the server's bytes. A read or program image that waits for the server MUST suspend only its own guest thread.
**Verification**: Test

Host-read files are program images, fonts, scripts, `.ini` settings and installer state templates with the `save` folder beside them (HOST-SAVE-5). A session downloads them before it starts. Every file keeps the server's time. A fault in a mapped view blocks the machine until its block arrives. A network file that the manifest does not name is an error to read.

### HOST-NET-2 Storage limit

**Rule**: Blocks MUST return their space to the file system, least recently used first, when they exceed the player's limit. Files the host reads itself, blocks a read needs and games the player downloads in full MUST stay. The manifest MUST NOT name a block that the file does not hold, even after a crash.
**Verification**: Test

A block counts with the space the file system allocates for it. Transfers in flight can exceed the limit by one run of blocks for each worker. A single read larger than the limit exceeds it until the read ends. A paused download stays until the player frees it. APFS allocates holes of a few megabytes when it writes a file out. Each save of the manifest frees them again. A store that closes returns to its limit first.

### HOST-NET-3 Local changes

**Rule**: Before the guest changes or renames a network file, the file MUST be complete and become an ordinary local file. The store MUST NOT evict, overwrite, refresh or recreate files that were changed, replaced, renamed or deleted here, in or outside a session. The server's files MUST NOT be written, except saves (HOST-NET-11).
**Verification**: Test

Setting the time or the read-only attribute is a change. Files below a renamed folder still come from the server. An edit outside a session is recognized in a complete file only. A file that moved outside a session is found by its tag and still comes from the server. Of two server names that differ only in case, a case-insensitive file system holds the first.

> Warning: a block that is evicted from, or fetched into, a changed file loses a save.

### HOST-NET-4 Unreachable and changed servers

**Rule**: A read whose bytes cannot be fetched MUST wait and retry, and MUST NOT fail or return other bytes. A server file that differs from the listed version MUST NOT supply bytes until the listing is refreshed. Closing the store MUST end every wait.
**Verification**: Test

A failing file does not hold up the others, and read-ahead that fails is dropped, so an idle game does not call the server. After a WebDAV redirect to another server, or when the server sends neither a tag nor a time, only the file's size tells a change.

### HOST-NET-5 Servers

**Rule**: The launcher MUST read network games over SMB 2 or later and over WebDAV with ranged requests. A redirect MUST NOT take the account to another server. Unencrypted HTTP MUST need the player's consent, on this device too.
**Applies to**: Launcher
**Verification**: Test

A WebDAV server can redirect a read to a cloud drive's own servers. A request that writes follows no redirect. A server that ignores ranges supplies only files that fit into one read.

### HOST-NET-6 Adding and starting

**Rule**: Adding a server folder MUST create a managed copy (HOST-LIB-7) that holds every name and size, and only the contents that the host reads. A cancelled or failed addition, or one that ends without a library entry, MUST leave no copy. SMB and WebDAV MAY fall back to the last listing when the server does not answer and the host-read files are here.
**Applies to**: Launcher
**Verification**: Test

Starts MUST use a current listing unless the fallback above or HOST-NET-17 permits offline play. A listing without files or without the started program counts as no answer. The server's drive may be missing. A program that was replaced here still has to be on the server. The next launcher start removes an addition that never reached the library. An incomplete copy cannot be exported.

### HOST-NET-7 Shared limit

**Rule**: All network games MUST share one storage limit. Starting a game MUST leave it at least half of the limit, taken first from the games played longest ago.
**Applies to**: Launcher
**Verification**: Test

### HOST-NET-8 Server passwords

**Rule**: Passwords MUST be stored apart from the server list and MUST NOT reach the front end, a log or a backup. A password MUST be used only for the address, account and protocol it was entered for.
**Applies to**: Launcher
**Verification**: Test

### HOST-NET-9 Host reads of network files

**Rule**: A save snapshot MUST contain the server's bytes of a file that is not here yet, or fail. It MUST NOT contain the zeros of a missing block. Android's file provider MUST NOT open or rename such a file.
**Applies to**: Launcher
**Verification**: Test

Restoring a snapshot replaces files as a whole, which makes them local (HOST-NET-3).

### HOST-NET-10 Saves shared with the server's folder

**Rule**: A start MUST take saves that changed only on the server, and the end of play MUST send saves that changed only here. All saves of a game MUST go one way together. When both sides changed, the start MUST stop until the player chooses a side, and the replaced side MUST be backed up first.
**Applies to**: Launcher
**Verification**: Test

This is for a PC that plays the original game in the same folder. Each side is compared with the files that both sides had last, by contents before anything is replaced. A file with other times but the same bytes did not change. The saves of a game that syncs are whole files here, and only an exchange takes newer ones, never a refresh of the listing. An exchange sends the saves as they were when it read them, so the next session need not wait. A choice holds only for the contents that the player was asked about. A server that does not answer never holds up a start. Saves count as unsent from the start of play, because the system can end the launcher at any time. The launcher sends unsent saves when it starts, on request, when syncing is turned on, or at the next start or end of the game. While both sides differ, nothing is written. The set in use when syncing begins belongs to the server. Other sets and temporary sets are not synced.

### HOST-NET-11 What reaches the server

**Rule**: Only tracked saves inside the game's folder MUST be written to the server, and never programs, game assets or files above 32 MB. A file MUST be complete beside its target, and the target unchanged, before it takes the target's place in one step. Deletions MUST NOT be sent.
**Applies to**: Launcher
**Verification**: Test

The player can turn this off for each game, when adding it and later. Each upload has a name that no other device uses. When one file of a save cannot take its place, those before it go back. A leftover of a lost connection is deleted by the next exchange of the device that made it. Two names that Windows does not tell apart stop the exchange. Saves on drive C and in the registry stay on this device. A folder without the game's program receives nothing: its drive may be missing. Between the last check and the replacement, a save on the PC can still be lost, because neither protocol joins the two steps.

### HOST-NET-12 Paired library sessions

**Rule**: Library clients MUST negotiate support over an authenticated LAN connection before sending library requests. Peers without that capability retain save sync. A read MUST name an opaque file version and request at most 128 ranges totalling at most 1 MiB, with no incoming binary body.
**Applies to**: Launcher
**Verification**: Test

### HOST-NET-13 Paired Windows game catalog

**Rule**: Windows MUST share current and future compatible games for play and download with newly paired non-Windows devices by default. A Windows catalog MUST list only the games shared with that peer, without host paths, and reject a replaced game directory. A revoked grant or unpaired device MUST lose access on subsequent requests, including requests on open connections.
**Applies to**: Launcher, Windows
**Verification**: Test

Owners MUST be able to revoke sharing per device or game. Unpairing MUST clear all grants and overrides.

### HOST-NET-14 Cross-device program checks

**Rule**: Windows MUST report architecture, code page and static OpenGL, disc and registry hints without executing files. Only supported x86 and x64 programs qualify for translated play. Checks MUST NOT prevent native play.
**Applies to**: Launcher, Windows
**Verification**: Test

Play and download grants, including invitations, MUST check for x86 or x64 and code page 932, 936 or 950. Other games remain browsable. The launcher MUST mark x64 programs as experimental. A receiver without the Win64 half offers it at launch (HOST-LIB-18). Static OpenGL, disc and registry hints are advisory.

The launcher checks visible rows as the sharing list opens. Until a program qualifies, only browsing or revocation is available. A grant change still checks the current executable.

### HOST-NET-15 Paired game files

**Rule**: Each request MUST recheck its grant, edition and selected file versions. Servers MUST exclude reparse points, shared links, tracked saves and private application data. Downloads require permission, and changed or missing files MUST fail the read.
**Applies to**: Launcher, Windows
**Verification**: Test

### HOST-NET-16 Receiving paired games

**Rule**: Receivers MUST validate catalog pages, relative paths, versions and byte counts before trusting a paired source. The existing sparse store MUST keep local edits and never write saves to the published folder. Only a supported program may enter the library.
**Applies to**: Launcher, macOS / iOS / Android
**Verification**: Test

### HOST-NET-17 Offline paired copies

**Rule**: Offline transfers MUST batch bounded missing ranges, preserve completed blocks across cancellation and reject truncated replies. Only complete, retained copies may play offline or acknowledge an offer. Releasing a download MUST preserve local edits and saves.
**Applies to**: Launcher, macOS / iOS / Android
**Verification**: Test

### HOST-NET-18 Paired editions and identity

**Rule**: Receivers MUST bind copies by peer and share, and import only validated artwork and work identifiers. Switching editions MUST be explicit and preserve local identity, save history and settings. An interrupted upgrade MUST block play until repaired.
**Applies to**: Launcher, macOS / iOS / Android
**Verification**: Test

Retained copies MUST reuse unchanged cached blocks and fetch missing ranges with download permission before committing an edition.

Edition identifiers MUST reflect changes to shared resources as well as the program. A receipt for an earlier edition MUST NOT acknowledge an updated invitation.

## Menus and dialogs

### HOST-MENU-1 Native menu projection

**Rule**: Native menu titles MUST drop mnemonics and the accelerator column. A native menu MUST preserve the window content size and its specific guest target. A hidden popup MUST NOT detach the menu bar.
**Verification**: Test

### HOST-MENU-2 Native dialog projection

**Rule**: A native dialog MUST project guest state without feeding its own changes back, and MUST keep the guest control identity.
**Verification**: Test

On Android and iOS, projected dialogs follow the guest's z-order, enabled state and foreground focus. A modal dialog takes precedence over its owner. The overlay captures outside presses while the presented game window is disabled. A press on an enabled dialog requests guest activation. Dragging a movable title bar previews the move and commits the new position to the guest on release.

### HOST-MENU-3 macOS placement

**Rule**: Guest top-level menus MUST be inserted after the application menu and removed when the session ends. A dialog MUST be a child window of the game view's window. A dialog MUST scale down proportionally when needed to fit the owner's visible screen area.
**Applies to**: macOS
**Verification**: Review — the main menu and child windows need a running AppKit application.

### HOST-MENU-4 Guest links

**Rule**: A guest asking Wine's browser or mailer launcher to open an `http`, `https` or `mailto` address MUST open it in the host's default application. The host MUST NOT run a host program for the guest; other launch requests MUST fail as a missing program does.
**Verification**: Test

## macOS lifecycle

### HOST-LIFE-1 Close and quit

**Rule**: Closing the window or the first quit MUST post `WM_SYSCOMMAND` with `SC_CLOSE` and wait for the guest without a timeout. A request before a top-level window exists MUST wait for one to become available. `applicationShouldTerminate:` MUST return `NSTerminateLater` and reply only after the session finishes.
**Applies to**: macOS
**Verification**: Test

### HOST-LIFE-2 Forced quit

**Rule**: Only a second quit request MAY abort guest execution. A forced quit MUST still wait for execution thread cleanup.
**Applies to**: macOS
**Verification**: Review — `NSApplication` termination cannot run in a test.

### HOST-LIFE-3 Log out and power off

**Rule**: The workspace power-off notification MUST post `WM_QUERYENDSESSION` and then `WM_ENDSESSION`. The host MUST NOT promise that the guest finishes, because the system MAY end the process.
**Applies to**: macOS
**Verification**: Review — workspace notifications cannot be sent in a test.

### HOST-LIFE-4 Activation and focus

**Rule**: Application activation MUST post `WM_ACTIVATEAPP`. Losing key status MUST lose guest focus unless key moved to a guest dialog. Minimizing and restoring MUST post `WM_SIZE`, and a guest minimizing the displayed window MUST minimize the host window, also on Windows.
**Applies to**: macOS
**Verification**: Review — AppKit notifications cannot be sent in a test.

### HOST-LIFE-5 Background

**Rule**: Hiding, minimizing and occlusion MUST stop only presentation. The host MUST NOT pause the guest in the background. The App Nap activity MUST cover the player window lifetime and MUST allow system sleep.
**Applies to**: macOS
**Verification**: Review — occlusion and App Nap cannot be driven in a test.

### HOST-LIFE-6 Sleep

**Rule**: The host MUST release the audio stream before system sleep and rebuild it after wake. The default device MUST be compared by its CoreAudio identifier.
**Applies to**: macOS
**Verification**: Review — system sleep cannot be driven in a test.

### HOST-LIFE-7 Launcher quit

**Rule**: The launcher MUST replace the predefined Quit item with one that calls `AppHandle::exit`, because tao does not intercept `terminate:`. While a game runs, Quit and the window's close button MUST end only the game, as HOST-LIFE-8 times them. After a game starts, the launcher MUST handle the Apple quit event, which quits once the game has closed.
**Applies to**: Launcher, macOS
**Verification**: Review — the Tauri menu and Apple events cannot run in a test.

### HOST-LIFE-8 Close gestures

**Rule**: Each press of the launcher's close button or Quit MUST ask the game to close, unless a press asked within the last 3 seconds. Such a repeat MUST force the game after the double-click interval, at most 1 second, and MUST do nothing before it.
**Applies to**: Launcher, macOS
**Verification**: Test

> Note: The guest can handle `SC_CLOSE` before its default window procedure sends `WM_CLOSE`. A player who declined the game's own prompt can therefore be asked again. A press within the double-click interval counts as a double click.

## Persistence

### HOST-SAVE-2 Guest file semantics

**Rule**: Guest saves MUST keep Windows per-write file semantics. The host MUST NOT add transactions to guest files or truncate the guest exit path.
**Verification**: Review — the rule forbids host behavior that no single test can enumerate.

### HOST-SAVE-3 Explicit flushes

**Rule**: On macOS, `FlushFileBuffers` and `NtFlushBuffersFile` MUST request `F_FULLFSYNC`. A same-volume rename with `MOVEFILE_WRITE_THROUGH` MUST sync the parent directory and then request `F_FULLFSYNC`. Other writes MUST NOT flush the drive cache.
**Applies to**: macOS
**Verification**: Review — no test can observe the drive cache flush.

### HOST-SAVE-5 Copied installer state

**Rule**: A game folder holding an empty Silky's Plus `<exe>_inst.xml` template MUST get the installer's per-user state on first run. The filled file MUST name the guest game root and executable, and the `save` template MUST be copied beside it unless portable saves serve it.
Installer state MUST use the active stack's backing directory for the guest C drive.
When a game moves below its drive root, the host MUST update the generated drive-root paths without replacing custom state or saves.
**Verification**: Test

### HOST-SAVE-6 Tracked save profiles

**Rule**: The launcher MUST persist tracked save locations per game under `<app_data_dir>/games/<id>/save-profile.json` using atomic replacement and move corrupt profiles aside. Automatic merges MUST preserve ignored rules and manual entries, holding auxiliary program writes as candidates. Overlapping auto-tracked directories on shared prefix roots across distinct games MUST narrow into disjoint subdirectories or split into per-game file entries.
**Verification**: Test

### HOST-SAVE-7 Save sets, backups and archives

**Rule**: The launcher MUST store save-set snapshots in a SHA-256 content-addressed store with conditional compression, retention pruning and garbage collection. Switches, imports and restores MUST back up overwritten data and persist a recovery transaction first, and MUST NOT write executables, game assets or system folders. Launches MUST block only on that game's interrupted transaction, and swaps MUST touch only same-game slots keyed by canonical host path.
**Verification**: Test

Manual deletion and retention MUST preserve both snapshots and their sets while a transaction is pending. An unreadable transaction MUST block launch, replacement and deletion for that game. A temporary selection MUST retain its return set.

Manual batch imports MUST validate each package separately and create inactive sets only for confirmed targets. A unique normalized title may suggest a target in this preview only.

### HOST-SAVE-8 Cross-device save synchronization model

**Rule**: Cross-device save sync MUST exchange immutable SHA-256 blobs, portable revision manifests and per-device head documents, ordering revisions by causal lineage without silent overwrites. Remote blobs and revisions MUST pass digest and path-safety checks and MUST back up overwritten active saves before transactional materialization. Temporary sets MUST NOT push, interrupted transactions MUST block pulls, and incompatible executable fingerprints MUST block automatic replacement of active sets.

Explicit acceptance of a remote edition MUST verify the local head and launch fingerprint. The recovery transaction MUST cover backup and binding of the active set to the local executable. Divergent progress still requires conflict resolution.
**Verification**: Test

The detail card and in-app launches SHOULD identify synced progress from another device until superseded by local saves. Fresh remote pulls on native Windows launches MAY pause briefly on the launch screen instead of posting a system notification. Skipped syncs and inactive copies MUST NOT trigger these hints.

A manifest MUST match its advertised identity, kind, work, save set and digest before caching or applying it. Conflicting destinations and self-references MUST be rejected.

Automatic returns, manual returns and transaction recovery MUST exclude temporary progress from device heads and uploads. Permanently selecting or advancing the set ends this exclusion.

Subtitle settings travel in protected device heads under the portable work key, including before the first save. Sharing starts on for the device and each game. Either switch being off prevents both publication and local import. The device switch preserves per-game exclusions. Publication checks the switches again after transfers. A settings change advances the passive LAN sequence without creating a save revision. Only H-Code, matching hints, cleanup filters and player vocabulary are shared. For a vocabulary entry both devices keep the later edit or removal. A device otherwise fills missing settings without replacing local choices. These settings are independent of save-set revisions and never write guest files.

Portable library metadata (512 KiB) and preferences (128 KiB) MUST default on only over paired LAN or encrypted repositories. Newer edits win per title, favorite, adult flag, global field and per-work settings record.
Transfers MUST omit local paths, launch options, credentials and consent. Custom covers MUST pass digest, image signature and 2 MiB checks. Imported games start unlinked and MUST preserve any existing local installation.

The authenticated LAN device list advertises portable library support separately from save sync. An absent capability MUST NOT disable save sync. Manual pulls distinguish an older peer from an unavailable source or an unchanged library.

Offline transfers MUST use the same portable fields and privacy limits. Imports MUST validate the version and every referenced cover before merging and leave automatic sync choices unchanged.

### HOST-SAVE-9 Authenticated LAN peer synchronization

**Rule**: LAN save sync MUST authenticate paired peers with hybrid Ed25519 + ML-DSA-87 signatures and encrypt sessions with ephemeral X25519 + ML-KEM-1024 hybrid keys and ChaCha20-Poly1305. Pairing MUST use a short-lived hybrid CPace + ML-KEM-1024 + Argon2id exchange with 128-bit fingerprints, single-use auto-close and lockout after failed guesses. Incoming LAN writes MUST store only verified blobs, write-once manifests and inbox heads without mutating live directories.
**Verification**: Test

Android and iOS MUST request camera access only for a user-initiated pairing scan. Denied or unavailable cameras MUST leave manual pairing available. In-app scans MUST submit valid pairing links immediately. External `hitode-pair://` links MUST require confirmation after showing the destination and fingerprint, including on cold launch. Both paths MUST accept only printable ASCII v2 pairing links of at most 512 bytes.

Windows retries a busy UDP discovery port until it becomes available or the listener stops. A full refresh or missed heartbeat may try a paired peer's last local address. Without discovery, only authenticated contact can mark that peer online.

An older LAN sequence or a different save under the same sequence MUST NOT receive a successful delivery receipt. Retries can supplement missing sets.

A partial transfer advances only the sets received. A direct push carries only the selected work. The inbox retains pending handoffs until the outbox accepts them, including across a restart without the sender.

Repository offers MUST stay in memory, expire within 180 seconds and allow one retrieval by the selected authenticated peer. Previews MUST omit credentials. Import MUST validate destinations and use device-protected storage. A hosted repository offer MUST name the authenticated sender and require encryption.

### HOST-SAVE-10 Cloud WebDAV and S3 synchronization

**Rule**: Cloud sync over WebDAV and S3 MUST require HTTPS by default, block cross-origin redirects, and clear stored credentials when backend identity changes. End-to-end encryption MUST default to on, wrapping a random master key with Argon2id and encrypting objects with XChaCha20-Poly1305, opaque blob names and path-scoped AAD. Connection tests MUST stay read-only, and remote repository initialization MUST use conditional creation without silently recreating pinned repositories.
**Verification**: Test

Browsing MUST open only existing repositories, without changing settings, credentials or live saves. Archive export MUST verify the advertised revision and every blob before writing, even without a matching library game.

### HOST-SAVE-20 Hosted save repositories

**Rule**: Windows MUST grant newly paired devices access to the encrypted repository and check the grant on each request. Hosting MUST work independently of the installed library, local gameplay and live save paths. Revocation MUST deny further operations on open sessions without disabling ordinary paired save sync.
**Applies to**: Launcher
**Verification**: Test

Confirming a hosted repository offer restores that device’s grant. An authenticated Windows peer may report the requesting device’s repository grant and whether it has pending game offers. These hints MUST NOT grant access or initialize a repository. Older peers without hints retain save sync.

### HOST-SAVE-21 Filesystem save repositories

**Rule**: Directory and SMB repositories MUST use the object storage format and confine operations to the chosen repository folder. Concurrent writers MUST compare and replace a head under an exclusive lock. A read-only connection test MUST NOT create a repository.
**Applies to**: Launcher
**Verification**: Test

### HOST-SAVE-22 Concurrent save repositories and LAN

**Rule**: Multi-repository sync MUST consider reachable repositories and received LAN heads together before applying changes. Each repository MUST retain an independent identity, credentials and conditional writes. Partial delivery MUST remain pending while reachable repositories continue to sync.
**Applies to**: Launcher
**Verification**: Test

Health checks MUST report each configured repository separately. Only a fully connected active group MAY appear connected. Paused repositories MUST skip network operations and preserve credentials, identity and slot order. Health MUST exclude paused destinations and report paused when none remain active. Authentication, passphrase and identity failures MUST take precedence over partial outages.

Reusing a saved passphrase MUST copy only that value, leaving repository keys independent.

Removing the primary MUST promote the first remaining repository with its credentials, pinned identity, group schedule and pending deliveries. Replacing the primary MUST preserve other destinations. Portable configuration transfers MUST use only the selected repository's credentials and identity.

Launch checks MUST bound connection waits for SMB, paired hosts and private HTTP endpoints alongside public repositories.

Idle prefetch MUST limit reads by game count, bytes and time, stopping between requests during gameplay or file operations. It MUST cache only verified revisions and blobs without changing live saves, save sets or remote repositories.

Manual game sync and launch checks MUST gather available LAN heads before repository sync. Manual sync MUST ignore the automatic launch schedule.

An observed LAN conflict remains visible if its data transfer fails. Observations never count as delivery. Verified LAN changes to an installed game queue repository sync when automatic publication is enabled.

Confirming a choice does not confirm delivery. A failed sign-in at one repository cannot stop retries to another.

A broken device index excludes its repository from that pass, including reads of its content and writes to it. Its partial receipts stay out of the cache. New LAN progress reactivates delivery to healthy destinations without clearing a pending choice.

A replica counts as delivered only with verified content or a matching strong validator. Repair requires verified bytes and conditional replacement of the damaged copy. Remote players cannot overwrite hosted blobs.

A confirmed repository needs its own device index, revision manifests and content. Losing a repository index invalidates the cached receipt. Repairs preserve any different intact manifest.

### HOST-SAVE-11 Save synchronization among many devices

**Rule**: A device that rests while others play MUST count as behind, however many revisions it missed. A deleted set MUST NOT return through a device that did not know it. One choice MUST settle a conflict among all devices whose saves are known, and keeping all MUST keep each save.
**Verification**: Test

Conflict choices can show file counts and byte totals from the compared manifests. These values do not decide which revision wins.

Lineage in a manifest is bounded to 64 revisions, and a device remembers 512. Revisions that a device still names as its head come before older ones. A manifest names at most 16 parents, and the lineage names the others. One choice therefore covers 63 other saves, and further ones are asked about next.

Copying files into a tracked live save location counts as local progress when the content changes, even with an older file time. Restoring earlier bytes creates a new revision. Its digest alone cannot prove that an independently played branch supersedes it.

Each newly captured head records its lineage before offline cleanup. Only an initial save without prior progress may fast-forward by digest alone.

A deletion names the last save that it covers. That save and those it came from stay deleted, whatever the clocks say, and a save made from it brings the set back. A relay never widens a deletion to later or unrelated saves. A remote deletion requires an exact match with the inactive local revision and a recovery backup in a remaining set.

A relay checks this device’s previous publication for the same work, set, revision and digest. Before unlinking the set, it verifies that the recovery copy has every file. An unsuccessful index write leaves the original data intact.

Moving to a new device copies the sync identity. The heads under a device's own name are therefore compared like those of any other device. A conflict choice requires the same set of observed heads, including copies under the local identity. On cloud servers they are replaced only if they are still the ones that were compared.

Before applying a download, the launcher MUST recheck the live save and the local set identity. Keeping all branches MUST persist the forks before committing their merge. Retrying after interruption reuses complete forks.

Devices are looked for at the same time, so that absent ones cost no more than one. A conflict on the LAN first collects the saves of every reachable peer in the inbox. Cached manifests that no device names are deleted after an hour, and their blobs follow.

### HOST-SAVE-12 Work identity across devices

**Rule**: Save sync MUST match works by a manual key, by identifiers of the linked work or by the executable's fingerprint, never by title. It MUST prefer the identifier that another device already publishes. Linking a work or finding its VNDB entry MUST NOT part devices in sync, and a changed key MUST keep the lineage of its revisions.
**Verification**: Test

After a work key changes, each returning destination retires the same device's unchanged former heads with the replacement publication. The original local backup IDs stay usable.

A locked manual backup has its own portable ID even when it first supplied the playable head. A legacy reference to the head as a backup uses that same verified snapshot. New locks travel between equal heads without rewriting live files. Failed transfers remain pending.

A receiving device can serve a converted backup to a later LAN peer after the original author disconnects.

Unlocking a backup locally keeps it unlocked. After the local original is removed, a separate copy with its portable ID remains usable and is imported only once.

### HOST-SAVE-13 Native save locations

**Rule**: For matched games and confirmed imports, Windows MUST automatically track validated save locations after mapping user folders locally. Windows MUST reject ignored, unmappable or unsafe destinations, including executables, game assets, system folders, reparse points and registry keys outside game-specific `HKCU\Software` subtrees. Windows MUST back up overwritten files and registry data before applying saves.
**Applies to**: Launcher, Windows
**Verification**: Test

New transactions MUST reject nested registry roots across local, incoming and backup scopes before granting permissions. Recovery MUST handle older overlapping backups with existing permissions. Launch MUST NOT require confirmation of validated locations from a matched game. Resolved paths MUST stay in the local preview and never enter portable profiles. The launcher MUST flag new suggestions after play when no location is tracked.

### HOST-SAVE-17 Windows observer consent

**Rule**: Only a main game launch or explicit retry may request temporary observer elevation. The helper MUST accept only the requesting launcher, exit with it and never launch games. Verification MUST require both disposable writes in the real process trace without reported loss.
**Applies to**: Launcher, Windows
**Verification**: Test

Try existing permissions and observers first. After access denial, request Windows consent automatically at most once per launcher process. Cancellation MUST leave the game playable with directory observation. Only a manual retry may prompt again. External detection, background activity and ordinary diagnostics MUST NOT prompt.

### HOST-SAVE-16 Process attribution for native saves

**Rule**: The machine observer MUST accept only local connections from its installed launcher image for a target in the same user account and session. Process evidence MUST exclude unrelated writers and other users' registry paths, including across PID reuse. Unapproved journal hints MUST stay local and distinguish known game writes from unattributed changes.
**Applies to**: Launcher, Windows
**Verification**: Test

### HOST-SAVE-15 Native write journal

**Rule**: Windows MUST arm available observers before native launch, report late attachment and retain only bounded save candidates. Windows MAY automatically track narrow save targets confirmed by complete local game-process writes. An unavailable observer or lost events MUST leave known backups usable and report limited or incomplete coverage.
**Applies to**: Launcher, Windows
**Verification**: Test

Dedicated save folders with only safe save-like siblings and game-specific `HKCU\Software` registry keys MAY be adopted from complete game-process traces. Mixed directories MUST NOT grant access to unobserved siblings. Respect ignored paths, disabled locations, other games' ownership and manual permissions. Unattributed notifications and partial traces MUST NOT grant new external access. Complete process traces MUST NOT lose coverage to background directory watches or non-volume device writes. New and stored journal suggestions MUST exclude driver, shader cache, overlay and system runtime paths even when attributed to the game process. Vendor names alone MUST NOT exclude saves inside the game folder. Static probes and name-based grouping MUST skip reference, full-CG, clear and backup save folders by default. This filter does not revoke manual permissions. A failure to store new suggestions MUST NOT skip the independent backup of previously authorized locations.

### HOST-SAVE-14 Native save revisions

**Rule**: Windows MUST preserve progress before switching save sets, block replacement while the game runs, and back up tracked progress after exit. A changed executable MUST require a compatible binding before the launcher publishes its saves.
**Applies to**: Launcher, Windows
**Verification**: Test

## macOS packaging

### HOST-PKG-1 FFmpeg build

**Rule**: The macOS release MUST link FFmpeg statically from source whose SHA-256 matches `tools/macos/ffmpeg.json`. The build MUST enable only the listed demuxers, decoders and parsers. Encoders, muxers, network, external library autodetection and GPL or nonfree components MUST be disabled.
**Applies to**: macOS
**Verification**: Test

### HOST-PKG-2 Bundle contents

**Rule**: The bundle MUST NOT contain dylibs outside the system. The minimum system version MUST come from the Mach-O deployment version of the runner.
**Applies to**: macOS
**Verification**: Test

### HOST-PKG-3 Code signing

**Rule**: The main program MUST be signed with Hardened Runtime and only the `com.apple.security.cs.allow-jit` entitlement. Library validation MUST stay enabled. An ad hoc signature MUST NOT be submitted for notarization.
**Applies to**: macOS
**Verification**: Test

### HOST-PKG-4 Licenses and sources

**Rule**: The bundle MUST include the project license, the FFmpeg LGPL and the license of every dependency, with source locations and checksums. A crate without its own license file MUST take the license from the exact published revision of its repository.
**Applies to**: macOS
**Verification**: Test

### HOST-PKG-5 Credentials

**Rule**: The Developer ID identity and the notarization profile MUST come only from the local environment and keychain. They MUST NOT enter the repository.
**Applies to**: macOS
**Verification**: Review — the privacy scan cannot recognize every credential.

### HOST-PKG-6 Published build paths

**Rule**: Shipped files MUST NOT contain developer home, checkout or temporary build paths, including native helpers and archive members.
**Verification**: Test

### HOST-PKG-7 Complete package inputs

**Rule**: A local launcher package build MUST bundle a complete Wine installation: the one `ADV_WINE_DIST` names, otherwise the pinned build. It MUST stop before compiling when that installation, or a platform toolchain it needs, is missing. The Cargo wrapper MUST carry that Wine installation and preserve explicit release strip and debug settings through Xcode.
**Applies to**: macOS, iOS, Android
**Verification**: Test

Withdrawn: HOST-DAMAGE-3, HOST-AND-1, HOST-AND-2, HOST-AND-3, HOST-AND-4, HOST-AND-5, HOST-AND-6, HOST-AND-7, HOST-AND-8, HOST-AND-9, HOST-AND-10, HOST-AND-11, HOST-SES-9, HOST-SAVE-1
### HOST-DAMAGE-1 Software texture uploads

**Rule**: Software ingest MUST transfer only damaged tiles with matching origins and row pitches. New or resized targets MUST ingest whole images, while repaint MUST preserve existing images. Mapped guest-format slots MUST remain immutable through GPU reads and decode identically to CPU snapshots.
**Verification**: Test
### HOST-DAMAGE-2 Software work counters

**Rule**: Software frame counters MUST expose copied, CPU-converted, CPU-uploaded and GPU-transferred bytes, published frames and empty damage. Byte rates MUST use elapsed real time and exclude diagnostic reference work.
**Verification**: Test
