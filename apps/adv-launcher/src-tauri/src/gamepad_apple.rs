//! Event-driven external gamepad capture on macOS and iOS via `GameController.framework`.
//!
//! Listens to `GCControllerDidConnectNotification` / `Disconnect` and attaches
//! `valueChangedHandler` on each `GCExtendedGamepad`. A 60 Hz `NSTimer` runs
//! only while an analog stick mapped to cursor or wheel is actively deflected.
//! [`rumble`] plays a short transient through the controller's own haptics
//! (`GCDeviceHaptics` and Core Haptics) on controllers that have them.

use crate::gamepad;
use adv_shell::gamepad::{GamepadButton, GamepadStyle};
use block2::RcBlock;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, Bool, ProtocolObject};
use objc2::{MainThreadMarker, msg_send};
use objc2_foundation::{
    NSArray, NSDictionary, NSNotification, NSNotificationCenter, NSObjectProtocol,
    NSOperationQueue, NSString, NSTimer,
};
use std::cell::RefCell;
use std::ptr::NonNull;

#[link(name = "GameController", kind = "framework")]
unsafe extern "C" {
    static GCHapticsLocalityDefault: &'static NSString;
}

#[link(name = "CoreHaptics", kind = "framework")]
unsafe extern "C" {
    static CHHapticEventTypeHapticTransient: &'static NSString;
    static CHHapticEventParameterIDHapticIntensity: &'static NSString;
    static CHHapticEventParameterIDHapticSharpness: &'static NSString;
}

struct Attached {
    ptr: usize,
    id: String,
    controller: Retained<AnyObject>,
    buttons: [bool; 18],
    sticks: [f32; 4],
    /// The controller's `CHHapticEngine`, made on the first rumble. It shuts
    /// itself down when idle and restarts when a player starts.
    haptics: Option<Retained<AnyObject>>,
}

#[derive(Default)]
struct AppleGamepadHost {
    attached: Vec<Attached>,
    observers: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    tick_timer: Option<Retained<NSTimer>>,
}

thread_local! {
    static HOST: RefCell<AppleGamepadHost> = RefCell::new(AppleGamepadHost::default());
}

/// Starts observing `GCController` connections on the main thread.
pub fn setup() {
    if MainThreadMarker::new().is_none() {
        return;
    }
    let Some(cls) = AnyClass::get(c"GCController") else {
        return;
    };
    let center = NSNotificationCenter::defaultCenter();
    let queue = NSOperationQueue::mainQueue();

    let connect_name = NSString::from_str("GCControllerDidConnectNotification");
    let connect_block = RcBlock::new(|note: NonNull<NSNotification>| {
        let note = unsafe { note.as_ref() };
        if let Some(obj) = note.object() {
            attach_controller(obj);
        }
    });
    let connect_obs = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(&connect_name),
            None,
            Some(&queue),
            &connect_block,
        )
    };

    let disconnect_name = NSString::from_str("GCControllerDidDisconnectNotification");
    let disconnect_block = RcBlock::new(|note: NonNull<NSNotification>| {
        let note = unsafe { note.as_ref() };
        if let Some(obj) = note.object() {
            detach_controller(&obj);
        }
    });
    let disconnect_obs = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(&disconnect_name),
            None,
            Some(&queue),
            &disconnect_block,
        )
    };

    HOST.with_borrow_mut(|host| {
        host.observers.push(connect_obs);
        host.observers.push(disconnect_obs);
    });

    // Attach any controllers already connected before the app launched.
    let existing: Retained<NSArray<AnyObject>> = unsafe { msg_send![cls, controllers] };
    let count = existing.count();
    for i in 0..count {
        let controller = existing.objectAtIndex(i);
        attach_controller(controller);
    }
}

