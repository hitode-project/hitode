# Compatibility report

ID prefix: REPORT

This spec covers the compatibility report, schema `hitode.report/3`, that the launcher saves, sends anonymously or opens in an issue. `adv-report` defines the format, and the launcher assembles it in `apps/adv-launcher/src/lib/report.ts` and `src-tauri/src/report.rs`. Diagnostic detail stays in the local `--report` output, which this spec does not cover.

> Warning: a report leaves the user's machine. Every rule here keeps private data out of it.

## Format

### REPORT-FMT-1 Strict schema

**Rule**: A report MUST carry the schema `hitode.report/3`. Deserializing a report with unknown fields or another schema MUST fail. The launcher MUST validate a report this way before saving or opening an issue.
**Verification**: Test

### REPORT-FMT-2 Shared wire format

**Rule**: The field names, order and values of `adv_report::Report` MUST match the types in `apps/adv-launcher/src/lib/report.ts`.
**Verification**: Test

### REPORT-FMT-3 Player text

**Rule**: The note and edition MUST be the only player-entered free text. The note MUST contain at most 2000 characters, and edition at most 80 characters.
**Verification**: Test

## Identity

### REPORT-ID-1 Game identity

**Rule**: Game identity MUST include executable SHA-256, file size, code page, PE timestamp, image size, and present static PE traits. The title block MUST appear only when the player keeps its row. Game filenames and all paths MUST NOT appear.
**Verification**: Test

Static PE traits hold file version, architecture, subsystem, section count, overlay size, and allowlisted standard system DLL imports. The title block holds the library match’s VNDB ID and name, plus the player’s edition. VNDB IDs match `v` followed by digits; names contain 1–160 characters without control characters. Only the edition is editable in the title block.

### REPORT-ID-2 Deduplication key

**Rule**: The dedupe key MUST be derived from a per-installation secret and the executable hash. It MUST be stable for one game on one installation and reveal nothing else.
**Verification**: Test

### REPORT-ID-3 Installation secret

**Rule**: The installation secret MUST be random, created on first use and stored only in the app data folder. It MUST NOT appear in any report or leave the machine.
**Applies to**: Launcher
**Verification**: Review — the secret is read only by `installation_secret` in the launcher.

## Failure and performance

### REPORT-FAIL-1 Failure categories

**Rule**: A failure MUST contain only its kind, structured path-free diagnostic tags, and time bucket. Raw runtime messages, host paths, guest code bytes, disassembly and guest text MUST NOT enter the report.
**Verification**: Test

Kinds are `api`, `nt_unsupported`, `missing_dll`, `cpu`, `host_error`, `host_panic`, and `runtime`. Structured tags include validated `module!name` entries, subsystem/operation/status tokens, bare missing DLL names, and anonymized crash sites. They may also hold a single `iced_x86::Code` enum name, anonymized stack frames or host offsets, and workspace-relative panic metadata.

### REPORT-FAIL-2 Time buckets

**Rule**: The failure’s `after` field MUST use one of the buckets `lt_1m`, `1m_10m`, `10m_1h` and `gt_1h`.
**Verification**: Test

### REPORT-FAIL-3 Host errors

**Rule**: A host-side error MUST yield a classified failure summary that preserves run metadata collected before the error. Errors without structured evidence MUST become runtime failures. Summaries from pre-session errors MUST NOT carry frame timing.
**Verification**: Test

Classification follows REPORT-FAIL-1 from terminal exception, missing DLL, panic, or classified host-error evidence and elapsed time.

GPU and display errors are tagged by where they surfaced, what kind they are and what failed. The source is `display` when the presenter reports them and `gpu` otherwise. The op is the error kind, such as `unavailable`, `device_lost`, `out_of_memory`, `busy`, `invalid`, `unsupported`, `compile` or `surface_lost`. For display errors, the op is prefixed with the phase: `open`, `start`, `present`, `service`, `rebuild`, `settings` or `surface`. The GPU owner's fixed failures have their own kinds, such as `owner_stopped`. The code joins the words of the error's fixed leading phrase with `_`, such as `AHardwareBuffer_allocation:-22`. A Vulkan call failure becomes `vk:<call>:<result>`. A value after the phrase is kept only when it is a number, an identifier or an errno. Quoted values, structures, driver text and anything that could be a path are dropped.

An `out_of_memory` failure retains the Vulkan call and result when available.
Allocator failures without a Vulkan result report the resource kind and requested
bytes. Android hardware buffer allocation failures retain the allocator status.

