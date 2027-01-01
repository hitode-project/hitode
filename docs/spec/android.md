# Android player

ID prefix: AND

This spec covers the Android player: its package, its lifecycle and input, and the native game view. `adv-shell` implements the view and session, and `apps/adv-launcher` hosts them with a transparent webview above a SurfaceView. Rules shared with the other hosts are in [host.md](host.md).

### AND-APP-1 Package identity

**Rule**: The Android launcher package MUST be `org.hitode.launcher` and MUST declare `MainActivity`. It MUST target API 36, require API 29 or later, and package only `arm64-v8a` native libraries. Game mode MUST hold landscape orientation, immersive system bars and screen wakefulness, restoring launcher mode when the game ends.
**Applies to**: Android
**Verification**: Check — launcher Gradle configuration and merged APK manifest; device review for game mode.

### AND-APP-2 16 KiB alignment

**Rule**: Every ELF LOAD segment in the APK MUST be aligned to at least 16 KiB. Shared libraries MAY be compressed, so the installer extracts them; a stored library's ZIP data MUST start on a 16 KiB boundary.
**Applies to**: Android
**Verification**: Test — `tools/android/check-apk.py` verifies ELF and ZIP alignment, with authored fixtures in `test_check_apk.py`.

### AND-APP-3 Background

**Rule**: Moving to the background MUST pause execution and stop audio, and returning MUST resume them. Input MUST require both the lifecycle and the audio focus handshakes. Inputs from before a pause MUST be invalidated by generation.
**Applies to**: Android
**Verification**: Test

### AND-APP-4 Input queue

**Rule**: The input queue MUST be bounded. A Ctrl release MUST take effect at once and supersede a queued press.
**Applies to**: Android
**Verification**: Test

### AND-APP-8 Thread priority

**Rule**: The player MUST NOT pin threads to cores or use real-time priority. The report MUST record the actual nice value of the execution thread and any failure to set it. Interactive threads follow HOST-SES-13.
**Applies to**: Android
**Verification**: Review — thread priority depends on the device.

### AND-APP-21 Performance hint periods

**Rule**: The execution owner MUST report new work to an active performance hint session at slice boundaries after 25 ms of non-idle work. Reports MUST exclude host idle, helper credits, paused time and work already reported for that frame. Pointer moves MUST NOT consume the cooldown for discrete input hints, which follow dispatch through the input sequencer.
**Applies to**: Android
**Verification**: Test

All processes on the execution owner share one measurement interval. Successive in-frame reports are at least 30 ms apart. Completion reports the remainder, if any. Each period is capped at 250 ms. The first frame establishes the baseline, including after resuming. The session uses the same 12.5 ms target for every period. A wake or workload increase can request a CPU reset and increase once per frame where supported. Sustained heavy work continues reporting durations without repeating transition hints.

### AND-APP-9 Game import

**Rule**: Direct access MUST use writable external-storage volume real paths, while other folders MUST copy through SAF into private storage before discovery. Copies MUST report byte progress, publish complete by same-parent rename, and remove temporary directories on failure or cancellation without modifying sources. Shared Rust library, settings and playtime storage MUST live under `app_data_dir`, and `reveal_path` MUST open only external-storage volume folders, in DocumentsUI.
**Applies to**: Android
**Verification**: Test — permission screens and SAF providers also require device review.

API 30+ grants direct access through `MANAGE_EXTERNAL_STORAGE`. API 29 uses legacy external-storage permissions with `requestLegacyExternalStorage`, where only primary storage is writable and removable volumes stay copied through SAF.

### AND-APP-10 Native view

**Rule**: Android views MUST acquire host `ANativeWindow` handles, present through Vulkan without readback, and stop rendering when no surface exists. Choreographer MUST follow pending content and reported periods, and display rate requests MUST follow HOST-SES-11.
**Applies to**: Android
**Verification**: Test

SurfaceControl MUST retain its own window reference. Window replacement and loss MUST poke the owner without waiting for a guest frame. Replacement MUST rebuild only the compositor, retaining detached leases and display pools while presentation is suspended. Rebuilding MUST reattach the same images without encoding, and the owner MUST run at `PRIORITY_DISPLAY` without core affinity.

Direct swap damage on Mali MUST cover whole tiles in buffer coordinates, clipped to the buffer edges before any display transform. Other SurfaceControl layers keep the planner's coverage. A damage extent that differs from the buffer requires a whole-buffer hint.

If an RGB buffer allocation or import reports unavailability or memory exhaustion
with Qualcomm UBWC enabled, the pool tries the same size once without UBWC.

Choreographer callbacks MUST publish display refresh timestamps and periods to the shared vsync grid for guest pacing. When `AChoreographer_registerRefreshRateCallback` is unavailable on API 29, the loop MUST infer the display period from consecutive un-gapped callbacks instead of assuming 60 Hz.

### AND-APP-11 Touch input

