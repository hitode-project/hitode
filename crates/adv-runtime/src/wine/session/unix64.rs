//! Unix libraries of a native Wine process.
use super::*;
use adv_cpu::GuestVa;
use adv_unix::sysv64::{Call, Class};

impl Session64 {
    pub(super) fn load_unix(&mut self, dll: &Path) -> Result<Result<GuestVa, u32>, String> {
        const DLL_NOT_FOUND: u32 = 0xc000_0135;
        const ENTRYPOINT_NOT_FOUND: u32 = 0xc000_0139;
        if dll.parent() != Some(&self.fronts.modules) {
            return Ok(Err(DLL_NOT_FOUND));
        }
        let name = dll.with_extension("so");
        let Some(name) = name.file_name().and_then(|s| s.to_str()) else {
            return Ok(Err(DLL_NOT_FOUND));
        };
        let Some(base) = self.open_unix(name)? else {
            return Ok(Err(DLL_NOT_FOUND));
        };
        Ok(self
            .elf
            .symbol(base, b"__wine_unix_call_funcs")
            .ok_or(ENTRYPOINT_NOT_FOUND))
    }

    fn open_unix(&mut self, name: &str) -> Result<Option<GuestVa>, String> {
        let path = self.fronts.modules.with_file_name("x86_64-unix").join(name);
        if !path.is_file() {
            return Ok(None);
        }
        let bytes = std::fs::read(&path).map_err(|e| format!("{name}: {e}"))?;
        self.elf
            .load_unixlib(&mut self.machine, name, &bytes, &mut self.fronts.symbols)
            .map(Some)
            .map_err(|e| format!("{name}: {e}"))
    }

