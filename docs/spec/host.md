# Host shells

ID prefix: HOST

This spec covers the host shells: overlay input, the game view, sessions, menus, macOS lifecycle and packaging. [host-library.md](host-library.md) covers the game library and network games, and [host-saves.md](host-saves.md) covers persistence and saves. The Android and iOS players have their own specs, [android.md](android.md) and [ios.md](ios.md). `adv-shell` implements the shared parts, and `apps/adv-launcher` and `apps/adv-run` are the entry points. Devices, fonts and media have their own specs.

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

Withdrawn: HOST-DAMAGE-3, HOST-AND-1, HOST-AND-2, HOST-AND-3, HOST-AND-4, HOST-AND-5, HOST-AND-6, HOST-AND-7, HOST-AND-8, HOST-AND-9, HOST-AND-10, HOST-AND-11, HOST-SES-9

### HOST-DAMAGE-1 Software texture uploads

**Rule**: Software ingest MUST transfer only damaged tiles with matching origins and row pitches. New or resized targets MUST ingest whole images, while repaint MUST preserve existing images. Mapped guest-format slots MUST remain immutable through GPU reads and decode identically to CPU snapshots.
**Verification**: Test

### HOST-DAMAGE-2 Software work counters

**Rule**: Software frame counters MUST expose copied, CPU-converted, CPU-uploaded and GPU-transferred bytes, published frames and empty damage. Byte rates MUST use elapsed real time and exclude diagnostic reference work.
**Verification**: Test
