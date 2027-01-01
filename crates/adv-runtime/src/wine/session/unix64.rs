//! Unix libraries of a native Wine process.
use super::super::fonts::native64;
use super::*;
use adv_cpu::GuestVa;
use adv_unix::sysv64::{self, Call, Class};

/// Work to perform on the original SysV frame after the PE call returns.
pub(super) enum Return {
    Value,
    Syscall(u64, Option<FontCall>),
    Freed,
    String {
        bytes: Vec<u8>,
        // strdup returns the pointer directly. Other calls publish it
        // through an argument and return a length or NTSTATUS.
        output: Option<(u64, u32, u32)>,
    },
}

impl Return {
    pub(super) fn resume(self, session: &mut Session64, call: Call) -> Result<(), String> {
        let pc = match &self {
            Self::Syscall(pc, _) => Some(*pc),
            _ => None,
        };
        call.resume(&mut session.machine, pc)
            .map_err(|e| format!("Unix return: {e:?}"))?;
        if let Self::Syscall(_, Some(query)) = self {
            match query {
                FontCall::Query(query) => return query.resume(session),
                FontCall::Record(line) => {
                    if session.machine.state.regs[0] as u32 != 0 {
                        line.record(&mut session.host.ext);
                    }
                    return Ok(());
                }
            }
        }
        self.complete(&mut session.machine)
    }

    fn complete(self, m: &mut Machine64) -> Result<(), String> {
        match self {
            Self::Value | Self::Syscall(..) => (),
            Self::Freed => m.state.regs[0] = 0,
            Self::String { bytes, output } => {
                let block = m.state.regs[0];
                if block != 0 {
                    m.vm.memory
                        .write(block, &bytes)
                        .map_err(|e| format!("Unix string: {e:?}"))?;
                }
                if let Some((out, success, failure)) = output {
                    m.state.regs[0] = if block == 0 {
                        failure.into()
                    } else {
                        m.vm.memory
                            .write(out, &block.to_le_bytes())
                            .map_err(|e| format!("Unix string output: {e:?}"))?;
                        success.into()
                    };
                }
            }
        }
        Ok(())
    }
}

pub(super) enum FontCall {
    Query(Box<FontQuery>),
    Record(Box<native64::PendingLine>),
}

// Query the real DC and font object through win32u, without mirroring the
// GDI handle table or retaining an HDC after Wine releases it.
pub(super) struct FontQuery {
    kind: native64::Kind,
    args: [u64; 8],
    font: bool,
}

impl FontQuery {
    fn resume(mut self: Box<Self>, session: &mut Session64) -> Result<(), String> {
        let m = &mut session.machine;
        if !self.font && m.state.regs[0] != 0 {
            self.font = true;
            m.state.regs[1] = m.state.regs[0];
            m.state.regs[2] = 92;
            m.state.regs[4] -= 96;
            m.state.regs[8] = m.state.regs[4];
            let entry = session
                .elf
                .export(b"NtGdiExtGetObjectW")
                .ok_or("missing NtGdiExtGetObjectW")?;
            return session.call_win32u(entry, 3, Some(FontCall::Query(self)));
        }
        let ptr = m.state.regs[4];
        if self.font {
            m.state.regs[4] += 96;
        }
        m.state.regs[0] = self
            .kind
            .result(
                &mut session.host.ext,
                m,
                &mut session.process,
                &self.args,
                ptr,
            )
            .into();
        Ok(())
    }
}

impl Session64 {
    pub(super) fn win32k(&mut self, entry: GuestVa, count: usize) -> Result<(), String> {
        if let Some(&pointer) = self.fronts.pointer_calls.get(&entry) {
            return self.mouse_in_pointer(pointer);
        }
        let Some(&kind) = self.fronts.font_queries.get(&entry) else {
            return self.call_win32u(entry, count, None);
        };
        let mut args = [0; 8];
        for (i, arg) in args.iter_mut().take(count).enumerate() {
            *arg = self
                .machine
                .argument(i)
                .map_err(|e| format!("font query: {e:?}"))?;
        }
        if matches!(kind, native64::Kind::Output) {
            let after = match native64::output(
                &mut self.host.ext,
                &mut self.machine.vm.memory,
                &mut self.process,
                &args,
                self.thread.tid,
            ) {
                Some(native64::Output::Painted(ok)) => {
                    self.machine.state.regs[0] = u64::from(ok);
                    return Ok(());
                }
                Some(native64::Output::Observe(line)) => Some(FontCall::Record(line)),
                None => None,
            };
            return self.call_win32u(entry, count, after);
        }
        let entry = self
            .elf
            .export(b"NtGdiGetDCObject")
            .ok_or("missing NtGdiGetDCObject")?;
        self.machine.state.regs[2] = 0xa0000; // NTGDI_OBJ_FONT
        self.call_win32u(
            entry,
            2,
            Some(FontCall::Query(Box::new(FontQuery {
                kind,
                args,
                font: false,
            }))),
        )
    }

