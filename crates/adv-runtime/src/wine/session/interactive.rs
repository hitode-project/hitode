//! Host input is queued on the presenting driver's Wine thread. The driver
//! performs guest calls when win32u asks it to process the queue.
use super::*;

enum UiTarget<'a> {
    I386(&'a mut Machine<Cpu>),
    Native(&'a mut Session64),
}

struct Ui<'a> {
    target: UiTarget<'a>,
    wake: &'a WakeEvent,
}

impl Ui<'_> {
    fn ext(&self) -> &adv_machine::Ext {
        match &self.target {
            UiTarget::I386(m) => &m.ext,
            UiTarget::Native(s) => &s.host.ext,
        }
    }

    fn ext_mut(&mut self) -> &mut adv_machine::Ext {
        match &mut self.target {
            UiTarget::I386(m) => &mut m.ext,
            UiTarget::Native(s) => &mut s.host.ext,
        }
    }

    fn input_at_queued(
        &mut self,
        pointer: crate::Pointer,
        message: u32,
        wparam: u32,
        lparam: u32,
    ) -> Result<bool, String> {
        self.interrupt_repeat();
        match &mut self.target {
            UiTarget::I386(m) => {
                m.sys.schedule_trace.event(
                    "input",
                    0,
                    message.into(),
                    wparam.into(),
                    lparam.into(),
                );
            }
            UiTarget::Native(s) => {
                s.host.services.schedule_trace.event(
                    "input",
                    0,
                    message.into(),
                    wparam.into(),
                    lparam.into(),
                );
            }
        }
        if (message, wparam) == (0x104, 0x0d)
            && lparam & 0x6000_0000 == 0x2000_0000
            && let Some(window) = adv_drv::user::input::presented_window(self.ext())
            && adv_dx::dxgi::has_swap_chain(self.ext(), window)
        {
            let toggled = match &mut self.target {
                UiTarget::I386(m) => {
                    m.visit_context(None, |env| adv_dx::dxgi::alt_enter(env, window))?
                }
                UiTarget::Native(s) => {
                    let mut env = adv_machine::ServiceEnv {
                        context: s.current as u32,
                        vm: &mut s.machine.vm,
                        services: &mut s.host.services,
                        ext: &mut s.host.ext,
                        thunk: 0,
                    };
                    adv_dx::dxgi::alt_enter_service(&mut env, window)
                }
            };
            if toggled {
                self.poke()?;
                return Ok(false);
            }
        }
        let restoring = matches!((message, wparam), (5, 0) | (0x201 | 0x204, _));
        let queued = if !(restoring && project::restore(self.ext_mut())) {
            adv_drv::user::input::post_queued(self.ext_mut(), pointer, message, wparam, lparam)?
        } else {
            false
        };
        self.poke()?;
        Ok(queued)
    }

    fn interrupt_repeat(&mut self) {
        #[cfg(feature = "gpu")]
        match &mut self.target {
            UiTarget::I386(m) => adv_dx::d3d9::interrupt_repeat(&mut m.sys, &mut m.ext),
            UiTarget::Native(s) => {
                adv_dx::d3d9::interrupt_repeat_services(&mut s.host.services, &mut s.host.ext)
            }
        }
    }

    fn poke(&mut self) -> Result<(), String> {
        match &mut self.target {
            UiTarget::I386(m) => {
                m.visit_context(None, |env| adv_nt::server::run(env))?;
            }
            UiTarget::Native(s) => {
                adv_nt::server::run(&mut nt(&mut s.host, s.current as u32));
            }
        }
        self.wake.signal();
        Ok(())
    }

    fn queued(&mut self, queued: bool) -> bool {
        queued && self.poke().is_ok()
    }

    fn text(&mut self, text: &str) -> usize {
        self.interrupt_repeat();
        let typed = adv_drv::user::input::text(self.ext_mut(), text);
        if self.poke().is_ok() { typed } else { 0 }
    }

    fn release_input(&mut self) -> usize {
        self.interrupt_repeat();
        let released = adv_drv::user::input::release(self.ext_mut());
        if self.poke().is_ok() { released } else { 0 }
    }

    fn release_mouse_buttons(&mut self, popup: u32, pressed: u32) -> Result<(), String> {
        if adv_drv::user::input::release_mouse_buttons(self.ext_mut(), popup, pressed)? {
            self.poke()?;
        }
        Ok(())
    }

    fn close(&mut self) -> bool {
        let queued = project::close(self.ext_mut());
        self.queued(queued)
    }

    fn activate(&mut self, active: bool) -> bool {
        #[cfg(feature = "gpu")]
        if let Some(draw) = self.ext_mut().try_get_mut::<adv_dx::ddraw::front::State>() {
            draw.set_application_active(active);
        }
        let queued = project::activate(self.ext_mut(), active);
        self.queued(queued)
    }

    fn refresh_ui(&mut self) {
        let queued = project::refresh(self.ext_mut());
        self.queued(queued);
    }

    fn dialog_event(&mut self, event: crate::DialogEvent) -> bool {
        self.interrupt_repeat();
        let queued = project::dialog_event(self.ext_mut(), event);
        self.queued(queued)
    }

    fn menu_event(&mut self, event: crate::MenuEvent) -> bool {
        self.interrupt_repeat();
        let queued = project::menu_event(self.ext_mut(), event);
        self.queued(queued)
    }
}

