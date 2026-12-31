//! Minimal process state for DirectX front tests, without a Windows personality.
#![cfg(test)]
#![allow(dead_code)]
use adv_abi::{Conv, Env, Outcome, Registry};
use adv_cpu::backend::{Backend, Guest, GuestExt, MemFault, Prot, Reg};
use adv_machine::{Machine, Wait, layout::teb};
use adv_os::{
    Heaps, OsConfig, Vfs,
    com::{ClassFactories, Iid},
    vfs::FileObj,
};

/// A guest that records what a handler reads or probes, for refusals whose
/// result does not say whether the caller's memory was touched first.
pub struct ReadLog<'a> {
    cpu: &'a mut dyn Guest,
    reads: std::cell::RefCell<Vec<(u32, u32)>>,
}

impl<'a> ReadLog<'a> {
    pub fn new(cpu: &'a mut dyn Guest) -> Self {
        let reads = Default::default();
        Self { cpu, reads }
    }
    /// The address and length of each access that overlaps `len` bytes at `at`.
    pub fn within(&self, at: u32, len: u32) -> Vec<(u32, u32)> {
        let end = |at: u32, len: u32| u64::from(at) + u64::from(len);
        let mut reads = self.reads.borrow().clone();
        reads.retain(|&(from, size)| {
            u64::from(from) < end(at, len) && u64::from(at) < end(from, size)
        });
        reads
    }
}

impl Guest for ReadLog<'_> {
    fn reg(&self, r: Reg) -> u32 {
        self.cpu.reg(r)
    }
    fn set_reg(&mut self, r: Reg, value: u32) {
        self.cpu.set_reg(r, value);
    }
    fn read(&self, at: u32, data: &mut [u8]) -> Result<(), MemFault> {
        self.reads.borrow_mut().push((at, data.len() as u32));
        self.cpu.read(at, data)
    }
    fn write(&mut self, at: u32, data: &[u8]) -> Result<(), MemFault> {
        self.cpu.write(at, data)
    }
    fn accessible(&self, at: u32, len: u32, prot: Prot) -> bool {
        self.reads.borrow_mut().push((at, len));
        self.cpu.accessible(at, len, prot)
    }
    fn map(&mut self, at: u32, len: u32, prot: Prot) -> Result<(), MemFault> {
        self.cpu.map(at, len, prot)
    }
    fn protect(&mut self, at: u32, len: u32, prot: Prot) -> Result<(), MemFault> {
        self.cpu.protect(at, len, prot)
    }
    fn unmap(&mut self, at: u32, len: u32) -> Result<(), MemFault> {
        self.cpu.unmap(at, len)
    }
}

pub fn install<B: Backend>(machine: &mut Machine<B>) {
    let mut heaps = Heaps::default();
    heaps.process_heap = heaps.create(&mut machine.cpu, &mut machine.sys.vm).unwrap();
    machine.ext.insert(heaps);
    machine.ext.insert(Vfs::new(&OsConfig::new(
        ".",
        "fixture.exe",
        "target/dx-tests",
    )));
}

pub fn activate(env: &mut Env<'_>, class: Iid, iid: Iid, outer: u32, output: u32) -> Outcome {
    let factory = env.ext.get::<ClassFactories>().get(&class).unwrap();
    factory(env, iid, outer, output)
}