A Wine server exit is tagged `wineserver`, `exited` and `exit:<status>`. A force close from the game's UI stops the run as `user_force_close` rather than as a host error. Only a UI that goes away for another reason yields `ui_stopped`.

### REPORT-GAP-1 API gaps

**Rule**: Each Wine stub raise MUST enter one session-owned set, shared by every process and the debugger. Reports MUST derive `called` and terminal API failures from this state, with `imported` empty on Wine. Lists MUST contain at most 256 sorted, distinct, printable ASCII `module!function` names.
**Verification**: Test

Both guest `EXCEPTION_WINE_STUB` records and host syscall stubs feed the same set. Host-module ABI stubs and capability rejections also normalize into `called` across live and retired processes without mutating `failure`. Report construction lowercases module names and drops invalid entries; report validation rejects invalid names. Legacy ABI stubs retain their existing text classification while they still produce that diagnostic.

### REPORT-PERF-1 Frame time percentiles

**Rule**: Performance data MUST report 50th, 95th and 99th frame-time percentiles by nearest rank, rounded to 0.1 ms. Individual frame times MUST NOT be reported.
**Verification**: Test

Performance data may also include long-frame counts (`>= 50 ms`, `>= 250 ms`), CPU execution-form percentages, up to 8 top cliff counters, and peak heap MB.

### REPORT-DIAG-1 Non-fatal diagnostics and hang snapshots

**Rule**: Reports MAY include bounded path-free `hang` and `diagnostics` blocks without message bodies or guest text. Reports opened during play MUST capture a live snapshot from the running session. If the execution thread misses its timeout, the snapshot MUST record `exec_thread_responsive: false`.
**Verification**: Test

A missed 1.2-second snapshot deadline is diagnostic evidence only. A disconnected reply channel leaves responsiveness unknown. An unavailable live snapshot MUST NOT fall back to evidence from an earlier run.

The `hang` block captures thread states, blocked APIs, up to 6 anonymized stack frames per thread, idle wait share, and top boundary counters. It is collected on live snapshots, terminal failures, force-closes and stalls. The `diagnostics` block holds path-free capability warnings, rejected probes, `err`/`fixme` Wine channel counts without bodies, and detected export hook forms. It may also hold handled exception counts, active graphics/audio/video fronts, allowlisted standard-font substitutions, window counts, and non-fatal host panics.

### REPORT-SITE-1 Crash sites

**Rule**: CPU failures MUST name the faulting PC and up to 12 anonymized stack frames as `module+0xoffset` or `module!function+0xoffset`. Modules MUST be labeled `exe`, their Wine filename, or `game#` plus eight source-file SHA-256 hex digits. Absolute addresses MUST appear only outside mapped modules.
**Verification**: Test

Wine distribution modules are symbolicated from identity tables when available. At most one `iced_x86::Code` enum name may identify the faulting instruction form without bytes or operands. Game modules are hashed only while constructing a failure report. When source bytes cannot be read, their label is `game` without a hash. Access addresses use the same formatter. Stack frames follow the EBP frame chain inside the guest stack and supplement with return addresses following CALL instructions in mapped images.

### REPORT-TIME-1 Run timeline

**Rule**: Timelines MUST record first window, frame, audio, video and input milestones once, in milliseconds since guest startup. Missing milestones MUST be absent. Timelines MUST include presented frame count, last frame time when present, and run duration.
**Verification**: Test

Window means a top-level window shown; audio means rendered non-silent audio; video means a published video frame; input means hardware input delivered to Wine. Frame timestamps come from the shell’s existing frame observations and survive diagnostic metric resets. `end` excludes report construction and file output.

### REPORT-PLAT-1 Platform and settings

**Rule**: Platform MUST include OS major version and hardware model identifier. Graphics MUST contain API, adapter name, vendor, device, driver and selected binding tier from the GPU device. Settings MUST record launcher choices that select host execution paths, without file paths or font names.
**Verification**: Test

Apple model identifiers use `hw.model` on macOS and `hw.machine` on iOS; Android uses `ro.product.model`. iOS reports also record whether the signature carries the memory extension (IOS-MEM-4) and the address space the launch reservation saw (IOS-MEM-5), as `0x` hex addresses. OS versions use `kern.osproductversion` on Apple and `ro.build.version.release` on Android. Metal uses its adapter model as device identity, never its registry ID; Vulkan uses vendor and device IDs. Tiers are `metal`, `bindless`, `push_descriptors` or `descriptor_sets`.

