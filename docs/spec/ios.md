# iOS player

ID prefix: IOS

This spec covers the iOS player. iOS 26 and later with TXM set the design baseline. There an app cannot create executable memory, so the JIT needs a debugger such as StikDebug. Rules shared with the other hosts are in [host.md](host.md), and the a64 engine rules in [a64.md](a64.md).

### IOS-JIT-1 Debugger-prepared code pool

**Rule**: A debugger still attached 500 ms after CS_DEBUGGED MUST prepare the pool as one read-execute region through StikDebug's universal calls, then detach. A debugger already gone MUST leave the pool self-mapped before iOS 26 and Tier 0 on iOS 26 and later. The pool MUST retry later if no debugger was found, but MUST stop breakpoint retries once a debugger detaches.
**Applies to**: iOS
**Verification**: Test — gdb-remote transcripts cover allocation, page writes and detach; preparing a real region also needs device review.

iOS 26 with TXM is the baseline: there the app cannot create executable memory itself, so the universal script prepares every page before detaching. A vm_remap alias of that region is the write view. The debugger marks each 16 KiB page. Free VA is measured from unmapped gaps in `[min_address, max_address)` and bounded by the largest contiguous dual-view fit. Limited maps cap the pool at 128 MiB while leaving 128 MiB or half of free VA available. Jumbo maps scale above 128 MiB only while leaving 4 GiB VA free, and never drop below the limited-map VA budget. From iOS 26 the pool also uses at most a quarter of available process memory and leaves at least 128 MiB. If VA bounds or TXM memory cannot be queried, sizing falls back to a 32 MiB cap. Adaptive sizing tries 512, 384, 256, 128, 96, 64, 48, 32, 16 and 8 MiB in order. If a larger allocation, mapping or alias fails while attached, the debugger returns 0 in `x0` and sizing steps down. `ADV_A64_CODE_POOL_MIB` requests a specific size within the same limits. If no tier fits or the request is unsafe, the player detaches and uses Tier 0. Strict pools of 16 MiB or less start leases at 4 MiB so two guests can share JIT. A debugger without that script only attaches and detaches, which leaves CS_DEBUGGED set; a breakpoint then would kill the process. Before iOS 26 that flag is enough, as StikJIT's integration guide says for devices without TXM. The app then maps its pages read-write and adds a read-execute alias. On iOS 26 TXM cannot be ruled out from the app, so a scriptless grant stays Tier 0.

Inside LiveContainer, StikDebug can also start the player under the debugger on iOS 17.4 and later, and the player prepares the pool at launch. An attached debugger slows the whole startup several times over, so preparing first keeps that window short. `tools/ios/jit_launch.py` serves the same calls from a Mac with StikDebug's gdb-remote packets, writing pages only on iOS 26 and later, where TXM needs them.

### IOS-JIT-2 Embedded debugger extension

**Rule**: On iOS 17.4 and later, the launcher MUST use a separate debugger extension with local RPPairing credentials and a loopback VPN when permitted. The helper MUST mount the DDI, serve IOS-JIT-1 for the player, and detach, including on failure. Before iOS 17.4 the launcher MUST accept external JIT grants, including after startup.
**Applies to**: iOS
**Verification**: Test — WireGuard configuration, UDP reflection and debugger transcripts. Pairing, mounting and extension activation also require review on a sideloaded device.
**Basis**: IOS-JIT-1

`apps/adv-jit-helper` is a Rust static library linked into `HitodeJIT.appex`, registered at `com.apple.ar.viewer` and launched through Foundation's private NSExtension API. The player sends credentials from Documents/pairingFile.plist over a loopback connection authenticated with a fresh random token delivered in the extension request. Settings imports that file through the document picker and rejects lockdown pairing records, which cannot open the tunnel. Enable Developer Mode and connect a local loopback VPN before activation.

On supported installations, Settings MUST offer WireGuard export even after JIT activation. The profile MUST use `Address = 10.7.0.2/32` and `AllowedIPs = 10.7.0.1/32` with a localhost endpoint and no persistent keepalives. Only one export MAY run at a time. The launcher MUST remove the temporary profile when sharing completes, is cancelled or fails.

Initial setup MUST store an available UDP port on `127.0.0.1` in `51821..=59999`, preferring `51821`. Enabling JIT MUST use the saved port without changing it. The launcher MUST remember a reported port conflict across restarts until JIT succeeds or export changes the port. Export MUST retain both keys and select a different available port only if the saved port is occupied or has a pending conflict.