fn detect_style(category: &str, name: &str) -> GamepadStyle {
    let combined = format!("{} {}", category.to_lowercase(), name.to_lowercase());
    if combined.contains("dualsense")
        || combined.contains("dualshock")
        || combined.contains("playstation")
        || combined.contains("sony")
    {
        GamepadStyle::PlayStation
    } else if combined.contains("switch")
        || combined.contains("joy-con")
        || combined.contains("nintendo")
        || combined.contains("pro controller")
    {
        GamepadStyle::Switch
    } else {
        GamepadStyle::Xbox
    }
}

fn slug(name: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_end_matches('-');
    if trimmed.is_empty() {
        "controller".into()
    } else {
        trimmed.into()
    }
}

fn attach_controller(controller: Retained<AnyObject>) {
    let ptr = Retained::as_ptr(&controller) as usize;
    let already = HOST.with_borrow(|host| host.attached.iter().any(|a| a.ptr == ptr));
    if already {
        return;
    }

    let extended: Option<Retained<AnyObject>> = unsafe { msg_send![&*controller, extendedGamepad] };
    let Some(extended) = extended else {
        return;
    };

    let vendor: Option<Retained<NSString>> = unsafe { msg_send![&*controller, vendorName] };
    let category: Option<Retained<NSString>> = unsafe { msg_send![&*controller, productCategory] };
    let name = vendor
        .as_deref()
        .map(NSString::to_string)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            category
                .as_deref()
                .map(NSString::to_string)
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| "Game Controller".into());
    let category_str = category
        .as_deref()
        .map(NSString::to_string)
        .unwrap_or_default();
    let style = detect_style(&category_str, &name);

    let base_id = format!("apple:{}:{}", style.as_str(), slug(&name));
    let id = HOST.with_borrow(|host| {
        if !host.attached.iter().any(|a| a.id == base_id) {
            return base_id;
        }
        let mut idx = 2usize;
        loop {
            let candidate = format!("{base_id}#{idx}");
            if !host.attached.iter().any(|a| a.id == candidate) {
                return candidate;
            }
            idx += 1;
        }
    });

    HOST.with_borrow_mut(|host| {
        host.attached.push(Attached {
            ptr,
            id: id.clone(),
            controller: controller.clone(),
            buttons: [false; 18],
            sticks: [0.0; 4],
            haptics: None,
        });
    });

    gamepad::on_device_connected(id, name, style);

    let handler = RcBlock::new(
        move |gp: NonNull<AnyObject>, _element: NonNull<AnyObject>| {
            if MainThreadMarker::new().is_some() {
                let gp_ref = unsafe { gp.as_ref() };
                handle_extended_change(ptr, gp_ref);
            } else {
                let gp_retained = unsafe { Retained::retain(gp.as_ptr()) };
                if let Some(gp_retained) = gp_retained {
                    let op = RcBlock::new(move || {
                        handle_extended_change(ptr, &gp_retained);
                    });
                    unsafe {
                        NSOperationQueue::mainQueue().addOperationWithBlock(&op);
                    }
                }
            }
        },
    );
    unsafe {
        let _: () = msg_send![&*extended, setValueChangedHandler: &*handler];
    }
    // The Home button opens the launcher menu; without this the system takes
    // it (Launchpad on macOS, the Game Center overlay on iOS). The share
    // button takes the launcher's screenshot, which leaves the overlay out,
    // instead of the system's.
    let home: Option<Retained<AnyObject>> = unsafe { msg_send![&*extended, buttonHome] };
    for button in [home, share_button(&extended)].into_iter().flatten() {
        const GC_SYSTEM_GESTURE_STATE_DISABLED: isize = 2;
        unsafe {
            let _: () = msg_send![
                &*button,
                setPreferredSystemGestureState: GC_SYSTEM_GESTURE_STATE_DISABLED
            ];
        }
    }
}

fn detach_controller(controller: &AnyObject) {
    let ptr = std::ptr::from_ref(controller) as usize;
    let extended: Option<Retained<AnyObject>> = unsafe { msg_send![controller, extendedGamepad] };
    if let Some(extended) = extended {
        let nil: *const AnyObject = std::ptr::null();
        unsafe {
            let _: () = msg_send![&*extended, setValueChangedHandler: nil];
        }
    }
    let removed = HOST.with_borrow_mut(|host| {
        let pos = host.attached.iter().position(|a| a.ptr == ptr)?;
        Some(host.attached.remove(pos))
    });
    if let Some(entry) = removed {
        gamepad::on_device_disconnected(&entry.id);
    }
}