**Rule**: Touch coordinates MUST match the scaled viewport and clamp to canvas edges. Touches MUST reach the guest only as the gestures of AND-APP-14.
**Applies to**: Android
**Verification**: Test

### AND-APP-12 Touch routing

**Rule**: Each Android pointer MUST retain the overlay Router target selected at its press until its release or `ACTION_CANCEL`. Hit testing MUST divide view pixels by display density, with the overlay owning all input when no game runs. Game pointers MUST forward their ID, action and view coordinates through JNI, while overlay pointers MUST dispatch to the webview.
**Applies to**: Android
**Verification**: Review — MotionEvent dispatch runs on a device; the overlay Router has unit tests.

### AND-APP-20 Hardware keys

**Rule**: A hardware key MUST reach the game unless the overlay claims the keyboard. Its release MUST go where its press went. Back, volume and media keys MUST stay with the system.
**Applies to**: Android, iOS
**Verification**: Test

The system repeats a held key. A repeat stays out of the game when the game did not get the press. So the Enter that closes a prompt does not also advance the text. A keyboard or receiver may call itself a gamepad. It counts as one only with face buttons, and its arrow keys stay keys.

### AND-APP-13 Game sessions

**Rule**: The launcher MUST create and drive game sessions on the activity's UI thread, at most one at a time, using the SurfaceView's current window. A session MUST be paused while the activity is paused, audio focus is lost or the overlay holds a pause. Game mode MUST begin when a session starts and end when it finishes, hiding the trackpad cursor.
**Applies to**: Android
**Verification**: Review — sessions need the activity's looper and SurfaceView, which only a device provides.

Audio focus requests MUST allow platform ducking, revoking focus only on `AUDIOFOCUS_LOSS` or `AUDIOFOCUS_LOSS_TRANSIENT` and never pausing on `AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK`. Memory trim callbacks MUST release free display buffers only at `TRIM_MEMORY_UI_HIDDEN` or higher, or at `TRIM_MEMORY_RUNNING_CRITICAL`, ignoring moderate and low foreground trim levels.

### AND-APP-14 Shared mobile gestures

**Rule**: A one-finger tap MUST click left, one-finger vertical movement MUST turn the wheel and a three-finger tap MUST ask the overlay for the keyboard. A finger held still for 350 ms MUST press the left button and drag until it lifts, or open the quick radial in the letterbox. A two-finger tap MUST click right, and two fingers resting for 500 ms MUST open the quick radial.
**Verification**: Test

Direct mode acts where the finger lands. Predominantly horizontal single-finger movement without a hold is ignored, so it neither scrolls nor clicks. Trackpad mode moves a cursor drawn over the game with one finger, and taps and drags act at that cursor; two moving fingers turn the wheel there. In trackpad mode, tapping and touching down again within 250 ms and 20 points then sliding MUST drag with the left button held. Lifting that second touch without sliding still double-clicks. A 3-point deadzone keeps the trackpad cursor steady during taps and holds before smooth movement begins. Distances are in points (dp on Android), not pixels. A touch stays a tap or a long press within 10 points. The long press fires from a timer with a light haptic tick, so the finger need not move to start a drag. Arming a new gesture deadline wakes the session loop even when no input event is emitted. One wheel notch takes 16 points and is sent only whole, because games count WHEEL_DELTA units; fingers moving down scroll toward earlier content, as on a touch screen. A click moves the mouse to its point, then holds its button for 100 ms so games that poll the button state see it. A tap within 250 ms and 20 points of the previous one clicks the same point, which steadies double clicks. Extra fingers leave a drag or scroll alone, and cancellation releases a held button. Overlay mouse buttons and touch gestures track held masks separately. A touch tap or release never drops an overlay button that is still held. Changing the mode or pausing ends any gesture and releases the overlay's mouse buttons.

The quick radial opens with a light haptic tick. The mean travel of the fingers that opened it aims it, in points, and lifting one of them chooses. Extra fingers are ignored. Cancellation, a mode change or a pause dismisses it. Two fingers that lift before 500 ms still click right, and two that move still turn the wheel. The host wakes a hidden overlay before the radial can open. It does so after 300 ms of a two-finger rest, or once a finger lands in the letterbox. It lets the overlay hide again when the gesture becomes something else.

The overlay can lock Ctrl down, which a visual novel reads as skip. The next finger on the game lets it go and reaches the game no further, so stopping a skip never clicks. Fingers that land before that one lifts are ignored as well. A controller's confirm button or R1 also lets go, and that press is not sent. A pause lets go too, and the overlay clears every control that showed the lock.

