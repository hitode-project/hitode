//! The video processor's blit, which Windows leaves to the graphics driver.
//!
//! Wine's `dxva2` draws it with `StretchRect`, which does not scale into the
//! plain surfaces of a video service. The runtime's graphics front draws the
//! blit instead. It declines surfaces it does not own, such as those of a
//! proxy `d3d9.dll`, and Wine's function then runs.

use adv_machine::{Conv, Env, Outcome};

use super::Body;

const NAME: &str = "dxva2.dll!video_processor_VideoProcessBlt";
const GUIDS: &str = "dxva2.dll!device_manager_processor_service_GetVideoProcessorDeviceGuids";
const TARGETS: &str = "dxva2.dll!device_manager_processor_service_GetVideoProcessorRenderTargets";

pub(super) fn is_required_wrap(name: &str) -> bool {
    matches!(name, NAME | GUIDS | TARGETS)
}

type ProcessorFn = fn(&mut Env<'_>) -> Option<Outcome>;

/// The host graphics front handles supported video formats and surfaces.
/// Returning None leaves the call to Wine.
pub struct VideoProcessor {
    pub blit: ProcessorFn,
    pub guids: ProcessorFn,
    pub targets: ProcessorFn,
}

pub(super) fn bodies() -> [Body; 3] {
    let body = |name: &'static str, argc, handler| Body {
        name: name.into(),
        conv: Conv::Stdcall { argc },
        body: None,
        handler,
        direct: None,
    };
    [
        body(NAME, 6, |env| process(env, |p| p.blit)),
        body(GUIDS, 4, |env| process(env, |p| p.guids)),
        body(TARGETS, 5, |env| process(env, |p| p.targets)),
    ]
}

fn process(env: &mut Env<'_>, select: fn(&VideoProcessor) -> ProcessorFn) -> Outcome {
    let process = env.ext.try_get::<VideoProcessor>().map(select);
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
                machine.ext.insert(VideoProcessor {
                    guids: |_| None,
                    targets: |_| None,
                    blit: if accepts {
                        |_| Some(Outcome::Return(7))
                    } else {
                        |_| None
                    },
                });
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