fn button_pressed(btn: Option<&AnyObject>) -> bool {
    let Some(btn) = btn else {
        return false;
    };
    let pressed: Bool = unsafe { msg_send![btn, isPressed] };
    if pressed.as_bool() {
        return true;
    }
    let value: f32 = unsafe { msg_send![btn, value] };
    value > 0.35
}

fn axis_value(axis: Option<&AnyObject>) -> f32 {
    let Some(axis) = axis else {
        return 0.0;
    };
    unsafe { msg_send![axis, value] }
}

/// The Share / Create / Capture button, which `GCExtendedGamepad` names
/// only in its physical input profile (`GCInputButtonShare`).
fn share_button(gp: &AnyObject) -> Option<Retained<AnyObject>> {
    let buttons: Option<Retained<NSDictionary<NSString, AnyObject>>> =
        unsafe { msg_send![gp, buttons] };
    buttons?.objectForKey(&NSString::from_str("Button Share"))
}

fn read_extended_snapshot(gp: &AnyObject) -> ([bool; 18], [f32; 4]) {
    let get = |sel_obj: Option<Retained<AnyObject>>| button_pressed(sel_obj.as_deref());
    let btn_a: Option<Retained<AnyObject>> = unsafe { msg_send![gp, buttonA] };
    let btn_b: Option<Retained<AnyObject>> = unsafe { msg_send![gp, buttonB] };
    let btn_x: Option<Retained<AnyObject>> = unsafe { msg_send![gp, buttonX] };
    let btn_y: Option<Retained<AnyObject>> = unsafe { msg_send![gp, buttonY] };
    let l1: Option<Retained<AnyObject>> = unsafe { msg_send![gp, leftShoulder] };
    let r1: Option<Retained<AnyObject>> = unsafe { msg_send![gp, rightShoulder] };
    let l2: Option<Retained<AnyObject>> = unsafe { msg_send![gp, leftTrigger] };
    let r2: Option<Retained<AnyObject>> = unsafe { msg_send![gp, rightTrigger] };
    let l3: Option<Retained<AnyObject>> = unsafe { msg_send![gp, leftThumbstickButton] };
    let r3: Option<Retained<AnyObject>> = unsafe { msg_send![gp, rightThumbstickButton] };
    let dpad: Option<Retained<AnyObject>> = unsafe { msg_send![gp, dpad] };
    let (up, down, left, right) = if let Some(d) = dpad.as_deref() {
        let u: Option<Retained<AnyObject>> = unsafe { msg_send![d, up] };
        let dn: Option<Retained<AnyObject>> = unsafe { msg_send![d, down] };
        let l: Option<Retained<AnyObject>> = unsafe { msg_send![d, left] };
        let r: Option<Retained<AnyObject>> = unsafe { msg_send![d, right] };
        (get(u), get(dn), get(l), get(r))
    } else {
        (false, false, false, false)
    };
    let menu: Option<Retained<AnyObject>> = unsafe { msg_send![gp, buttonMenu] };
    let options: Option<Retained<AnyObject>> = unsafe { msg_send![gp, buttonOptions] };
    let home: Option<Retained<AnyObject>> = unsafe { msg_send![gp, buttonHome] };

    let buttons = [
        get(btn_a),
        get(btn_b),
        get(btn_x),
        get(btn_y),
        get(l1),
        get(r1),
        get(l2),
        get(r2),
        get(l3),
        get(r3),
        up,
        down,
        left,
        right,
        get(menu),
        get(options),
        get(home),
        get(share_button(gp)),
    ];

    let read_stick = |stick: Option<Retained<AnyObject>>| -> (f32, f32) {
        let Some(s) = stick.as_deref() else {
            return (0.0, 0.0);
        };
        let x: Option<Retained<AnyObject>> = unsafe { msg_send![s, xAxis] };
        let y: Option<Retained<AnyObject>> = unsafe { msg_send![s, yAxis] };
        // GameController uses +y up; engine uses +y down (screen space).
        (axis_value(x.as_deref()), -axis_value(y.as_deref()))
    };
    let ls: Option<Retained<AnyObject>> = unsafe { msg_send![gp, leftThumbstick] };
    let rs: Option<Retained<AnyObject>> = unsafe { msg_send![gp, rightThumbstick] };
    let (lx, ly) = read_stick(ls);
    let (rx, ry) = read_stick(rs);

    (buttons, [lx, ly, rx, ry])
}