The launcher sends the helper’s private key and the WireGuard app’s public key over the authenticated channel only for enable requests. The helper binds before connecting and closes the socket when the request ends. For data from a previous session, the helper MUST initiate a fresh handshake and send timed retries to the pending loopback address. Only an authenticated exchange MAY establish the peer. The helper MUST reflect only authenticated IPv4 packets from `10.7.0.2` to `10.7.0.1`, swapping the addresses without changing other fields. Other VPNs providing the same loopback destination MUST work even when WireGuard credentials or the UDP port are unavailable. A bind failure MUST prompt re-export only if initial service discovery cannot reach `10.7.0.1`. Connection failures after pairing MUST NOT report a port conflict.

Each pairing probe times out after 3 seconds. iOS 27 picks the RemotePairing port anew at each boot. So before each request, the launcher browses `_remotepairing._tcp` over Bonjour for at most half a second. It stops at the loopback instance, which is this device's own, and resolves it within one second. Instances on other interfaces belong to other devices. The helper tries the advertised port, the last port that worked, then 49152. A refusal or a non-RemotePairing answer moves it to the next port. If none answers but lockdown's port 62078 does, it probes every other open port from 49152 to 65535, as Henge does. A port that rejects the pairing file ends the search. Errors list the ports tried. DDI files are cached in the extension's Application Support, downloaded from one pinned DeveloperDiskImage revision with jsDelivr as a fallback. Settings shows whether they are present and offers the download separately, because the loopback VPN can displace the user's usual VPN. The helper uses a personalized DDI before iOS 26.4 and a cryptex DDI from iOS 26.4. It follows StikJIT's session order, which iOS 27 accepts. It reads the iOS version from its own process. Lockdown opens only to personalize an image. One tunnel checks and mounts the DDI, and a fresh tunnel opens the instruments hub and then debugproxy. A failure names the stage it happened in and the underlying I/O error. Before iOS 26 it attaches and detaches; from iOS 26 it serves the universal protocol and writes every code page. A stop that is not a JIT request resumes the player with its own signal, as it would arrive without a debugger. The system developer services perform pairing verification and image personalization. LiveContainer builds that host guest extensions run the helper too, once the app's helper process support is on. Otherwise the request fails, and settings name that switch and StikDebug's Launch with JIT instead.

The helper verifies detach-on-error and no-ack negotiation before attaching. Both debuggers send at most 16 page writes before reconciling every reply. The helper reserves time for draining, detaching and closing the tunnel on failure or timeout.

The launcher reports progress and failures, and marks JIT ready only after preparing the player's code pool. On eligible TrollStore systems, Open with JIT attaches and detaches, leaving CS_DEBUGGED for the self-mapped path in IOS-JIT-1.

A game started before the pool is ready stays on Tier 0 for its whole run. So by default, when the embedded helper is available, a launcher with debugging permission and an imported pairing file requests JIT when it opens. It asks again on returning to the foreground after a failure. For supported signatures, the library banner strongly recommends JIT until it is on. The launch screen waits for a request in progress and otherwise recommends JIT once per session. The "JIT reminders" setting in Settings defaults to on; turning it off or choosing "Don't remind me again" on the library banner persistently hides both the banner and game-launch advice.

### IOS-JIT-3 Signing capability

**Rule**: Before starting a JIT request or helper operation, the launcher MUST check the running host's signed `get-task-allow` entitlement. Unsupported signatures MUST receive an explicit development-signing instruction in settings and any visible JIT advice. Unsupported installations MUST NOT automatically request JIT or start DDI checks or downloads.
**Applies to**: iOS
**Verification**: Review — signed entitlement queries require a sideloaded device, including the host process inside LiveContainer.

The check uses Security's `SecTaskCopyValueForEntitlement` for the current process rather than inferring capability from certificate names or embedded profiles. Pairing files remain ordinary app data; possessing one does not grant debugging permission. Development-signed apps require Developer Mode to launch. The TrollStore package embeds the same `get-task-allow` entitlement so TrollStore can offer Open with JIT.

### IOS-MEM-1 Compact window

**Rule**: iOS, and other hosts with `ADV_A64_COMPACT_WINDOW=1`, MUST give the guest only `[0, 2 GiB)` of a 4 GiB-aligned window. The upper half MUST stay inaccessible, or without room elsewhere hold the `Memory::ptr` alias, open only on committed pages. The lower guard MAY be a range the kernel will not allocate where no mapping's maximum protection allows access.
**Applies to**: AArch64
**Verification**: Test