macro_rules! interactive {
    () => {
        /// Post input in coordinates of the last presented frame on the guest's
        /// screen, as [`Self::input_at`] does.
        pub fn input(&mut self, message: u32, wparam: u32, lparam: u32) -> Result<(), String> {
            self.input_at(crate::Pointer::Screen, message, wparam, lparam)
        }

        /// Post host input, its mouse points relative to `pointer`, and wake the
        /// guest through Wine's queue fd, including when every thread waits. A
        /// press, or the host window's restore, brings back a window the guest
        /// minimized, as its taskbar button would.
        pub fn input_at(
            &mut self,
            pointer: crate::Pointer,
            message: u32,
            wparam: u32,
            lparam: u32,
        ) -> Result<(), String> {
            self.input_at_queued(pointer, message, wparam, lparam)
                .map(|_| ())
        }

        /// Like [`Self::input_at`], returning `true` when an input event was
        /// actually queued into `adv_drv` for `ProcessEvents`.
        pub fn input_at_queued(
            &mut self,
            pointer: crate::Pointer,
            message: u32,
            wparam: u32,
            lparam: u32,
        ) -> Result<bool, String> {
            self.with_ui(|ui| ui.input_at_queued(pointer, message, wparam, lparam))
        }

        /// Whether a queued `WM_MOUSEMOVE` has not yet been drained by `ProcessEvents`.
        pub fn mouse_move_pending(&self) -> bool {
            self.with_ext(adv_drv::user::input::mouse_move_pending)
        }

        /// Whether a queued mouse-button input has not yet been drained by `ProcessEvents`.
        pub fn mouse_button_pending(&self) -> bool {
            self.with_ext(adv_drv::user::input::mouse_button_pending)
        }

        /// Committed IME text for the presented window; returns the characters
        /// queued.
        pub fn text(&mut self, text: &str) -> usize {
            self.with_ui(|ui| ui.text(text))
        }

        /// Release what the host holds down, as when its window loses focus.
        pub fn release_input(&mut self) -> usize {
            self.with_ui(|ui| ui.release_input())
        }

        /// Deliver releases consumed by the host popup before answering it.
        pub fn release_mouse_buttons(&mut self, popup: u32, pressed: u32) -> Result<(), String> {
            self.with_ui(|ui| ui.release_mouse_buttons(popup, pressed))
        }

        /// Ask the presented window to close.
        pub fn close(&mut self) -> bool {
            self.with_ui(|ui| ui.close())
        }

        /// The host application gained or lost activation.
        pub fn activate(&mut self, active: bool) -> bool {
            self.with_ui(|ui| ui.activate(active))
        }

        /// Read the guest's windows again for the native views below.
        pub fn refresh_ui(&mut self) {
            self.with_ui(|ui| ui.refresh_ui())
        }
        pub fn dialogs(&self) -> crate::DialogSet {
            self.with_ext(project::dialogs)
        }
        pub fn dialog_event(&mut self, event: crate::DialogEvent) -> bool {
            self.with_ui(|ui| ui.dialog_event(event))
        }
        pub fn menu_bar(&self) -> crate::MenuBar {
            self.with_ext(project::menu_bar)
        }
        pub fn menu_event(&mut self, event: crate::MenuEvent) -> bool {
            self.with_ui(|ui| ui.menu_event(event))
        }
        pub fn input_view(&self) -> crate::InputView {
            self.with_ext(project::view)
        }
        pub fn window_at(&self, x: i32, y: i32) -> Option<crate::WindowView> {
            self.with_ext(|ext| project::window_at(ext, x, y))
        }

        /// Whether the guest minimized the presented window.
        pub fn minimized(&self) -> bool {
            self.with_ext(project::minimized)
        }
        pub fn window_planes64(&self) -> Vec<adv_drv::win64::WindowPlane64> {
            self.with_ext(adv_drv::win64::window_planes64)
        }

        /// Puts the disc in `image` in drive `letter`, as a player swaps discs
        /// (WINE-SES-13). Paths opened from then on read the new disc; files
        /// already open keep the one they were opened on.
        pub fn change_disc(&mut self, letter: char, image: &Path) -> Result<(), String> {
            let settings = self.settings();
            let letter = letter.to_ascii_uppercase();
            let volume = files::disc(letter, image, files::codepage(settings.locale))?;
            let root = self
                .shared
                .driver
                .borrow()
                .mounts
                .change(letter, volume)
                .map_err(|e| e.to_string())?;
            let device = settings
                .prefix
                .join("dosdevices")
                .join(format!("{}:", letter.to_ascii_lowercase()));
            link(&root, &device)
        }
    };
}

