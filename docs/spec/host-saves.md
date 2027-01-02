# Host persistence and saves

ID prefix: HOST-SAVE

This spec covers host file persistence, tracked save profiles, save sets and cross-device save synchronization. [host.md](host.md) covers the rest of the host shells, [host-library.md](host-library.md) covers the game library and network games, and [README.md](README.md) explains the format.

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


Withdrawn: HOST-SAVE-1