The summary builds its typed settings once from the end-of-run display mailbox, game view and options. It holds upscaler, scaling, fast-forward mode, custom-font file and override counts, font smoothing and disc count. Headless runs omit display and game-view settings. When the player changes advanced settings, `tuning` records the launch overrides as flags, a codec mode and an optional row worker count. `system` records the region, the Windows version and the date offset. It tells a device time zone from a named one, counts variables and notes a custom SoundFont. The report uses this snapshot and adds the frontend’s current touch mode. Reports without a run use current launcher settings.

Choices are `off|anime4k|cunny|artcnn|k7` for upscaling, `fit|integer|stretch|custom` for scaling, `hold|toggle` for fast-forward, and `direct|trackpad` for touch mode.

### REPORT-ISSUE-1 Player symptoms

**Rule**: Report issues and the issue template MUST share the symptom enum. Performance details MUST appear only for `stutter`.
**Verification**: Test

Symptoms are `no_start`, `freeze`, `crash`, `stutter`, `graphics`, `sound_video`, `input`, `save`, `heat`, and `other`.
For `stutter` the player may select all six performance details together. The launcher preview and the Worker accept the same selection.

## Saving

### REPORT-SAVE-4 Game failures

**Rule**: Only a confirmed game crash may automatically open the report form while the player is on the launch or game screen. Normal exits, cancellation and ordinary user stops MUST NOT prompt for feedback. Only main executable crashes and automatic Wine debugger requests qualify for a local crash archive, including before the first frame.
**Verification**: Test

The launcher offers an editable issue draft and keeps the latest validated, title-free crash report per game in local storage. A successful run leaves it intact. The runtime sets `run.crash` to `main` for an unhandled main-process exception or `winedbg` for automatic postmortem debugging. An exit code alone does not qualify. An unavailable graphics adapter uses `unknown` identity fields on failure, so opening a report never needs to restart a failed GPU.

The form preselects the symptom and offers retry, return and relevant repairs without requiring submission. Without a confirmed crash, failed starts and abnormal exits MUST show recovery actions first. This includes zero-frame exits, nonzero status codes, missing components, and blocking file or save errors. The launcher prepares a draft only when the player chooses to report the problem. Only the player selects a freeze. A force close, a static scene or a snapshot timeout alone MUST NOT prompt for feedback or select a freeze. Static scenes can wait indefinitely for input. Scripts retain their console output and a successful setup proceeds to executable selection. Save conflicts and version mismatches still ask the player which data to use.

Rejected launches use current settings without borrowing another run or its draft notes. Local error messages and repair details stay outside the report. If the executable cannot be identified, the form keeps its repair actions and offers a blank public issue template.

The report form and report history share the saved crash snapshot. The draft uses the captured executable identity, platform, settings and run evidence even if the game is offline or removed. Players can include a linked title, describe the game version and patches, and add a note without changing the archive. The local game ID and time of the crash stay on the device.

Deleting a single local crash report takes effect immediately. Clearing the entire archive requires confirmation. Deleting one entry leaves other crashes, anonymous submissions and withdrawal credentials intact.

### REPORT-SAVE-1 Saved file

**Rule**: The launcher MUST save reports in the user's download folder or, on iOS, in `Documents/Reports` visible in Files. It MUST use `adv-report-YYYY-MM-DD.json`, adding `-N` when that name exists. Saving MUST NOT overwrite an existing file.
**Applies to**: Launcher
**Verification**: Review — `save_report` opens files with `create_new`, and no test covers the download folder.

### REPORT-SAVE-2 Issue delivery

**Rule**: Opening an issue MUST prefill its title and body from the validated report, including the symptoms and any included note. If the encoded URL exceeds 8000 characters, the launcher MUST save the full JSON under REPORT-SAVE-1 and keep the draft within the limit. The button label MUST remain the same for both cases.
**Verification**: Test

The launcher opens an editable issue draft through GitHub's `title` and `body` URL parameters. Short drafts include pretty JSON in the body, and larger reports fall back to single-line minified JSON to stay within 8000 encoded characters. When even minified JSON exceeds the limit, the draft embeds a triage summary while the launcher saves the file and copies the JSON block. The manual issue form is `game-issue.yml`.