fn handle_extended_change(ptr: usize, gp: &AnyObject) {
    let (buttons, sticks) = read_extended_snapshot(gp);
    let diff = HOST.with_borrow_mut(|host| {
        let entry = host.attached.iter_mut().find(|a| a.ptr == ptr)?;
        let mut btn_changes = Vec::new();
        for (i, &now) in buttons.iter().enumerate() {
            if entry.buttons[i] != now {
                entry.buttons[i] = now;
                btn_changes.push((GamepadButton::ALL[i], now));
            }
        }
        let left_changed = (entry.sticks[0] - sticks[0]).abs() > 0.002
            || (entry.sticks[1] - sticks[1]).abs() > 0.002;
        let right_changed = (entry.sticks[2] - sticks[2]).abs() > 0.002
            || (entry.sticks[3] - sticks[3]).abs() > 0.002;
        entry.sticks = sticks;
        Some((entry.id.clone(), btn_changes, left_changed, right_changed))
    });

    let Some((id, btn_changes, left_changed, right_changed)) = diff else {
        return;
    };
    for (btn, down) in btn_changes {
        gamepad::on_button(&id, btn, down);
    }
    let mut needs_tick = false;
    if left_changed {
        needs_tick |= gamepad::on_stick(&id, false, sticks[0], sticks[1]);
    }
    if right_changed {
        needs_tick |= gamepad::on_stick(&id, true, sticks[2], sticks[3]);
    }
    if left_changed || right_changed {
        sync_tick_timer(needs_tick);
    }
}

fn sync_tick_timer(needs_tick: bool) {
    HOST.with_borrow_mut(|host| {
        if needs_tick {
            if host.tick_timer.is_none() {
                let block = RcBlock::new(|_timer: NonNull<NSTimer>| {
                    if !gamepad::on_tick() {
                        sync_tick_timer(false);
                    }
                });
                let timer = unsafe {
                    NSTimer::scheduledTimerWithTimeInterval_repeats_block(1.0 / 60.0, true, &block)
                };
                host.tick_timer = Some(timer);
            }
        } else if let Some(timer) = host.tick_timer.take() {
            timer.invalidate();
        }
    });
}

/// The lowest charge in percent among attached controllers that are
/// discharging. Charging, full and unknown batteries are left out.
pub fn lowest_battery() -> Option<u8> {
    const GC_DEVICE_BATTERY_STATE_DISCHARGING: isize = 0;
    HOST.with_borrow(|host| {
        host.attached
            .iter()
            .filter_map(|entry| {
                let battery: Option<Retained<AnyObject>> =
                    unsafe { msg_send![&*entry.controller, battery] };
                let battery = battery?;
                let state: isize = unsafe { msg_send![&*battery, batteryState] };
                let level: f32 = unsafe { msg_send![&*battery, batteryLevel] };
                (state == GC_DEVICE_BATTERY_STATE_DISCHARGING)
                    .then(|| (level.clamp(0.0, 1.0) * 100.0).round() as u8)
            })
            .min()
    })
}