A pen is a precise mouse, outside the finger gestures. Its tip presses left where it lands and drags until it lifts, holding a quick tap for 100 ms. A pen in hover range moves the mouse and shows the cursor. Hovering, a side-button click clicks right there, and a 500 ms hold opens the quick radial above the tip. The tip touching with the side button held clicks right there, or opens the radial after 500 ms. A press ends without a click when the pen leaves range or the window loses focus. The second button makes the tip press middle, and the eraser presses right. Fingers are ignored while the tip touches, and wide contacts for 500 ms after the pen was seen. A pen that only hovers leaves two-finger gestures alone. Apple Pencil's double tap and squeeze move the mouse under a hovering Pencil, then run an overlay shortcut. By default a double tap clicks right and a squeeze opens the radial. A gesture set to do nothing in Settings is ignored. Apple Pencil Pro ticks as a radial choice moves and taps firmer as it runs.

A mouse is a mouse, outside the finger gestures. It moves the guest's mouse without pressing. Its left, right and middle buttons press at once and hold until they lift, so a drag needs no wait. Its wheel turns the guest's in whole notches, with a partial turn waiting for the next. A trackpad's two fingers turn one notch per 16 points. The system draws its pointer, so the other cursors hide until a finger or a stick moves the mouse. A mouse press lets go of a locked Ctrl as a finger does. Pressing Ctrl on a hardware keyboard also ends the lock and then holds it. Clicks at the screen's edges are never system gestures.

A Bluetooth S Pen's eight air actions reach the activity as `KEYCODE_BUTTON_1` onwards, declared in `spen_remote_actions.xml`. Each runs an overlay shortcut, like Apple Pencil's gestures. A click with Ctrl locked only lets Ctrl go. While paused, only a pen shortcut bound to the menu works, closing it. Settings and the pause menu list air actions only on Samsung devices with an S Pen. A note says the pen needs air actions and gives the settings path that enables them. Apple Pencil's gestures are listed only on an iPad. Settings edits the shared set, and the pause menu can also give a game its own.

### AND-APP-16 Game screen layout

**Rule**: The game view MUST occupy the largest centred area no camera cutout reaches. It MUST report the presented frame, the cutouts, the corner radius and the system gesture edges to the overlay whenever they change. Overlay controls MUST avoid cutouts and rounded corners.
**Applies to**: Android, iOS
**Verification**: Test

Android controls can overlap system gesture edges; iOS controls stay outside them. When controls do not fit above and below the frame, each side group uses its own margin if it fits. Only the groups without room float over the game.

iOS publishes no housing geometry. An iPhone's is read from its safe-area depth. Under 30 points is a status bar, under 55 a notch of at most 210 points, otherwise a Dynamic Island of at most 126 points. Each takes the largest of its generation, so newer, smaller islands stay covered. The screen reports its own corner radius.

### AND-APP-15 Shared mobile lifecycle

**Rule**: Background and suspended states MUST pause guest execution and audio. Foreground execution MUST require audio focus and no overlay pause. Ending an interruption MUST NOT override background, suspension or overlay pauses.
**Verification**: Test

Suspension retains the lifecycle state to restore, including foreground/background changes received while suspended. Android pauses on full or non-duckable transient audio focus loss, keeping guest execution running during `AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK`. Its lifecycle and pause path invalidates input generations under AND-APP-3.

### AND-APP-17 Managed game files

**Rule**: Managed copies MUST open through a separate Files root, and games installed in drive C: through the drive root. The provider MUST NOT rename or delete top-level copies.
**Applies to**: Android
**Verification**: Test — opening folders in the system Files app also requires device review.

The provider MUST return the document path from the appropriate root so Files can open a managed folder directly. Missing documents MUST fail with `FileNotFoundException` instead of returning synthetic metadata. Selecting that root or one of its folders for import MUST use the existing managed path.

### AND-APP-18 System navigation during play

**Rule**: Android Back MUST dismiss the top launcher layer or open the pause menu during play. Direct swipes starting in system gesture or transient bar edges MUST NOT reach the guest. Immersive system bars MUST remain reachable by edge swipe during play.
**Applies to**: Android
**Verification**: Review — system Back and edge touch dispatch require an Android device.

Stationary completed taps in system gesture or transient bar edges MUST still click the guest. Overlay controls in system gesture areas ignore swipes. Tap-only controls activate on a completed tap. Holdable keys and mouse buttons activate on a completed tap or promote to a sustained hold after remaining stationary for 120 ms. Holdable overlay controls MUST suppress native WebView long-press recognition so sustained holds do not vibrate or cancel.

In the library, Android Back MUST dismiss only the top launcher layer, including a removal confirmation over the game management sheet.
On launcher pages, Android Back MUST use the launcher's navigation stack. It MUST defer to the system when that stack has no destination or layer to dismiss.

### AND-APP-19 Offline payloads

**Rule**: The APK MUST store the Wine archive without compression and deflate the General MIDI bank. The player MUST read both through Android's asset manager.
**Applies to**: Android
**Verification**: Test — `tools/android/check-apk.py` verifies payload compression, with authored fixtures in `test_check_apk.py`.

Withdrawn: AND-APP-5, AND-APP-6, AND-APP-7