2 GiB is the user space of 32-bit Windows. The dyld shared region ends at `0x3_0000_0000` in padding whose maximum protection is none, and that padding serves as the lower guard. Without the kernel's jumbo map (IOS-MEM-4), an app on a device with more than 3 GiB maps only up to `0x4_5800_0000`. Those 5.4 GiB hold one window but not a window and a separate alias. A compact window search tries aligned bases from the kernel placement, upward on Darwin and downward on Linux and Android. It reserves one window at a time.

Translated code reaches the whole 4 GiB from `x27`, so the upper half decides what an address past the guest's space does. While it is inaccessible, such an access faults as on Windows. A tight window holds the alias and still faults for the common stray pointers. Small negative ones and those just past 2 GiB fall on pages no program commits. An address exactly 2 GiB above a committed page reaches that page's bytes there. `ADV_A64_COMPACT_WINDOW=tight` runs this layout on other hosts.

### IOS-MEM-2 Shared compact window

**Rule**: Memories made on one thread MUST share one compact window that holds one memory's views at a time. A memory MUST map its views back, restoring the window view's protection, before `range` accesses, mapping changes, execution, host-call returns and its drop. Pointers into the window MUST NOT be kept across another process's scheduling turn or cross-process window access.
**Applies to**: AArch64
**Verification**: Test

The family runs one process at a time. Every window starts at guest address 0, so `x27`, the alias and translated code stay valid across turns. A launcher that starts a game and waits switches only during their startup requests; mapping back takes about 40 µs.

### IOS-MEM-3 Window reserved at launch

**Rule**: The iOS app MUST reserve the compact window before anything else at launch and keep it until exit. A family MUST take it while no other family holds it, and its last memory MUST hand the range back still reserved.
**Applies to**: iOS
**Verification**: Test

Without the jumbo map, the app's address space ends 5.4 GiB past the dyld shared region. WebKit reserves its 2 GiB JavaScript heap at the start of that range once a webview loads, after which no 4 GiB-aligned window fits. Reserved first, the window leaves WebKit to run without that heap.

### IOS-MEM-4 Memory extension

**Rule**: The iOS app MUST declare `com.apple.developer.kernel.increased-memory-limit`, and every published IPA MUST carry it in an ad-hoc signature naming no signer. The launcher MUST check its signature for it and, when missing, explain the reinstall once in a dialog, then warn in settings and the library. Failed window reservations MUST read as the same instruction, and iOS reports MUST record whether the extension is present.
**Applies to**: iOS
**Verification**: Review — signed entitlement queries require a sideloaded device, including the host process inside LiveContainer.

The extension raises the memory limit. Where the device tree sets an entitled memory limit or app swap, it also grants the jumbo map, which ends at `0xf_c000_0000`; elsewhere the kernel ignores the extension. The jumbo map leaves room for the window and everything mapped after it. Inside LiveContainer the host process is LiveContainer's, so LiveContainer's own signature carries the extension. Installers that re-sign the app read its declared entitlements and enable the capability on the user's App ID. iloader 2.4.1 enables it for every app it installs, and free development teams may use it. Installations made before this rule lack it, so the dialog reaches upgrading users. The check uses the same `SecTaskCopyValueForEntitlement` query as IOS-JIT-3. The TrollStore package also declares extended virtual addressing, which grants the jumbo map on every device; sideload installers drop it.

### IOS-MEM-5 Address space record

**Rule**: The launch reservation MUST record the mappable range's end and the window's base, logged and carried in iOS reports. Without a window, the record MUST also hold up to 16 merged mapped ranges above the lowest candidate. A failed reservation with the memory extension MUST ask for a report instead of a restart.
**Applies to**: iOS
**Verification**: Test

The record tells apart a device whose kernel withholds the jumbo map (IOS-MEM-4) from one where something else holds the candidate ranges. Only the layout at launch shows this, before WebKit and the game map more. A restart repeats the same launch, so it cannot help.

### IOS-APP-1 Game folder access

**Rule**: Game imports MUST read folders selected through Files at their original locations by default. External directory permissions MUST persist as bookmarks and be restored before library access. Coordinated reads MUST make cloud files locally readable before discovery and game launch.
**Applies to**: iOS
**Verification**: Review — the Files picker and iCloud downloads run only on a device.