/// Plays one transient on a controller's haptics: firm when `strong`, light
/// otherwise. Controllers without haptics stay silent. Restarts or rebuilds
/// the engine if iOS stopped it while the app was backgrounded.
pub fn rumble(device_id: &str, strong: bool) {
    let intensity = if strong { 0.9 } else { 0.45 };
    let engine = HOST.with_borrow_mut(|host| {
        let entry = host.attached.iter_mut().find(|a| a.id == device_id)?;
        if entry.haptics.is_none() {
            entry.haptics = make_haptic_engine(&entry.controller);
        }
        entry.haptics.clone()
    });
    let Some(engine) = engine else {
        return;
    };
    if play_transient(&engine, intensity) {
        return;
    }
    // Backgrounding on iOS stops CHHapticEngine without auto-restarting it on
    // play; restart once, or recreate the engine if the server reset it.
    let no_error: *mut *mut AnyObject = std::ptr::null_mut();
    let restarted: Bool = unsafe { msg_send![&*engine, startAndReturnError: no_error] };
    if restarted.as_bool() && play_transient(&engine, intensity) {
        return;
    }
    let rebuilt = HOST.with_borrow_mut(|host| {
        let entry = host.attached.iter_mut().find(|a| a.id == device_id)?;
        entry.haptics = make_haptic_engine(&entry.controller);
        entry.haptics.clone()
    });
    if let Some(fresh) = rebuilt {
        let _ = play_transient(&fresh, intensity);
    }
}

fn make_haptic_engine(controller: &AnyObject) -> Option<Retained<AnyObject>> {
    let haptics: Option<Retained<AnyObject>> = unsafe { msg_send![controller, haptics] };
    let haptics = haptics?;
    let engine: Option<Retained<AnyObject>> =
        unsafe { msg_send![&*haptics, createEngineWithLocality: GCHapticsLocalityDefault] };
    let engine = engine?;
    let no_error: *mut *mut AnyObject = std::ptr::null_mut();
    let started: Bool = unsafe {
        let _: () = msg_send![&*engine, setAutoShutdownEnabled: Bool::YES];
        msg_send![&*engine, startAndReturnError: no_error]
    };
    started.as_bool().then_some(engine)
}

fn play_transient(engine: &AnyObject, intensity: f32) -> bool {
    let (Some(parameter), Some(event), Some(pattern)) = (
        AnyClass::get(c"CHHapticEventParameter"),
        AnyClass::get(c"CHHapticEvent"),
        AnyClass::get(c"CHHapticPattern"),
    ) else {
        return false;
    };
    let no_error: *mut *mut AnyObject = std::ptr::null_mut();
    unsafe {
        let make_parameter = |id: &NSString, value: f32| -> Retained<AnyObject> {
            let alloc: Allocated<AnyObject> = msg_send![parameter, alloc];
            msg_send![alloc, initWithParameterID: id, value: value]
        };
        let parameters = NSArray::from_retained_slice(&[
            make_parameter(CHHapticEventParameterIDHapticIntensity, intensity),
            make_parameter(CHHapticEventParameterIDHapticSharpness, 0.6),
        ]);
        let alloc: Allocated<AnyObject> = msg_send![event, alloc];
        let transient: Retained<AnyObject> = msg_send![
            alloc,
            initWithEventType: CHHapticEventTypeHapticTransient,
            parameters: &*parameters,
            relativeTime: 0.0f64
        ];
        let events = NSArray::from_retained_slice(&[transient]);
        let no_curves = NSArray::<AnyObject>::new();
        let alloc: Allocated<AnyObject> = msg_send![pattern, alloc];
        let pattern: Option<Retained<AnyObject>> = msg_send![
            alloc,
            initWithEvents: &*events,
            parameters: &*no_curves,
            error: no_error
        ];
        let Some(pattern) = pattern else {
            return false;
        };
        let player: Option<Retained<AnyObject>> =
            msg_send![engine, createPlayerWithPattern: &*pattern, error: no_error];
        if let Some(player) = player {
            let started: Bool = msg_send![&*player, startAtTime: 0.0f64, error: no_error];
            return started.as_bool();
        }
        false
    }
}