impl Session {
    fn with_ui<T>(&mut self, f: impl FnOnce(&mut Ui<'_>) -> T) -> T {
        if let Some(front) = self.mixed.as_mut().and_then(Mixed::front_mut) {
            let target = match front {
                family::Member::I386(machine) => UiTarget::I386(machine),
                family::Member::Native(session) => UiTarget::Native(session),
            };
            return f(&mut Ui {
                target,
                wake: &self.wake,
            });
        }
        f(&mut Ui {
            target: UiTarget::I386(&mut self.machine),
            wake: &self.wake,
        })
    }

    pub(super) fn with_ext<T>(&self, f: impl FnOnce(&adv_machine::Ext) -> T) -> T {
        if let Some(front) = self.mixed.as_ref().and_then(Mixed::front) {
            return front.with_ext(f);
        }
        f(&self.machine.ext)
    }
    interactive!();
    fn settings(&self) -> &Settings {
        &self.settings
    }
}

impl Session64 {
    fn settings(&self) -> &Settings {
        &self.root.as_ref().unwrap().settings
    }
    fn with_ui<T>(&mut self, f: impl FnOnce(&mut Ui<'_>) -> T) -> T {
        if let Some(front) = self.mixed.as_mut().and_then(Mixed::front_mut) {
            let target = match front {
                family::Member::I386(machine) => UiTarget::I386(machine),
                family::Member::Native(session) => UiTarget::Native(session),
            };
            return f(&mut Ui {
                target,
                wake: &self.wake,
            });
        }
        let wake = self.wake.clone();
        f(&mut Ui {
            target: UiTarget::Native(self),
            wake: &wake,
        })
    }

    pub(super) fn with_ext<T>(&self, f: impl FnOnce(&adv_machine::Ext) -> T) -> T {
        if let Some(front) = self.mixed.as_ref().and_then(Mixed::front) {
            return front.with_ext(f);
        }
        f(&self.host.ext)
    }
    interactive!();
}