The launcher holds selected directories' security scopes while it runs. Game folders remain at their selected locations, and games write them in place. Per HOST-LIB-5, what games write elsewhere lands on drive C: in the app's Documents. The registry stays in the shared prefix in app data, so deleting the app removes both. Finder file sharing also places games in Documents, where the launcher reads them in place.

### IOS-APP-6 Copying on import

**Rule**: With copying on import enabled, the launcher MUST have Files copy the picked folder and keep the copy below `<app_data_dir>/imports`. Importing and running it MUST NOT need a security scope or a bookmark.
**Applies to**: iOS
**Verification**: Review — the Files picker runs only on a device.

> Note: some signatures, such as shared development certificates, get no security scope for picked folders. A copying picker limited to folders fails a UIKit assertion. One that allows other types offers the open folder only with multiple selection.

Managed game copies stay below the app data directory. If re-signing changes the iOS data-container path, startup rebinds saved managed-copy paths by copy ID and relative location. It verifies installed executables remain inside the same copy and rebinds pending setup records only at the copy root. Storage cleanup preserves an association only when the saved iOS container differs from the current one and the copy ID matches.

### IOS-APP-7 Advice to copy on import

**Rule**: Until a folder was read in place, the launcher MUST offer copying before the picker opens when the signed `application-identifier` names another bundle. It MUST also offer copying when access to a picked folder is denied. The first pick that returns nothing MUST offer it too, unless the launcher already did.
**Applies to**: iOS
**Verification**: Review — signed entitlements and denied picks need a sideloaded device.

> Note: Files may ignore Open without telling the app when the identifiers differ, so an error message alone never reaches those users.

### IOS-APP-2 Native view

**Rule**: The game view MUST present through the Core Animation compositor above a black base and leave scaling to Core Animation under HOST-VIEW-9. It MUST report its pixel size from layout. A display link MUST publish the vsync grid for guest refresh pacing and remain paused without pending frames under HOST-SES-10.
**Applies to**: iOS
**Verification**: Review — UIKit layout and the display link run only inside an application.

IOSurface contents MUST attach through the Core Animation compositor after GPU completion, preserving the existing display link. Scale changes MUST reach the owner through the settings mailbox and apply on the main thread through the compositor notifier; transaction completion MUST poke the owner to advance held frames and releases.

### IOS-APP-3 Touch routing

**Rule**: The game view and the launcher's webview MUST share one container whose hit test asks the overlay Router for each new touch. UIKit then keeps that target for the touch's lifetime. The overlay MUST own all touches while no game runs, and the webview MUST be hidden while a game runs and the overlay draws nothing.
**Applies to**: iOS
**Verification**: Review — UIKit hit testing runs on a device; the overlay Router has unit tests.

A mouse follows AND-APP-14 and a hardware keyboard AND-APP-20. The game view is first responder during play and becomes it again when the overlay's keyboard claim ends. The app declares `UIApplicationSupportsIndirectInputEvents`, without which UIKit presents a mouse as a finger and names no button.

During play, a completed inward swipe from either side edge MUST dismiss the top launcher layer or open the pause menu. Recognized swipes MUST NOT reach the game as touch input. The bottom system gesture area MUST stay outside this gesture.

Outside play, a left-edge swipe MUST return one layer when a destination exists. The game management sheet MUST support swiping its grabber down to dismiss one layer.

### IOS-APP-8 Empty library transitions

**Rule**: The placeholder cards MAY animate only on the first empty library mount and only outside a page transition. Returning to the empty library MUST show the cards in their resting positions.
**Applies to**: iOS
**Verification**: Test — the launcher motion test covers the animation conditions. The transition handoff also needs device review.

### IOS-APP-4 Game sessions

**Rule**: The launcher MUST create and drive at most one session on the main thread, pausing on inactivity, audio interruption or overlay pause under AND-APP-15. During play, the app MUST disable idle sleep, hold landscape and hide the status bar. System edge gestures MUST require a confirming swipe, with home-indicator auto-hiding disabled so touches do not reveal it.
**Applies to**: iOS
**Verification**: Review — sessions need UIKit's main run loop, which only an application provides.

### IOS-APP-5 Audio session

**Rule**: The app MUST use the playback audio category, which the silent switch does not mute. It MUST activate the session at launch, on becoming active and when an interruption ends. Audio focus MUST be held exactly while that activation succeeds.
**Applies to**: iOS
**Verification**: Review — audio sessions and interruptions exist only on a device.

Activating on becoming active also recovers from interruptions the system never reports ending, such as another app's playback.

Withdrawn: none
