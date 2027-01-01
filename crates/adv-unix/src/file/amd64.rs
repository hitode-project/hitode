//! The read-only descriptors and whole file views of a native Wine Unix library.
use super::*;
use adv_cpu::GuestVa;
use adv_machine::amd64::{Machine64, Placement, RW, Vm64};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};

#[derive(Default)]
pub struct Files {
    handles: HashMap<i32, File>,
    views: HashMap<GuestVa, u64>,
}

impl Files {
    pub fn call(
        &mut self,
        name: &str,
        m: &mut Machine64,
        env: &mut impl adv_nt::host::Caller,
    ) -> Result<u64, u32> {
        let r = m.state.regs;
        let fd = r[7] as i32;
        match name {
            "open" => {
                let path = crate::sysv64::string(&m.vm.memory, r[7], ::libc::PATH_MAX as usize)
                    .map_err(|_| crate::libc::EFAULT)?;
                let flags = r[6] as u32;
                if flags & !(O_IGNORED | O_DIRECTORY) != 0 {
                    return Err(EACCES);
                }
                let mut open = File::options();
                if flags & O_DIRECTORY != 0 {
                    open.custom_flags(::libc::O_DIRECTORY);
                }
                let file = open
                    .read(true)
                    .open(OsStr::from_bytes(&path))
                    .map_err(|_| host_errno())?;
                let fd = file.as_raw_fd();
                self.handles.insert(fd, file);
                return Ok(fd as u64);
            }
            "close" => {
                self.handles.remove(&fd).ok_or(EBADF)?;
            }
            "wine_server_send_fd" => {
                let file = self.handles.get(&fd).ok_or(EBADF)?;
                adv_nt::server::pass_fd(env, file.as_raw_fd()).map_err(|_| EIO)?;
            }
            "fstat" => {
                let file = self.handles.get(&fd).ok_or(EBADF)?;
                let bytes = stat(&file.metadata().map_err(|_| host_errno())?);
                m.vm.memory
                    .write(r[6], &bytes)
                    .map_err(|_| crate::libc::EFAULT)?;
            }
            "mmap" => {
                if r[2] as u32 != PROT_READ || !matches!(r[1] as u32, MAP_SHARED | MAP_PRIVATE) {
                    return Err(EACCES);
                }
                if r[6] == 0 || !r[9].is_multiple_of(u64::from(PAGE)) {
                    return Err(EINVAL);
                }
                let file = self.handles.get(&(r[8] as i32)).ok_or(EBADF)?;
                let base = map(&mut m.vm, file, r[9], r[6])?;
                self.views.insert(base, m.vm.reservation_id(base).unwrap());
                return Ok(base.0);
            }
            "munmap" => {
                let at = GuestVa(r[7]);
                let id = self.views.remove(&at).ok_or(EINVAL)?;
                if m.vm.reservation_id(at) != Some(id) {
                    return Err(EINVAL);
                }
                m.vm.unmap(at).map_err(|_| EINVAL)?;
            }
            // As for i386, there are no Unix stdio streams.
            "fopen" => return Err(2), // ENOENT
            "fclose" | "__isoc23_fscanf" => return Err(EBADF),
            _ => unreachable!(),
        }
        Ok(0)
    }
}

fn map(vm: &mut Vm64, file: &File, offset: u64, len: u64) -> Result<GuestVa, u32> {
    let base = vm
        .allocate(Placement::ApertureTopDown, len)
        .map_err(|_| ENOMEM)?;
    let result = (|| {
        let mut buf = [0; PAGE as usize];
        let mut done = 0;
        while done < len {
            let size = (len - done).min(u64::from(PAGE)) as usize;
            let n = file
                .read_at(&mut buf[..size], offset.checked_add(done).ok_or(EINVAL)?)
                .map_err(|_| host_errno())?;
            if n == 0 {
                break;
            }
            vm.memory
                .write(base.0 + done, &buf[..n])
                .map_err(|_| ENOMEM)?;
            done += n as u64;
        }
        vm.protect(
            base,
            len,
            adv_machine::amd64::Permissions { write: false, ..RW },
        )
        .map_err(|_| ENOMEM)?;
        Ok(base)
    })();
    if result.is_err() {
        vm.unmap(base).map_err(|_| ENOMEM)?;
    }
    result
}

/// Linux x86-64 struct stat.
fn stat(meta: &std::fs::Metadata) -> [u8; 144] {
    let mut bytes = [0; 144];
    for (at, value) in [
        (0, meta.dev()),
        (8, meta.ino()),
        (16, meta.nlink()),
        (40, meta.rdev()),
        (48, meta.size()),
        (56, meta.blksize()),
        (64, meta.blocks()),
        (72, meta.atime() as u64),
        (80, meta.atime_nsec() as u64),
        (88, meta.mtime() as u64),
        (96, meta.mtime_nsec() as u64),
        (104, meta.ctime() as u64),
        (112, meta.ctime_nsec() as u64),
    ] {
        bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    bytes[24..36].copy_from_slice(
        [meta.mode(), meta.uid(), meta.gid()]
            .map(u32::to_le_bytes)
            .as_flattened(),
    );
    bytes
}
