//! The video processor's blit, which Windows leaves to the graphics driver.
//!
//! Wine's `dxva2` draws it with `StretchRect`, which does not scale into the
//! plain surfaces of a video service. The runtime's graphics front draws the
//! blit instead. It declines surfaces it does not own, such as those of a
//! proxy `d3d9.dll`, and Wine's function then runs.

use adv_machine::{Conv, Env, Outcome};

use super::Body;

pub(super) const NAME: &str = "dxva2.dll!video_processor_VideoProcessBlt";

/// The graphics front's `IDirectXVideoProcessor::VideoProcessBlt`, or `None`
/// to run Wine's.
pub struct VideoProcessor(pub fn(&mut Env<'_>) -> Option<Outcome>);

pub(super) fn body() -> Body {
    Body {
        name: NAME.into(),
        conv: Conv::Stdcall { argc: 6 },
        body: None,
        handler: video_process_blt,
        direct: None,
    }
}

fn video_process_blt(env: &mut Env<'_>) -> Outcome {
    let process = env
        .ext
        .try_get::<VideoProcessor>()
        .map(|processor| processor.0);
    process
        .and_then(|process| process(env))
        .unwrap_or_else(|| super::resume_original(env))
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu::{
        Cpu,
        backend::{Guest, GuestExt, Prot},
    };
    use adv_machine::{Clock, Machine, RunResult, layout::PARK_ADDR};

    // spec: NAT-BODY-23
    #[test]
    fn the_front_replaces_the_blit_and_wine_draws_what_it_declines() {
        const CODE: u32 = 0x400000;
        const DATA: u32 = 0x410000;
        const ENTRY: u32 = CODE + 256;
        for jit in [false, true] {
            for (accepts, expected) in [(true, 7), (false, 5)] {
                let mut machine = Machine::new(
                    Cpu::new(PARK_ADDR, jit).unwrap(),
                    crate::dispatch::Platform,
                    Clock::virtual_time(),
                )
                .unwrap();
                machine.cpu.map(CODE, 4096, Prot::RX).unwrap();
                machine.cpu.map(DATA, 4096, Prot::RW).unwrap();
                // push 0 six times; call ENTRY; mov [DATA], eax; ret
                let mut caller = [0x6a, 0].repeat(6);
                caller.push(0xe8);
                caller.extend((ENTRY - CODE - caller.len() as u32 - 4).to_le_bytes());
                caller.push(0xa3);
                caller.extend(DATA.to_le_bytes());
                caller.push(0xc3);
                machine.cpu.write(CODE, &caller).unwrap();
                // mov eax, 5; ret 24
                let wine = [0xb8, 5, 0, 0, 0, 0xc2, 24, 0];
                machine.cpu.write(ENTRY, &wine).unwrap();
                machine.ext.insert(VideoProcessor(if accepts {
                    |_| Some(Outcome::Return(7))
                } else {
                    |_| None
                }));
                super::super::bind_one(
                    &mut machine.cpu,
                    &mut machine.sys,
                    &mut machine.ext,
                    NAME,
                    ENTRY,
                    wine.len() as u32,
                )
                .unwrap();
                machine.spawn("video blit", CODE, &[], 65536).unwrap();
                assert!(matches!(machine.run(), RunResult::Exited(_)));
                assert_eq!(machine.cpu.read_u32(DATA).unwrap(), expected);
            }
        }
    }
}
