//! Unix-side buffers and libc calls in a Wine AMD64 address space.
use super::string;
use crate::{libc, ntdll};
use adv_cpu::amd64::Access;
use adv_machine::amd64::{Machine64, MemoryError, PAGE, Placement, RSP, Vm64};
use adv_nt::{file::Files, host::Caller, path};
use std::path::Path;

#[derive(Default)]
pub struct Host {
    files: crate::file::amd64::Files,
    ctype: Option<u64>,
    data_dir: Option<u64>,
    errno: Option<u64>,
    message: Option<u64>,
}

impl Host {
    /// glibc indexes these tables with both signed and unsigned chars. The
    /// two pointers following the tables address the entries for zero.
    pub fn ctype(&mut self, vm: &mut Vm64, upper: bool) -> Result<u64, MemoryError> {
        let pointers = match self.ctype {
            Some(at) => at,
            None => {
                let base = vm.allocate(Placement::ApertureTopDown, PAGE)?.0;
                let mut bytes = [0; 384 * 6];
                libc::fill_ctype(&mut bytes);
                vm.memory.write(base, &bytes)?;
                let at = base + bytes.len() as u64;
                let fields = [base + 128 * 2, base + 384 * 2 + 128 * 4];
                vm.memory
                    .write(at, fields.map(u64::to_le_bytes).as_flattened())?;
                self.ctype = Some(at);
                at
            }
        };
        Ok(pointers + if upper { 8 } else { 0 })
    }

    pub fn data_dir(
        &mut self,
        vm: &mut Vm64,
        env: &impl Caller,
        modules: &Path,
    ) -> Result<u64, MemoryError> {
        if let Some(name) = self.data_dir {
            return Ok(name);
        }
        // <install>/lib/wine/x86_64-windows
        let host = modules.ancestors().nth(3).unwrap().join("share/wine");
        let name = path::nt_name(&env.ext().get::<Files>().dosdevices, &host);
        let bytes = ntdll::wide(&name);
        let base = vm.allocate(Placement::ApertureTopDown, bytes.len() as u64)?;
        vm.memory.write(base.0, &bytes)?;
        self.data_dir = Some(base.0);
        Ok(base.0)
    }

    pub fn file(
        &mut self,
        name: &str,
        m: &mut Machine64,
        env: &mut impl Caller,
    ) -> Result<u64, MemoryError> {
        match self.files.call(name, m, env) {
            Ok(value) => Ok(value),
            Err(code) => {
                let at = self.errno(&mut m.vm, env.context() as usize)?;
                m.vm.memory.write(at, &code.to_le_bytes())?;
                Ok(if name == "fopen" { 0 } else { u64::MAX })
            }
        }
    }

    pub fn errno(&mut self, vm: &mut Vm64, context: usize) -> Result<u64, MemoryError> {
        if self.errno.is_none() {
            self.errno = Some(
                vm.allocate(
                    Placement::ApertureTopDown,
                    4 * u64::from(adv_machine::layout::MAX_CONTEXTS),
                )?
                .0,
            );
        }
        Ok(self.errno.unwrap() + 4 * context as u64)
    }

    pub fn strerror(&mut self, vm: &mut Vm64, errno: i32) -> Result<u64, MemoryError> {
        if self.message.is_none() {
            self.message = Some(vm.allocate(Placement::ApertureTopDown, PAGE)?.0);
        }
        let at = self.message.unwrap();
        let mut text = crate::file::error_text(errno).into_bytes();
        text.push(0);
        vm.memory.write(at, &text)?;
        Ok(at)
    }
}

pub fn wcstoumbs(m: &mut Machine64) -> Result<u64, MemoryError> {
    let r = m.state.regs;
    let mem = &mut m.vm.memory;
    let len = r[6] as u32 as usize * 2;
    mem.check(r[7], len, Access::Read)?;
    let mut units = vec![0; len];
    mem.read(r[7], &mut units)?;
    let Some(bytes) = ntdll::unix_bytes(&units, r[1] as u32, r[8] as u32 != 0) else {
        return Ok(u32::MAX.into());
    };
    mem.write(r[2], &bytes)?;
    Ok(bytes.len() as u64)
}

/// glibc's gethostbyname_r and gethostbyaddr_r report a lookup failure
/// through *result and *h_errnop. The latter call takes two extra arguments.
pub fn host_not_found(m: &mut Machine64, by_address: bool) -> u64 {
    let r = m.state.regs;
    let mem = &mut m.vm.memory;
    let (result, error) = if by_address {
        let mut args = [[0; 8]; 2];
        if mem
            .read(r[RSP].wrapping_add(8), args.as_flattened_mut())
            .is_err()
        {
            return libc::EFAULT.into();
        }
        let [result, error] = args.map(u64::from_le_bytes);
        (result, error)
    } else {
        (r[8], r[9])
    };
    if (result != 0 && mem.write(result, &[0; 8]).is_err())
        || (error != 0
            && mem
                .write(error, &libc::HOST_NOT_FOUND.to_le_bytes())
                .is_err())
    {
        return libc::EFAULT.into();
    }
    0
}

pub fn gethostname(m: &mut Machine64) -> u64 {
    let r = m.state.regs;
    let mut name = adv_nt::environment::COMPUTER_NAME.as_bytes().to_vec();
    name.push(0);
    if name.len() as u64 > r[6] || m.vm.memory.write(r[7], &name).is_err() {
        return u32::MAX.into();
    }
    0
}

pub fn stpcpy(m: &mut Machine64) -> Result<u64, String> {
    let r = m.state.regs;
    let mut text = string(&m.vm.memory, r[6], 1 << 16)?;
    let end = r[7].wrapping_add(text.len() as u64);
    text.push(0);
    m.vm.memory
        .write(r[7], &text)
        .map_err(|e| format!("stpcpy: {e:?}"))?;
    Ok(end)
}

/// Names returned by ntdll.so are allocated on the process heap by the caller.
pub fn file_name(env: &impl Caller, m: &Machine64, unix: bool) -> Result<(Vec<u8>, u32), u32> {
    use adv_nt::status::ACCESS_VIOLATION;
    let r = m.state.regs;
    let mem = &m.vm.memory;
    if unix {
        let mut units = Vec::new();
        for i in 0..0x7fff {
            let mut word = [0; 2];
            mem.read(r[7].wrapping_add(i * 2), &mut word)
                .map_err(|_| ACCESS_VIOLATION)?;
            if word == [0; 2] {
                return ntdll::unix_path(env, &units, r[2] as u32);
            }
            units.push(u16::from_le_bytes(word));
        }
        Err(ACCESS_VIOLATION)
    } else {
        let bytes = string(mem, r[7], ::libc::PATH_MAX as usize).map_err(|_| ACCESS_VIOLATION)?;
        ntdll::dos_path(env, bytes, r[2] as u32)
    }
}