    fn mouse_in_pointer(&mut self, call: fronts64::PointerCall) -> Result<(), String> {
        const ERROR_ACCESS_DENIED: u32 = 5;
        let ok = match call {
            fronts64::PointerCall::Enable => {
                let enable = self
                    .machine
                    .argument(0)
                    .map_err(|e| format!("NtUserEnableMouseInPointer: {e:?}"))?
                    as u32
                    != 0;
                adv_drv::user::input::enable_mouse_in_pointer(&mut self.host.ext, enable)
            }
            fronts64::PointerCall::EnableForThread => {
                adv_drv::user::input::enable_mouse_in_pointer(&mut self.host.ext, true)
            }
            fronts64::PointerCall::IsEnabled => {
                adv_drv::user::input::mouse_in_pointer_enabled(&self.host.ext)
            }
        };
        if !ok && !matches!(call, fronts64::PointerCall::IsEnabled) {
            // TEB.LastErrorValue on AMD64.
            let _ = self.process.write_guest(
                &mut self.machine.vm.memory,
                self.machine.state.gs_base + 0x68,
                &ERROR_ACCESS_DENIED.to_le_bytes(),
            );
        }
        self.machine.state.regs[0] = u64::from(ok);
        Ok(())
    }

    fn call_win32u(
        &mut self,
        entry: GuestVa,
        count: usize,
        query: Option<FontCall>,
    ) -> Result<(), String> {
        let pc = self.machine.state.rip;
        let call = Call::enter(
            &mut self.machine,
            entry,
            self.fronts.returned,
            &vec![Class::Integer; count],
            false,
        );
        match call {
            Ok(call) => self.threads[self.current]
                .unix
                .push((call, Return::Syscall(pc, query))),
            Err(_) => {
                if matches!(query, Some(FontCall::Query(q)) if q.font) {
                    self.machine.state.regs[4] += 96;
                }
                self.machine.state.regs[0] = adv_nt::status::ACCESS_VIOLATION.into()
            }
        }
        Ok(())
    }
}

/// Set up the process heap call using SysV argument registers. Return the
/// number of integer arguments the bridge must transfer to the MS ABI.
fn heap_call(m: &mut Machine64, heap: u64, name: &str) -> (&'static str, usize, Return) {
    let r = m.state.regs;
    let size = match name {
        "calloc" => r[7].saturating_mul(r[6]),
        "realloc" if r[7] == 0 => r[6],
        _ => r[7],
    };
    m.state.regs[7] = heap;
    m.state.regs[6] = if name == "calloc" { 8 } else { 0 };
    m.state.regs[2] = size;
    match name {
        "free" | "realloc" if r[7] != 0 && (name == "free" || r[6] == 0) => {
            ("RtlFreeHeap", 3, Return::Freed)
        }
        "realloc" if r[7] != 0 => {
            m.state.regs[1] = r[6];
            ("RtlReAllocateHeap", 4, Return::Value)
        }
        _ => ("RtlAllocateHeap", 3, Return::Value),
    }
}