The report form has one field for the game version and any patches. The executable's file version stays separate. With a verified VNDB ID and the title selected, this field supplies `title.edition`. Otherwise, the launcher prefixes the note with the version and patches, without adding the game name. The combined note stays within REPORT-FMT-3. Removing the optional description leaves the version and patches intact.

The email and GitHub drafts show the version and patches separately from the description. Both drafts and local exports allow an empty version field. Archived crash reports omit the title, so their quick actions suggest adding these details to the draft.

The buttons below the note show only the channel names, Email feedback and GitHub Issue. The form suggests attaching screenshots, diagnostic reports or redacted logs to help maintainers investigate and reply sooner.

On Android and iOS, the launcher MUST open the issue URL in a browser rather than handing it to the GitHub app.

### REPORT-SAVE-5 Private email

**Rule**: The launcher MUST offer an editable email draft from the report form and from each saved crash, including crashes already submitted anonymously. The draft MUST use only included fields. Opening a draft or exporting an attachment MUST leave anonymous submissions and withdrawal credentials untouched.
**Verification**: Test

The user can copy the recipient, subject and body separately. The body includes selected performance details even when the player sends no attachment. The launcher opens a mail app only for the project mailbox and encodes subject and body separately. Long drafts remain available for manual copying. Attaching a report uses REPORT-SAVE-1 and optionally REPORT-SAVE-3. Email reveals the sender address to the maintainer and cannot be withdrawn from report history.

### REPORT-SAVE-3 Mobile sharing

**Rule**: The launcher MUST let the user open the system share sheet for a saved report. Only a validated report file in the directory specified by REPORT-SAVE-1 MUST be passed to the sheet.
**Applies to**: Android, iOS
**Verification**: Review — the platform share sheet requires the mobile app.

## Anonymous delivery

### REPORT-SEND-1 Explicit submission

**Rule**: Uploading the selected report MUST require an explicit player request. The service MUST accept only validated reports up to 256 KiB. Retrying identical content with the same credential MUST create at most one private object.
**Verification**: Test

Before anonymous submission, the player MUST enter the game version and patches or select “Not sure”. Whitespace alone leaves submission disabled.

The launcher validates the report and checks the service schema with a credential-free HEAD request before sending it to `https://reports.hitode.moe/v1/reports`. Crash capture, saving, sharing and issue drafts never trigger upload. The browser preview simulates delivery locally. The Worker validates with the same Rust report types compiled to WebAssembly. There is no public read or listing endpoint.

The local game ID and crash time identify one archived crash across edits. A confirmed receipt marks that crash as sent and blocks another upload until withdrawal succeeds. An unconfirmed receipt allows an identical retry. A later crash of the same game can be submitted independently, even if the report bytes match.

### REPORT-SEND-2 Withdrawal

**Rule**: The launcher MUST persist a per-report withdrawal credential before upload and retain it on uncertain delivery. The service MUST require that credential to withdraw the matching report. The launcher MUST remove the receipt only after confirmed withdrawal or definitive rejection of the first upload.
**Verification**: Test

The receipt holds a local game identifier, timestamp, symptom, content digest, status and random credential. Only the native launcher reads the credential. The Worker derives the object identifier from the bearer credential, independently of the installation secret and deduplication key. Withdrawal replaces the report and its metadata with an empty marker to reject late retries. The bucket lifecycle expires both after 90 days. Report history groups anonymous submissions, including unconfirmed requests, separately from local crash reports. Clearing local crash reports MUST NOT remove withdrawal credentials. Clearing app data loses the ability to withdraw. Withdrawal does not affect files or public issues shared separately.

### REPORT-SEND-3 Daily digest

**Rule**: The scheduled Worker MUST summarize the preceding UTC+8 calendar day and skip empty days. It MUST exclude withdrawn reports and player text. Concurrent triggers MUST share one delivery claim per day.
**Verification**: Test

The daily summary contains counts by platform and symptom. Each upload includes these fixed categories as private object metadata. Withdrawal clears the metadata. The digest uses a conditional write to reserve the date and releases that reservation on delivery failure.

### REPORT-SEND-4 Failure reasons

**Rule**: The launcher MUST report a storage failure only when reading or writing a receipt fails. A delivery task that ends abnormally MUST surface as an unconfirmed result and MUST NOT block later submissions or withdrawals.
**Verification**: Test

On Android, report delivery trusts the system certificate store directly, like every other HTTPS connection of the launcher. The TLS library's platform verifier needs JNI setup there and panics during the handshake without it.

Withdrawn: none
