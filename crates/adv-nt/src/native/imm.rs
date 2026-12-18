//! Compatibility hook for Wine `imm32.dll` `WM_IME_CONTROL`.
//!
//! Wine 11's `ime_ui_window_proc` stubs `WM_IME_CONTROL` to return `1`, which
//! signals failure under Windows (`IMC_CLOSESTATUSWINDOW` and
//! `IMC_OPENSTATUSWINDOW` return `0` on success). Applications that check the
//! `SendMessage(ImmGetDefaultIMEWnd(hwnd), WM_IME_CONTROL, ...)` return value
//! abort at startup.

use adv_machine::{Conv, Env, Outcome};

use super::Body;

const NAME: &str = "imm32.dll!ime_ui_window_proc";
const WM_IME_CONTROL: u32 = 0x0283;
const IMC_CLOSESTATUSWINDOW: u32 = 0x0021;
const IMC_OPENSTATUSWINDOW: u32 = 0x0022;

pub(super) fn bodies() -> Vec<Body> {
    vec![Body {
        name: NAME.into(),
        conv: Conv::Stdcall { argc: 4 },
        body: None,
        handler: ime_ui_window_proc,
        direct: None,
    }]
}

pub(super) fn is_required_wrap(name: &str) -> bool {
    name == NAME
}

fn ime_ui_window_proc(env: &mut Env<'_>) -> Outcome {
    if env.arg(1) == WM_IME_CONTROL
        && matches!(env.arg(2), IMC_CLOSESTATUSWINDOW | IMC_OPENSTATUSWINDOW)
    {
        return Outcome::Return(0);
    }
    super::resume_original(env)
}