pub fn register(registry: &mut Registry) {
    for (name, argc, handler) in [
        ("SetLastError", 1, set_error as adv_machine::Handler),
        ("GetLastError", 0, get_error),
        ("Sleep", 1, sleep),
        ("lstrcpyA", 2, copy_a),
        ("lstrcpyW", 2, copy_w),
        ("CreateFileW", 7, open),
    ] {
        registry.add("kernel32.dll", name, Conv::Stdcall { argc }, handler);
    }
}
fn set_error(env: &mut Env<'_>) -> Outcome {
    env.cpu
        .write_u32(env.ctx().teb + teb::LAST_ERROR, env.arg(0))
        .unwrap();
    Outcome::Return(0)
}
fn get_error(env: &mut Env<'_>) -> Outcome {
    Outcome::Return(env.cpu.read_u32(env.ctx().teb + teb::LAST_ERROR).unwrap())
}
fn sleep(env: &mut Env<'_>) -> Outcome {
    Outcome::block_then_return(
        Wait::Until(env.sys.clock.now_us() + u64::from(env.arg(0)) * 1000),
        0,
    )
}
fn copy_a(env: &mut Env<'_>) -> Outcome {
    copy(env, 1)
}
fn copy_w(env: &mut Env<'_>) -> Outcome {
    copy(env, 2)
}
fn copy(env: &mut Env<'_>, unit: u32) -> Outcome {
    let (destination, source) = (env.arg(0), env.arg(1));
    let mut offset = 0;
    loop {
        let value = if unit == 1 {
            u16::from(env.cpu.read_u8(source + offset).unwrap())
        } else {
            env.cpu.read_u16(source + offset).unwrap()
        };
        env.cpu
            .write(destination + offset, &value.to_le_bytes()[..unit as usize])
            .unwrap();
        if value == 0 {
            break;
        }
        offset += unit;
    }
    Outcome::Return(destination)
}
fn open(env: &mut Env<'_>) -> Outcome {
    let mut text = Vec::new();
    let mut address = env.arg(0);
    loop {
        let unit = env.cpu.read_u16(address).unwrap();
        if unit == 0 {
            break;
        }
        text.push(unit);
        address += 2;
    }
    let vfs = env.ext.get::<Vfs>();
    let path = vfs.normalize(&String::from_utf16(&text).unwrap());
    let access = env.arg(1);
    // Source-filter tests open existing files and check the retained read share.
    if env.sys.objects.hosts::<FileObj>().any(|(_, file)| {
        file.guest_path == path && access & 0x4000_0000 != 0 && file.share & 2 == 0
    }) {
        return Outcome::Return(u32::MAX);
    }
    let Some(file) = vfs
        .lookup(&path)
        .and_then(|path| std::fs::File::open(path).ok())
    else {
        return Outcome::Return(u32::MAX);
    };
    let share = env.arg(2);
    Outcome::Return(env.sys.objects.insert_host(FileObj {
        file: file.into(),
        guest_path: path,
        access,
        share,
    }))
}

#[cfg(feature = "gpu")]
pub mod dc {
    use adv_dx::interop::MemoryDc;
    use std::collections::BTreeMap;

    #[derive(Default)]
    pub struct State {
        next: u32,
        pub pixels: BTreeMap<u32, Vec<u8>>,
    }
    pub fn provider() -> MemoryDc {
        MemoryDc {
            create: |env, surface, then| {
                let mut bytes = vec![0; (surface.pitch * surface.height) as usize];
                env.vm.mem().read(surface.pixels, &mut bytes).unwrap();
                let state = env.ext.get_or_default::<State>();
                state.next += 1;
                let dc = state.next;
                state.pixels.insert(dc, bytes);
                then(env, Ok(dc))
            },
            flush: |env, dc, surface, then| {
                let bytes = env.ext.get::<State>().pixels[&dc].clone();
                let result = if env.vm.mem().accessible(
                    surface.pixels,
                    bytes.len(),
                    adv_cpu::backend::Prot::WRITE,
                ) {
                    env.vm
                        .mem_mut()
                        .write(surface.pixels, &bytes)
                        .map_err(|error| format!("{error:?}"))
                } else {
                    Err("DC writeback is not writable".into())
                };
                then(env, result)
            },
            release: |env, dc, then| {
                discard(env, dc);
                then(env, Ok(()))
            },
            discard,
        }
    }
    fn discard(env: &mut adv_machine::ServiceEnv<'_>, dc: u32) {
        env.ext.get_mut::<State>().pixels.remove(&dc).unwrap();
    }
}