    pub(super) fn unix_import(&mut self, entry: u64) -> Result<(), String> {
        let name = self.fronts.symbols[&entry].as_str();
        let r = self.machine.state.regs;
        if name == "dlopen" {
            let bytes = adv_unix::sysv64::string(&self.machine.vm.memory, r[7], 4096)?;
            let handle = match std::str::from_utf8(&bytes) {
                Ok(name) if Path::new(name).parent() == Some(Path::new("")) => {
                    self.open_unix(name)?
                }
                _ => None,
            };
            self.machine.state.regs[0] = handle.map_or(0, |base| base.0);
            return Ok(());
        }
        let m = &mut self.machine;
        let err = |e| format!("{name}: {e:?}");
        let mem = &mut m.vm.memory;
        m.state.regs[0] = match name {
            "pthread_once" => {
                let mut v = [0; 4];
                mem.read(r[7], &mut v).map_err(err)?;
                match u32::from_le_bytes(v) {
                    2 => (),
                    1 => {
                        m.state.rip = entry;
                        self.reschedule = true;
                    }
                    _ => {
                        mem.write(r[7], &1u32.to_le_bytes()).map_err(err)?;
                        mem.write(
                            r[4] - 16,
                            [self.fronts.once.0, r[7]]
                                .map(u64::to_le_bytes)
                                .as_flattened(),
                        )
                        .map_err(err)?;
                        m.state.regs[4] -= 16;
                        m.state.rip = r[6];
                    }
                }
                0
            }
            "pthread_mutexattr_init"
            | "pthread_mutexattr_settype"
            | "pthread_mutex_init"
            | "pthread_mutexattr_destroy"
            | "pthread_mutex_destroy" => 0,
            "pthread_mutex_lock" => {
                let (owner, depth) = self.fronts.locks.entry(r[7]).or_insert((self.current, 0));
                if *owner == self.current {
                    *depth += 1;
                } else {
                    m.state.rip = entry;
                    self.reschedule = true;
                }
                0
            }
            "pthread_mutex_unlock" => {
                let Some((owner, depth)) = self.fronts.locks.get_mut(&r[7]) else {
                    return Err("unowned Unix mutex".into());
                };
                if *owner != self.current {
                    1
                } else {
                    *depth -= 1;
                    if *depth == 0 {
                        self.fronts.locks.remove(&r[7]);
                    }
                    0
                }
            }
            "malloc" | "calloc" | "realloc" | "free" => {
                let mut heap = [0; 8];
                mem.read(self.process.peb.0 + 0x30, &mut heap)
                    .map_err(err)?;
                m.state.regs[7] = u64::from_le_bytes(heap);
                m.state.regs[6] = if name == "calloc" { 8 } else { 0 };
                m.state.regs[2] = r[7];
                let (name, count) = match name {
                    "free" | "realloc" if r[7] != 0 && (name == "free" || r[6] == 0) => {
                        ("RtlFreeHeap", 3)
                    }
                    "free" => {
                        m.state.regs[0] = 0;
                        return Ok(());
                    }
                    "realloc" if r[7] != 0 => {
                        m.state.regs[1] = r[6];
                        ("RtlReAllocateHeap", 4)
                    }
                    _ => {
                        m.state.regs[2] = match name {
                            "calloc" => r[7].saturating_mul(r[6]),
                            "realloc" => r[6],
                            _ => r[7],
                        };
                        ("RtlAllocateHeap", 3)
                    }
                };
                let call = Call::enter(
                    m,
                    self.fronts.ntdll[name],
                    self.fronts.returned,
                    &vec![Class::Integer; count],
                    false,
                )
                .map_err(err)?;
                self.threads[self.current].unix.push((call, None));
                return Ok(());
            }
            "_setjmp" => {
                let mut pc = [0; 8];
                mem.read(r[4], &mut pc).map_err(err)?;
                let words = [
                    r[3],
                    r[5],
                    r[12],
                    r[13],
                    r[14],
                    r[15],
                    r[4] + 8,
                    u64::from_le_bytes(pc),
                    0,
                ];
                mem.write(r[7], words.map(u64::to_le_bytes).as_flattened())
                    .map_err(err)?;
                0
            }
            "ntdll_set_exception_jmp_buf" => {
                self.thread.unix_jump = r[7];
                0
            }
            "roundf" => {
                let v = f32::from_le_bytes(m.state.xmm[0][..4].try_into().unwrap());
                m.state.xmm[0][..4].copy_from_slice(&v.round().to_le_bytes());
                0
            }
            "pow" => {
                let f = |v: [u8; 16]| f64::from_le_bytes(v[..8].try_into().unwrap());
                let value = f(m.state.xmm[0]).powf(f(m.state.xmm[1]));
                m.state.xmm[0][..8].copy_from_slice(&value.to_le_bytes());
                0
            }
            "dlsym" => {
                let symbol = adv_unix::sysv64::string(mem, r[6], 4096)?;
                if r[7] == 0 {
                    self.elf.export(&symbol)
                } else {
                    self.elf.symbol(GuestVa(r[7]), &symbol)
                }
                .map_or(0, |value| value.0)
            }
            "dlclose" => 0,
            "snprintf" | "vsnprintf" => adv_unix::sysv64::snprintf(m, name == "vsnprintf")?,
            "NtCurrentTeb" => m.state.gs_base,
            "ntdll_add_syscall_debug_info" | "ntdll_get_build_dir" => 0,
            "wine_server_call" => adv_nt::unix::call64(
                &mut service_env(&mut self.services.borrow_mut(), self.current as u32),
                &mut m.vm.memory,
                3,
                r[7],
            )
            .map_err(|e| format!("{e:?}"))?
            .into(),
            _ => {
                let name = match name {
                    "ntdll_wcsicmp" => "_wcsicmp",
                    "ntdll_wcsnicmp" => "_wcsnicmp",
                    _ => name,
                };
                let mut syscall = None;
                let count = match name {
                    "qsort" => {
                        let target = GuestVa(r[1]);
                        m.state.regs[1] = if let Some((&at, _)) =
                            self.fronts.comparators.iter().find(|(_, t)| **t == target)
                        {
                            at
                        } else {
                            let at = m.vm.install_thunks(&[0]).map_err(err)?.0;
                            self.fronts.comparators.insert(at, target);
                            at
                        };
                        4
                    }
                    "__wine_dbg_header" => 3,
                    "__wine_dbg_get_channel_flags" | "__wine_dbg_strdup" | "__wine_dbg_output" => 1,
                    "RtlUnicodeToCustomCPN" | "RtlCustomCPToUnicodeN" => 6,
                    "RtlSetLastWin32Error"
                    | "RtlNtStatusToDosError"
                    | "RtlUpcaseUnicodeChar"
                    | "RtlDowncaseUnicodeChar"
                    | "strlen" => 1,
                    "RtlGetLastWin32Error" => 0,
                    "RtlInitCodePageTable"
                    | "RtlInitUnicodeString"
                    | "_wcsicmp"
                    | "strcmp"
                    | "strchr"
                    | "strcpy"
                    | "strrchr"
                    | "strstr" => 2,
                    "_wcsnicmp" | "memcpy" | "memmove" | "memset" | "memcmp" | "strncmp" => 3,
                    "RtlUTF8ToUnicodeN" | "RtlUnicodeToUTF8N" => 5,
                    _ => {
                        let (number, (_, bytes)) = adv_nt::syscalls::SYSCALLS
                            .iter()
                            .enumerate()
                            .find(|(_, s)| s.0 == name)
                            .ok_or_else(|| format!("unknown Unix import {name}"))?;
                        syscall = Some(number);
                        *bytes as usize / 4
                    }
                };
                let target = if syscall.is_some() {
                    self.fronts.syscall
                } else {
                    *self
                        .fronts
                        .ntdll
                        .get(name)
                        .ok_or_else(|| format!("unknown ntdll export {name}"))?
                };
                let call = Call::enter(
                    m,
                    target,
                    self.fronts.returned,
                    &vec![Class::Integer; count],
                    false,
                )
                .map_err(|e| format!("{name}: {e:?}"))?;
                if let Some(number) = syscall {
                    m.state.regs[0] = number as u64;
                    m.state.regs[10] = m.state.regs[1];
                }
                self.threads[self.current].unix.push((call, None));
                return Ok(());
            }
        };
        Ok(())
    }
}