// spec: WINE-UNIX-2
#[test]
fn realloc_of_zero_returns_null_after_successful_free() {
    let mut machine = Machine64::new(0);
    machine.state.regs[7] = 0x1234;
    let (name, _, returned) = heap_call(&mut machine, 0x2000, "realloc");
    assert_eq!(name, "RtlFreeHeap");
    assert_eq!(machine.state.regs[2], 0x1234);
    machine.state.regs[0] = 1;
    returned.complete(&mut machine).unwrap();
    assert_eq!(machine.state.regs[0], 0);
}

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
        let base = self
            .elf
            .load_unixlib(&mut self.machine, name, &bytes, &mut self.fronts.symbols)
            .map_err(|e| format!("{name}: {e}"))?;
        if name == "win32u.so" {
            for (name, kind) in native64::Kind::EXPORTS {
                if let Some(entry) = self.elf.symbol(base, name) {
                    self.fronts.font_queries.insert(entry, kind);
                }
            }
            for (name, call) in [
                (
                    b"NtUserEnableMouseInPointer".as_slice(),
                    fronts64::PointerCall::Enable,
                ),
                (
                    b"NtUserEnableMouseInPointerForThread".as_slice(),
                    fronts64::PointerCall::EnableForThread,
                ),
                (
                    b"NtUserIsMouseInPointerEnabled".as_slice(),
                    fronts64::PointerCall::IsEnabled,
                ),
            ] {
                if let Some(entry) = self.elf.symbol(base, name) {
                    self.fronts.pointer_calls.insert(entry, call);
                }
            }
            adv_drv::win64::bind_win32u(&mut self.host.ext, |name| self.elf.symbol(base, name))?;
        }
        Ok(Some(base))
    }

    pub(super) fn unix_import(&mut self, entry: u64) -> Result<(), String> {
        let name = self.fronts.symbols[&entry].as_str();
        let r = self.machine.state.regs;
        if name == "dlopen" {
            let bytes = sysv64::string(&self.machine.vm.memory, r[7], 4096)?;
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
            "pthread_rwlock_init" | "pthread_rwlock_destroy" => {
                if name == "pthread_rwlock_init" {
                    mem.write(r[7], &[0; 56]).map_err(err)?;
                }
                self.fronts.rwlocks.remove(&r[7]);
                0
            }
            "pthread_rwlock_rdlock" | "pthread_rwlock_wrlock" => {
                let lock = self.fronts.rwlocks.entry(r[7]).or_default();
                match lock.acquire(self.current as u32, name == "pthread_rwlock_wrlock") {
                    Some(code) => code.into(),
                    None => {
                        m.state.rip = entry;
                        self.reschedule = true;
                        0
                    }
                }
            }
            "pthread_rwlock_unlock" => self
                .fronts
                .rwlocks
                .entry(r[7])
                .or_default()
                .unlock(self.current as u32)
                .into(),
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
            "free" if r[7] == 0 => 0,
            "malloc"
            | "calloc"
            | "realloc"
            | "free"
            | "strdup"
            | "asprintf"
            | "ntdll_get_dos_file_name"
            | "ntdll_get_unix_file_name" => {
                let mut heap = [0; 8];
                mem.read(self.process.peb.0 + 0x30, &mut heap)
                    .map_err(err)?;
                let heap = u64::from_le_bytes(heap);
                let allocate = |m: &mut Machine64, mut bytes: Vec<u8>, output| {
                    bytes.push(0);
                    m.state.regs[7] = bytes.len() as u64;
                    let (function, count, _) = heap_call(m, heap, "malloc");
                    (function, count, Return::String { bytes, output })
                };
                let (name, count, returned) = match name {
                    "malloc" | "calloc" | "realloc" | "free" => heap_call(m, heap, name),
                    "strdup" => {
                        let bytes = sysv64::string(mem, r[7], 1 << 16)?;
                        allocate(m, bytes, None)
                    }
                    "asprintf" => {
                        let bytes = sysv64::asprintf(m)?;
                        let len = bytes.len() as u32;
                        allocate(m, bytes, Some((r[7], len, u32::MAX)))
                    }
                    _ => {
                        let result = sysv64::file_name(
                            &nt(&mut self.host, self.current as u32),
                            m,
                            name == "ntdll_get_unix_file_name",
                        );
                        match result {
                            Err(code) => {
                                m.state.regs[0] = code.into();
                                return Ok(());
                            }
                            Ok((bytes, status)) => {
                                allocate(m, bytes, Some((r[6], status, adv_nt::status::NO_MEMORY)))
                            }
                        }
                    }
                };
                let call = Call::enter(
                    m,
                    self.fronts.ntdll[name],
                    self.fronts.returned,
                    &[Class::Integer; 4][..count],
                    false,
                )
                .map_err(err)?;
                self.threads[self.current].unix.push((call, returned));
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
            "hypot" | "sincos" => {
                let f = |v: [u8; 16]| f64::from_le_bytes(v[..8].try_into().unwrap());
                let x = f(m.state.xmm[0]);
                if name == "hypot" {
                    let value = x.hypot(f(m.state.xmm[1]));
                    m.state.xmm[0][..8].copy_from_slice(&value.to_le_bytes());
                } else {
                    let (sin, cos) = x.sin_cos();
                    mem.write(r[7], &sin.to_le_bytes()).map_err(err)?;
                    mem.write(r[6], &cos.to_le_bytes()).map_err(err)?;
                }
                0
            }
            "dlsym" => {
                let symbol = sysv64::string(mem, r[6], 4096)?;
                if r[7] == 0 {
                    self.elf.export(&symbol)
                } else {
                    self.elf.symbol(GuestVa(r[7]), &symbol)
                }
                .map_or(0, |value| value.0)
            }
            "dlclose" => 0,
            "snprintf" | "vsnprintf" => sysv64::snprintf(m, name == "vsnprintf")?,
            "__ctype_b_loc" | "__ctype_toupper_loc" => self
                .fronts
                .libc
                .ctype(&mut m.vm, name == "__ctype_toupper_loc")
                .map_err(err)?,
            "open"
            | "close"
            | "fstat"
            | "mmap"
            | "munmap"
            | "fopen"
            | "fclose"
            | "__isoc23_fscanf"
            | "wine_server_send_fd" => self
                .fronts
                .libc
                .file(name, m, &mut nt(&mut self.host, self.current as u32))
                .map_err(err)?,
            "__errno_location" => self
                .fronts
                .libc
                .errno(&mut m.vm, self.current)
                .map_err(err)?,
            "strerror" => self
                .fronts
                .libc
                .strerror(&mut m.vm, r[7] as i32)
                .map_err(err)?,
            "stpcpy" => sysv64::stpcpy(m)?,
            "gethostname" => sysv64::gethostname(m),
            "getaddrinfo" | "getnameinfo" => sysv64::EAI_NONAME as u32 as u64,
            "freeaddrinfo" => 0,
            "gethostbyname_r" | "gethostbyaddr_r" => {
                sysv64::host_not_found(m, name == "gethostbyaddr_r")
            }
            "ntdll_get_data_dir" => self
                .fronts
                .libc
                .data_dir(
                    &mut m.vm,
                    &nt(&mut self.host, self.current as u32),
                    &self.fronts.modules,
                )
                .map_err(err)?,
            "ntdll_wcstoumbs" => sysv64::wcstoumbs(m).map_err(err)?,
            "__assert_fail" => {
                let reason = sysv64::string(mem, r[7], 4096)?;
                return Err(format!(
                    "Unix assertion: {}",
                    String::from_utf8_lossy(&reason)
                ));
            }
            "ntdll_add_syscall_debug_info" | "ntdll_get_build_dir" => 0,
            "wine_server_call" => adv_nt::unix::call64(
                &mut nt(&mut self.host, self.current as u32),
                &mut m.vm.memory,
                3,
                r[7],
            )
            .map_err(|e| format!("{e:?}"))?
            .into(),
            _ => {
                let name = match name {
                    "__isoc23_sscanf" => "sscanf",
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
                    "RtlGetLastWin32Error" | "NtGetTickCount" => 0,
                    "cos" | "sin" | "log" => 1,
                    "atan2" | "pow" | "strcat" => 2,
                    "wine_server_handle_to_fd" => 4,
                    "sscanf" => {
                        let format = sysv64::string(mem, r[6], 1 << 16)?;
                        2 + format
                            .windows(2)
                            .filter(|w| w[0] == b'%' && w[1] != b'*' && w[1] != b'%')
                            .count()
                    }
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
                let class = match name {
                    "sin" | "cos" | "log" | "atan2" | "pow" => Class::Sse,
                    _ => Class::Integer,
                };
                let call = Call::enter_with_result(
                    m,
                    target,
                    self.fronts.returned,
                    &vec![class; count],
                    name == "sscanf",
                    class,
                )
                .map_err(|e| format!("{name}: {e:?}"))?;
                if let Some(number) = syscall {
                    m.state.regs[0] = number as u64;
                    m.state.regs[10] = m.state.regs[1];
                }
                self.threads[self.current].unix.push((call, Return::Value));
                return Ok(());
            }
        };
        Ok(())
    }
}
