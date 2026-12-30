//! Low-level CRT file-descriptor I/O, HANDLE interop, secure `_s` string/memory
//! helpers, wide `ctype`, and calendar `mktime`/`strftime` thunks.

use super::{
    crt::{
        CRT_EACCES, CRT_EBADF, CRT_EINVAL, CRT_ENOMEM, CRT_EOF, CRT_ERANGE, CRT_FILE_SIZE,
        CRT_MAX_BYTES, CRT_NEG1_64, CrtStream, io_err_to_crt_errno, parse_fopen_mode, read_c_bytes,
        win32_err_to_crt_errno,
    },
    crt_extra::{read_w_units, unix_secs_to_tm, write_w_units},
    *,
};
use std::{
    fs::OpenOptions,
    io::{Read, Seek, SeekFrom, Write},
};

const O_WRONLY: i32 = 0x0001;
const O_RDWR: i32 = 0x0002;
const O_APPEND: i32 = 0x0008;
const O_CREAT: i32 = 0x0100;
const O_TRUNC: i32 = 0x0200;
const O_EXCL: i32 = 0x0400;
const O_TEXT: i32 = 0x4000;
const O_BINARY: i32 = 0x8000;
const CRT_STRUNCATE: u32 = 80;
const CRT_TRUNCATE: u64 = u64::MAX;

pub(super) struct CrtFd {
    pub(super) file: File,
    pub(super) readable: bool,
    pub(super) writable: bool,
    pub(super) append: bool,
    pub(super) mode: i32,
}

impl Kernel32Host {
    fn alloc_crt_fd(&mut self) -> i32 {
        let fd = self.next_crt_fd;
        self.next_crt_fd = self.next_crt_fd.saturating_add(1);
        fd
    }

    pub(super) fn crt_open(
        &mut self,
        memory: &mut GuestAddressSpace,
        path_ptr: u64,
        oflag: i32,
        wide: bool,
    ) -> io::Result<u64> {
        if path_ptr == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(CRT_EOF);
        }
        let raw = if wide {
            read_utf16_z(memory, path_ptr, 1024)?
        } else {
            read_ascii_z(memory, path_ptr, 1024)?
        };
        let (parts, _) = match self.normalize_virtual_path(&raw) {
            Ok(v) => v,
            Err(code) => {
                self.set_crt_errno(memory, win32_err_to_crt_errno(code))?;
                return Ok(CRT_EOF);
            }
        };
        if parts.is_empty() {
            self.set_crt_errno(memory, CRT_EACCES)?;
            return Ok(CRT_EOF);
        }
        let host_path = match self.resolve_host_path(&parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_crt_errno(memory, win32_err_to_crt_errno(code))?;
                return Ok(CRT_EOF);
            }
        };
        if host_path.is_dir() {
            self.set_crt_errno(memory, CRT_EACCES)?;
            return Ok(CRT_EOF);
        }
        let access = oflag & 3;
        let readable = access == 0 || access == O_RDWR;
        let writable = access == O_WRONLY || access == O_RDWR;
        let append = (oflag & O_APPEND) != 0;
        let create = (oflag & O_CREAT) != 0;
        let trunc = (oflag & O_TRUNC) != 0;
        let excl = create && (oflag & O_EXCL) != 0;
        let mode = if (oflag & O_BINARY) != 0 {
            O_BINARY
        } else if (oflag & O_TEXT) != 0 {
            O_TEXT
        } else {
            self.crt_fmode as i32
        };

        let mut opts = OpenOptions::new();
        opts.read(readable).write(writable).truncate(trunc);
        if excl {
            opts.create_new(true);
        } else if create {
            opts.create(true);
        }
        let mut file = match opts.open(&host_path) {
            Ok(f) => f,
            Err(e) => {
                self.set_crt_errno(memory, io_err_to_crt_errno(&e))?;
                return Ok(CRT_EOF);
            }
        };
        if append && file.seek(SeekFrom::End(0)).is_err() {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(CRT_EOF);
        }
        let fd = self.alloc_crt_fd();
        self.crt_fds.insert(
            fd,
            CrtFd {
                file,
                readable,
                writable,
                append,
                mode,
            },
        );
        Ok(u64::from(fd as u32))
    }

    pub(super) fn crt_sopen_s(
        &mut self,
        memory: &mut GuestAddressSpace,
        pfh_ptr: u64,
        path_ptr: u64,
        oflag: i32,
        wide: bool,
    ) -> io::Result<u64> {
        if pfh_ptr == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        write_u32(memory, pfh_ptr, u32::MAX)?;
        let res = self.crt_open(memory, path_ptr, oflag, wide)?;
        if res == CRT_EOF {
            let err_ptr = self.crt_errno_ptr(memory)?;
            let code = read_u32(memory, err_ptr)?;
            return Ok(u64::from(if code == 0 { CRT_EINVAL } else { code }));
        }
        write_u32(memory, pfh_ptr, res as u32)?;
        Ok(0)
    }

    pub(super) fn crt_read(
        &mut self,
        memory: &mut GuestAddressSpace,
        fd: i32,
        buf_ptr: u64,
        count: u32,
    ) -> io::Result<u64> {
        if buf_ptr == 0 && count > 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(CRT_EOF);
        }
        if fd == 0 {
            return Ok(0);
        }
        if count == 0 {
            return Ok(0);
        }
        let n = (count as usize).min(MAX_WRITE_CHUNK);
        let mut buf = vec![0u8; n];
        let read_res = if let Some(entry) = self.crt_fds.get_mut(&fd) {
            if !entry.readable {
                self.set_crt_errno(memory, CRT_EACCES)?;
                return Ok(CRT_EOF);
            }
            Some(entry.file.read(&mut buf))
        } else if let Some(stream) = self.crt_streams.values_mut().find(|s| s.fd == fd) {
            if !stream.readable {
                self.set_crt_errno(memory, CRT_EACCES)?;
                return Ok(CRT_EOF);
            }
            stream.unget_buf = None;
            Some(stream.file.read(&mut buf))
        } else {
            None
        };
        let Some(res) = read_res else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(CRT_EOF);
        };
        match res {
            Ok(got) => {
                if got > 0 {
                    memory.write(buf_ptr, &buf[..got]).map_err(runtime_error)?;
                }
                Ok(got as u64)
            }
            Err(e) => {
                self.set_crt_errno(memory, io_err_to_crt_errno(&e))?;
                Ok(CRT_EOF)
            }
        }
    }

    pub(super) fn crt_write(
        &mut self,
        memory: &mut GuestAddressSpace,
        fd: i32,
        buf_ptr: u64,
        count: u32,
    ) -> io::Result<u64> {
        if buf_ptr == 0 && count > 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(CRT_EOF);
        }
        let n = (count as usize).min(MAX_WRITE_CHUNK);
        let mut buf = vec![0u8; n];
        if n > 0 {
            memory.read(buf_ptr, &mut buf).map_err(runtime_error)?;
        }
        if fd == 1 || fd == 2 {
            return if self.write_host_stream(fd == 2, &buf) {
                Ok(n as u64)
            } else {
                Ok(CRT_EOF)
            };
        }
        let write_res = if let Some(entry) = self.crt_fds.get_mut(&fd) {
            if !entry.writable {
                self.set_crt_errno(memory, CRT_EACCES)?;
                return Ok(CRT_EOF);
            }
            if entry.append {
                let _ = entry.file.seek(SeekFrom::End(0));
            }
            Some(entry.file.write_all(&buf))
        } else if let Some(stream) = self.crt_streams.values_mut().find(|s| s.fd == fd) {
            if !stream.writable {
                self.set_crt_errno(memory, CRT_EACCES)?;
                return Ok(CRT_EOF);
            }
            stream.unget_buf = None;
            if stream.append {
                let _ = stream.file.seek(SeekFrom::End(0));
            }
            Some(stream.file.write_all(&buf))
        } else {
            None
        };
        let Some(res) = write_res else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(CRT_EOF);
        };
        match res {
            Ok(()) => Ok(n as u64),
            Err(e) => {
                self.set_crt_errno(memory, io_err_to_crt_errno(&e))?;
                Ok(CRT_EOF)
            }
        }
    }

    pub(super) fn crt_close(&mut self, memory: &mut GuestAddressSpace, fd: i32) -> io::Result<u64> {
        if (0..=2).contains(&fd) {
            return Ok(0);
        }
        if let Some(mut entry) = self.crt_fds.remove(&fd) {
            let _ = entry.file.flush();
            Ok(0)
        } else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            Ok(CRT_EOF)
        }
    }

    pub(super) fn crt_lseek(
        &mut self,
        memory: &mut GuestAddressSpace,
        fd: i32,
        offset: i64,
        origin: i32,
        is_64: bool,
    ) -> io::Result<u64> {
        let err_ret = if is_64 { CRT_NEG1_64 } else { CRT_EOF };
        let whence = match origin {
            0 => SeekFrom::Start(match u64::try_from(offset) {
                Ok(v) => v,
                Err(_) => {
                    self.set_crt_errno(memory, CRT_EINVAL)?;
                    return Ok(err_ret);
                }
            }),
            1 => SeekFrom::Current(offset),
            2 => SeekFrom::End(offset),
            _ => {
                self.set_crt_errno(memory, CRT_EINVAL)?;
                return Ok(err_ret);
            }
        };
        let seek_res = if let Some(entry) = self.crt_fds.get_mut(&fd) {
            Some(entry.file.seek(whence))
        } else if let Some(stream) = self.crt_streams.values_mut().find(|s| s.fd == fd) {
            stream.unget_buf = None;
            stream.eof = false;
            Some(stream.file.seek(whence))
        } else {
            None
        };
        let Some(res) = seek_res else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(err_ret);
        };
        match res {
            Ok(pos) => Ok(if is_64 {
                pos
            } else {
                u64::from(pos as i32 as u32)
            }),
            Err(e) => {
                self.set_crt_errno(memory, io_err_to_crt_errno(&e))?;
                Ok(err_ret)
            }
        }
    }

    pub(super) fn crt_eof(&mut self, memory: &mut GuestAddressSpace, fd: i32) -> io::Result<u64> {
        if fd == 0 {
            return Ok(1);
        }
        let res = if let Some(entry) = self.crt_fds.get_mut(&fd) {
            Some((entry.file.stream_position(), entry.file.metadata()))
        } else if let Some(stream) = self.crt_streams.values_mut().find(|s| s.fd == fd) {
            Some((stream.file.stream_position(), stream.file.metadata()))
        } else {
            None
        };
        let Some((pos_res, meta_res)) = res else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(CRT_EOF);
        };
        match (pos_res, meta_res) {
            (Ok(pos), Ok(meta)) => Ok(u64::from(pos >= meta.len())),
            _ => {
                self.set_crt_errno(memory, CRT_EBADF)?;
                Ok(CRT_EOF)
            }
        }
    }

    pub(super) fn crt_filelength(
        &mut self,
        memory: &mut GuestAddressSpace,
        fd: i32,
        is_64: bool,
    ) -> io::Result<u64> {
        let err_ret = if is_64 { CRT_NEG1_64 } else { CRT_EOF };
        let meta_res = self
            .crt_fds
            .get(&fd)
            .map(|e| e.file.metadata())
            .or_else(|| {
                self.crt_streams
                    .values()
                    .find(|s| s.fd == fd)
                    .map(|s| s.file.metadata())
            });
        let Some(res) = meta_res else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(err_ret);
        };
        match res {
            Ok(meta) => {
                let len = meta.len();
                Ok(if is_64 {
                    len
                } else {
                    u64::from(len as i32 as u32)
                })
            }
            Err(e) => {
                self.set_crt_errno(memory, io_err_to_crt_errno(&e))?;
                Ok(err_ret)
            }
        }
    }

    pub(super) fn crt_chsize(
        &mut self,
        memory: &mut GuestAddressSpace,
        fd: i32,
        size: i64,
        secure: bool,
    ) -> io::Result<u64> {
        if size < 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(if secure {
                u64::from(CRT_EINVAL)
            } else {
                CRT_EOF
            });
        }
        let res = if let Some(entry) = self.crt_fds.get_mut(&fd) {
            if !entry.writable {
                self.set_crt_errno(memory, CRT_EACCES)?;
                return Ok(if secure {
                    u64::from(CRT_EACCES)
                } else {
                    CRT_EOF
                });
            }
            Some(entry.file.set_len(size as u64))
        } else if let Some(stream) = self.crt_streams.values_mut().find(|s| s.fd == fd) {
            if !stream.writable {
                self.set_crt_errno(memory, CRT_EACCES)?;
                return Ok(if secure {
                    u64::from(CRT_EACCES)
                } else {
                    CRT_EOF
                });
            }
            Some(stream.file.set_len(size as u64))
        } else {
            None
        };
        let Some(r) = res else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(if secure {
                u64::from(CRT_EBADF)
            } else {
                CRT_EOF
            });
        };
        match r {
            Ok(()) => Ok(0),
            Err(e) => {
                let code = io_err_to_crt_errno(&e);
                self.set_crt_errno(memory, code)?;
                Ok(if secure { u64::from(code) } else { CRT_EOF })
            }
        }
    }

    pub(super) fn crt_commit(
        &mut self,
        memory: &mut GuestAddressSpace,
        fd: i32,
    ) -> io::Result<u64> {
        if (0..=2).contains(&fd) {
            let _ = io::stdout().lock().flush();
            let _ = io::stderr().lock().flush();
            return Ok(0);
        }
        let res = if let Some(entry) = self.crt_fds.get_mut(&fd) {
            Some(entry.file.flush())
        } else if let Some(stream) = self.crt_streams.values_mut().find(|s| s.fd == fd) {
            Some(stream.file.flush())
        } else {
            None
        };
        match res {
            Some(Ok(())) => Ok(0),
            Some(Err(e)) => {
                self.set_crt_errno(memory, io_err_to_crt_errno(&e))?;
                Ok(CRT_EOF)
            }
            None => {
                self.set_crt_errno(memory, CRT_EBADF)?;
                Ok(CRT_EOF)
            }
        }
    }

    pub(super) fn crt_dup(&mut self, memory: &mut GuestAddressSpace, fd: i32) -> io::Result<u64> {
        let Some(entry) = self.crt_fds.get(&fd) else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(CRT_EOF);
        };
        let Ok(cloned) = entry.file.try_clone() else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(CRT_EOF);
        };
        let (readable, writable, append, mode) =
            (entry.readable, entry.writable, entry.append, entry.mode);
        let new_fd = self.alloc_crt_fd();
        self.crt_fds.insert(
            new_fd,
            CrtFd {
                file: cloned,
                readable,
                writable,
                append,
                mode,
            },
        );
        Ok(u64::from(new_fd as u32))
    }

    pub(super) fn crt_dup2(
        &mut self,
        memory: &mut GuestAddressSpace,
        fd1: i32,
        fd2: i32,
    ) -> io::Result<u64> {
        if fd2 < 0 {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(CRT_EOF);
        }
        if fd1 == fd2 {
            return if (0..=2).contains(&fd1) || self.crt_fds.contains_key(&fd1) {
                Ok(0)
            } else {
                self.set_crt_errno(memory, CRT_EBADF)?;
                Ok(CRT_EOF)
            };
        }
        let Some(entry) = self.crt_fds.get(&fd1) else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(CRT_EOF);
        };
        let Ok(cloned) = entry.file.try_clone() else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(CRT_EOF);
        };
        let (readable, writable, append, mode) =
            (entry.readable, entry.writable, entry.append, entry.mode);
        self.crt_fds.insert(
            fd2,
            CrtFd {
                file: cloned,
                readable,
                writable,
                append,
                mode,
            },
        );
        if fd2 >= self.next_crt_fd {
            self.next_crt_fd = fd2.saturating_add(1);
        }
        Ok(0)
    }

    pub(super) fn crt_setmode(
        &mut self,
        memory: &mut GuestAddressSpace,
        fd: i32,
        mode: i32,
    ) -> io::Result<u64> {
        if mode != O_TEXT && mode != O_BINARY {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(CRT_EOF);
        }
        if (0..=2).contains(&fd) {
            let prev = self.crt_stdio_modes[fd as usize];
            self.crt_stdio_modes[fd as usize] = mode;
            return Ok(u64::from(prev as u32));
        }
        if let Some(entry) = self.crt_fds.get_mut(&fd) {
            let prev = entry.mode;
            entry.mode = mode;
            Ok(u64::from(prev as u32))
        } else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            Ok(CRT_EOF)
        }
    }

    pub(super) fn crt_get_osfhandle(
        &mut self,
        memory: &mut GuestAddressSpace,
        fd: i32,
    ) -> io::Result<u64> {
        match fd {
            0 => return Ok(self.std_handles[0]),
            1 => return Ok(self.std_handles[1]),
            2 => return Ok(self.std_handles[2]),
            _ => {}
        }
        let info = if let Some(entry) = self.crt_fds.get(&fd) {
            entry
                .file
                .try_clone()
                .ok()
                .map(|f| (f, entry.readable, entry.writable, entry.append))
        } else if let Some(stream) = self.crt_streams.values().find(|s| s.fd == fd) {
            stream
                .file
                .try_clone()
                .ok()
                .map(|f| (f, stream.readable, stream.writable, stream.append))
        } else {
            None
        };
        let Some((mut file, readable, writable, append)) = info else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(INVALID_HANDLE_VALUE);
        };
        let pos = file.stream_position().unwrap_or(0);
        let (size, mtime) = file
            .metadata()
            .map(|m| (m.len(), metadata_mtime_filetime(&m)))
            .unwrap_or((0, FILETIME_UNIX_EPOCH_OFFSET));
        let handle = self.next_file_handle;
        self.next_file_handle = self.next_file_handle.wrapping_add(4);
        self.files.insert(
            handle,
            OpenFile {
                file,
                readable,
                writable,
                append,
                pos,
                size,
                ctime: mtime,
                atime: mtime,
                mtime,
            },
        );
        Ok(handle)
    }

    pub(super) fn crt_open_osfhandle(
        &mut self,
        memory: &mut GuestAddressSpace,
        osfhandle: u64,
        flags: i32,
    ) -> io::Result<u64> {
        let Some(open) = self.files.get(&osfhandle) else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(CRT_EOF);
        };
        let Ok(cloned) = open.file.try_clone() else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(CRT_EOF);
        };
        let readable = open.readable && (flags & O_WRONLY) == 0;
        let writable = open.writable;
        let append = open.append || (flags & O_APPEND) != 0;
        let mode = if (flags & O_TEXT) != 0 {
            O_TEXT
        } else {
            O_BINARY
        };
        let fd = self.alloc_crt_fd();
        self.crt_fds.insert(
            fd,
            CrtFd {
                file: cloned,
                readable,
                writable,
                append,
                mode,
            },
        );
        Ok(u64::from(fd as u32))
    }

    pub(super) fn crt_fdopen(
        &mut self,
        memory: &mut GuestAddressSpace,
        fd: i32,
        mode_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if mode_ptr == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(0);
        }
        let raw_mode = if wide {
            read_utf16_z(memory, mode_ptr, 32)?
        } else {
            read_ascii_z(memory, mode_ptr, 32)?
        };
        let Some((readable, writable, append, _, _, _)) = parse_fopen_mode(&raw_mode) else {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(0);
        };
        let Some(entry) = self.crt_fds.get(&fd) else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(0);
        };
        let Ok(cloned) = entry.file.try_clone() else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(0);
        };
        let file_va =
            self.heap_alloc(memory, PROCESS_HEAP_HANDLE, HEAP_ZERO_MEMORY, CRT_FILE_SIZE)?;
        if file_va == 0 {
            self.set_crt_errno(memory, CRT_ENOMEM)?;
            return Ok(0);
        }
        self.crt_streams.insert(
            file_va,
            CrtStream {
                fd,
                file: cloned,
                readable,
                writable,
                append,
                eof: false,
                error: false,
                unget_buf: None,
            },
        );
        Ok(file_va)
    }

    pub(super) fn crt_memcpy_s(
        &mut self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        dstsz: u64,
        src: u64,
        count: u64,
    ) -> io::Result<u64> {
        if count == 0 {
            return Ok(0);
        }
        if dst == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        if src == 0 || count > dstsz {
            let clear = usize::try_from(dstsz).unwrap_or(0).min(CRT_MAX_BYTES);
            if clear > 0 {
                memory
                    .write(dst, &vec![0u8; clear])
                    .map_err(runtime_error)?;
            }
            let code = if src == 0 { CRT_EINVAL } else { CRT_ERANGE };
            self.set_crt_errno(memory, code)?;
            return Ok(u64::from(code));
        }
        let _ = self.crt_memcpy(memory, dst, src, count)?;
        Ok(0)
    }

    pub(super) fn crt_strcpy_s(
        &mut self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        dstsz: u64,
        src: u64,
    ) -> io::Result<u64> {
        if dst == 0 || dstsz == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        if src == 0 {
            memory.write(dst, &[0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        let cap = usize::try_from(dstsz)
            .unwrap_or(CRT_MAX_BYTES)
            .min(CRT_MAX_BYTES);
        let mut bytes = read_c_bytes(memory, src, cap)?;
        if bytes.len() >= cap {
            memory.write(dst, &[0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_ERANGE)?;
            return Ok(u64::from(CRT_ERANGE));
        }
        bytes.push(0);
        memory.write(dst, &bytes).map_err(runtime_error)?;
        Ok(0)
    }

    pub(super) fn crt_strncpy_s(
        &mut self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        dstsz: u64,
        src: u64,
        count: u64,
    ) -> io::Result<u64> {
        if dst == 0 || dstsz == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        if count == 0 {
            memory.write(dst, &[0]).map_err(runtime_error)?;
            return Ok(0);
        }
        if src == 0 {
            memory.write(dst, &[0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        let cap = usize::try_from(dstsz)
            .unwrap_or(CRT_MAX_BYTES)
            .min(CRT_MAX_BYTES);
        let truncate = count == CRT_TRUNCATE;
        let max_copy = if truncate {
            cap - 1
        } else {
            usize::try_from(count)
                .unwrap_or(CRT_MAX_BYTES)
                .min(CRT_MAX_BYTES)
        };
        let raw = read_c_bytes(memory, src, max_copy.saturating_add(1).min(CRT_MAX_BYTES))?;
        let copy_len = raw.len().min(max_copy);
        if copy_len >= cap {
            memory.write(dst, &[0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_ERANGE)?;
            return Ok(u64::from(CRT_ERANGE));
        }
        let mut out = Vec::with_capacity(copy_len + 1);
        out.extend_from_slice(&raw[..copy_len]);
        out.push(0);
        memory.write(dst, &out).map_err(runtime_error)?;
        if truncate && raw.len() > copy_len {
            Ok(u64::from(CRT_STRUNCATE))
        } else {
            Ok(0)
        }
    }

    pub(super) fn crt_strcat_s(
        &mut self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        dstsz: u64,
        src: u64,
    ) -> io::Result<u64> {
        if dst == 0 || dstsz == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        if src == 0 {
            memory.write(dst, &[0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        let cap = usize::try_from(dstsz)
            .unwrap_or(CRT_MAX_BYTES)
            .min(CRT_MAX_BYTES);
        let dst_len = self.crt_strlen(memory, dst, cap)? as usize;
        if dst_len >= cap {
            memory.write(dst, &[0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        let rem = cap - dst_len;
        let mut add = read_c_bytes(memory, src, rem)?;
        if add.len() >= rem {
            memory.write(dst, &[0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_ERANGE)?;
            return Ok(u64::from(CRT_ERANGE));
        }
        add.push(0);
        memory
            .write(dst.wrapping_add(dst_len as u64), &add)
            .map_err(runtime_error)?;
        Ok(0)
    }

    pub(super) fn crt_strncat_s(
        &mut self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        dstsz: u64,
        src: u64,
        count: u64,
    ) -> io::Result<u64> {
        if dst == 0 || dstsz == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        if count == 0 {
            return Ok(0);
        }
        if src == 0 {
            memory.write(dst, &[0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        let cap = usize::try_from(dstsz)
            .unwrap_or(CRT_MAX_BYTES)
            .min(CRT_MAX_BYTES);
        let dst_len = self.crt_strlen(memory, dst, cap)? as usize;
        if dst_len >= cap {
            memory.write(dst, &[0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        let rem = cap - dst_len;
        let truncate = count == CRT_TRUNCATE;
        let max_add = if truncate {
            rem - 1
        } else {
            usize::try_from(count)
                .unwrap_or(CRT_MAX_BYTES)
                .min(CRT_MAX_BYTES)
        };
        let raw = read_c_bytes(memory, src, max_add.saturating_add(1).min(CRT_MAX_BYTES))?;
        let add_len = raw.len().min(max_add);
        if add_len >= rem {
            memory.write(dst, &[0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_ERANGE)?;
            return Ok(u64::from(CRT_ERANGE));
        }
        let mut out = Vec::with_capacity(add_len + 1);
        out.extend_from_slice(&raw[..add_len]);
        out.push(0);
        memory
            .write(dst.wrapping_add(dst_len as u64), &out)
            .map_err(runtime_error)?;
        if truncate && raw.len() > add_len {
            Ok(u64::from(CRT_STRUNCATE))
        } else {
            Ok(0)
        }
    }

    pub(super) fn crt_wcscpy_s(
        &mut self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        dstsz: u64,
        src: u64,
    ) -> io::Result<u64> {
        if dst == 0 || dstsz == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        if src == 0 {
            memory.write(dst, &[0, 0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        let cap = usize::try_from(dstsz)
            .unwrap_or(CRT_MAX_BYTES / 2)
            .min(CRT_MAX_BYTES / 2);
        let mut units = read_w_units(memory, src, cap)?;
        if units.len() >= cap {
            memory.write(dst, &[0, 0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_ERANGE)?;
            return Ok(u64::from(CRT_ERANGE));
        }
        units.push(0);
        write_w_units(memory, dst, &units)?;
        Ok(0)
    }

    pub(super) fn crt_wcsncpy_s(
        &mut self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        dstsz: u64,
        src: u64,
        count: u64,
    ) -> io::Result<u64> {
        if dst == 0 || dstsz == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        if count == 0 {
            memory.write(dst, &[0, 0]).map_err(runtime_error)?;
            return Ok(0);
        }
        if src == 0 {
            memory.write(dst, &[0, 0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        let cap = usize::try_from(dstsz)
            .unwrap_or(CRT_MAX_BYTES / 2)
            .min(CRT_MAX_BYTES / 2);
        let truncate = count == CRT_TRUNCATE;
        let max_copy = if truncate {
            cap - 1
        } else {
            usize::try_from(count)
                .unwrap_or(CRT_MAX_BYTES / 2)
                .min(CRT_MAX_BYTES / 2)
        };
        let raw = read_w_units(
            memory,
            src,
            max_copy.saturating_add(1).min(CRT_MAX_BYTES / 2),
        )?;
        let copy_len = raw.len().min(max_copy);
        if copy_len >= cap {
            memory.write(dst, &[0, 0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_ERANGE)?;
            return Ok(u64::from(CRT_ERANGE));
        }
        let mut out = Vec::with_capacity(copy_len + 1);
        out.extend_from_slice(&raw[..copy_len]);
        out.push(0);
        write_w_units(memory, dst, &out)?;
        if truncate && raw.len() > copy_len {
            Ok(u64::from(CRT_STRUNCATE))
        } else {
            Ok(0)
        }
    }

    pub(super) fn crt_wcscat_s(
        &mut self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        dstsz: u64,
        src: u64,
    ) -> io::Result<u64> {
        if dst == 0 || dstsz == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        if src == 0 {
            memory.write(dst, &[0, 0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        let cap = usize::try_from(dstsz)
            .unwrap_or(CRT_MAX_BYTES / 2)
            .min(CRT_MAX_BYTES / 2);
        let existing = read_w_units(memory, dst, cap)?;
        if existing.len() >= cap {
            memory.write(dst, &[0, 0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        let rem = cap - existing.len();
        let mut add = read_w_units(memory, src, rem)?;
        if add.len() >= rem {
            memory.write(dst, &[0, 0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_ERANGE)?;
            return Ok(u64::from(CRT_ERANGE));
        }
        add.push(0);
        write_w_units(memory, dst.wrapping_add((existing.len() as u64) * 2), &add)?;
        Ok(0)
    }

    pub(super) fn crt_wcsncat_s(
        &mut self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        dstsz: u64,
        src: u64,
        count: u64,
    ) -> io::Result<u64> {
        if dst == 0 || dstsz == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        if count == 0 {
            return Ok(0);
        }
        if src == 0 {
            memory.write(dst, &[0, 0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        let cap = usize::try_from(dstsz)
            .unwrap_or(CRT_MAX_BYTES / 2)
            .min(CRT_MAX_BYTES / 2);
        let existing = read_w_units(memory, dst, cap)?;
        if existing.len() >= cap {
            memory.write(dst, &[0, 0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        let rem = cap - existing.len();
        let truncate = count == CRT_TRUNCATE;
        let max_add = if truncate {
            rem - 1
        } else {
            usize::try_from(count)
                .unwrap_or(CRT_MAX_BYTES / 2)
                .min(CRT_MAX_BYTES / 2)
        };
        let raw = read_w_units(
            memory,
            src,
            max_add.saturating_add(1).min(CRT_MAX_BYTES / 2),
        )?;
        let add_len = raw.len().min(max_add);
        if add_len >= rem {
            memory.write(dst, &[0, 0]).map_err(runtime_error)?;
            self.set_crt_errno(memory, CRT_ERANGE)?;
            return Ok(u64::from(CRT_ERANGE));
        }
        let mut out = Vec::with_capacity(add_len + 1);
        out.extend_from_slice(&raw[..add_len]);
        out.push(0);
        write_w_units(memory, dst.wrapping_add((existing.len() as u64) * 2), &out)?;
        if truncate && raw.len() > add_len {
            Ok(u64::from(CRT_STRUNCATE))
        } else {
            Ok(0)
        }
    }

    pub(super) fn crt_strncat(
        &self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        src: u64,
        n: u64,
    ) -> io::Result<u64> {
        let limit = usize::try_from(n)
            .unwrap_or(CRT_MAX_BYTES)
            .min(CRT_MAX_BYTES);
        let dst_len = self.crt_strlen(memory, dst, CRT_MAX_BYTES)?;
        let mut bytes = read_c_bytes(memory, src, limit)?;
        bytes.push(0);
        memory
            .write(dst.wrapping_add(dst_len), &bytes)
            .map_err(runtime_error)?;
        Ok(dst)
    }

    pub(super) fn crt_wcsncat(
        &self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        src: u64,
        n: u64,
    ) -> io::Result<u64> {
        let limit = usize::try_from(n)
            .unwrap_or(CRT_MAX_BYTES / 2)
            .min(CRT_MAX_BYTES / 2);
        let dst_len = self.crt_wcslen(memory, dst)?;
        let mut units = read_w_units(memory, src, limit)?;
        units.push(0);
        write_w_units(memory, dst.wrapping_add(dst_len * 2), &units)?;
        Ok(dst)
    }

    pub(super) fn crt_strspn(
        &self,
        memory: &GuestAddressSpace,
        s: u64,
        accept: u64,
        complement: bool,
    ) -> io::Result<u64> {
        let set = read_c_bytes(memory, accept, 4096)?;
        let bytes = read_c_bytes(memory, s, CRT_MAX_BYTES)?;
        let mut count = 0u64;
        for &b in &bytes {
            let in_set = set.contains(&b);
            if in_set == complement {
                break;
            }
            count += 1;
        }
        Ok(count)
    }

    pub(super) fn crt_strpbrk(
        &self,
        memory: &GuestAddressSpace,
        s: u64,
        accept: u64,
    ) -> io::Result<u64> {
        let set = read_c_bytes(memory, accept, 4096)?;
        let bytes = read_c_bytes(memory, s, CRT_MAX_BYTES)?;
        for (i, &b) in bytes.iter().enumerate() {
            if set.contains(&b) {
                return Ok(s.wrapping_add(i as u64));
            }
        }
        Ok(0)
    }

    pub(super) fn crt_wcsspn(
        &self,
        memory: &GuestAddressSpace,
        s: u64,
        accept: u64,
        complement: bool,
    ) -> io::Result<u64> {
        let set = read_w_units(memory, accept, 4096)?;
        let units = read_w_units(memory, s, CRT_MAX_BYTES / 2)?;
        let mut count = 0u64;
        for &u in &units {
            let in_set = set.contains(&u);
            if in_set == complement {
                break;
            }
            count += 1;
        }
        Ok(count)
    }

    pub(super) fn crt_wcspbrk(
        &self,
        memory: &GuestAddressSpace,
        s: u64,
        accept: u64,
    ) -> io::Result<u64> {
        let set = read_w_units(memory, accept, 4096)?;
        let units = read_w_units(memory, s, CRT_MAX_BYTES / 2)?;
        for (i, &u) in units.iter().enumerate() {
            if set.contains(&u) {
                return Ok(s.wrapping_add((i as u64) * 2));
            }
        }
        Ok(0)
    }

    pub(super) fn crt_wcsicmp(
        &self,
        memory: &GuestAddressSpace,
        a: u64,
        b: u64,
        max_len: usize,
    ) -> io::Result<u64> {
        let limit = max_len.min(CRT_MAX_BYTES / 2);
        for i in 0..limit {
            let off = (i as u64) * 2;
            let mut ba = [0u8; 2];
            let mut bb = [0u8; 2];
            memory
                .read(a.wrapping_add(off), &mut ba)
                .map_err(runtime_error)?;
            memory
                .read(b.wrapping_add(off), &mut bb)
                .map_err(runtime_error)?;
            let ua = u16::from_le_bytes(ba);
            let ub = u16::from_le_bytes(bb);
            let la = ascii_lower_u16(ua);
            let lb = ascii_lower_u16(ub);
            if la != lb {
                let cmp: i32 = if la < lb { -1 } else { 1 };
                return Ok(u64::from(cmp as u32));
            }
            if ua == 0 {
                return Ok(0);
            }
        }
        Ok(0)
    }

    pub(super) fn crt_mktime64(
        &mut self,
        memory: &mut GuestAddressSpace,
        tm_ptr: u64,
    ) -> io::Result<u64> {
        if tm_ptr == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(CRT_NEG1_64);
        }
        let tm = read_tm(memory, tm_ptr)?;
        let sec = i64::from(tm[0]);
        let min = i64::from(tm[1]);
        let hour = i64::from(tm[2]);
        let mday = i64::from(tm[3]);
        let mon = i64::from(tm[4]);
        let year = i64::from(tm[5]);

        let year_adj = year + mon.div_euclid(12);
        let month = mon.rem_euclid(12) + 1;
        let full_year = 1900 + year_adj;
        let days = days_from_civil(full_year, month, 1) + (mday - 1);
        let total_secs = days
            .saturating_mul(86_400)
            .saturating_add(hour.saturating_mul(3_600))
            .saturating_add(min.saturating_mul(60))
            .saturating_add(sec);
        if total_secs < 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(CRT_NEG1_64);
        }
        let normalized = unix_secs_to_tm(total_secs as u64);
        write_tm(memory, tm_ptr, &normalized)?;
        Ok(total_secs as u64)
    }

    pub(super) fn crt_strftime(
        &mut self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        maxsize: u64,
        fmt_ptr: u64,
        tm_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if dst == 0 || maxsize == 0 || fmt_ptr == 0 || tm_ptr == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(0);
        }
        let fmt = if wide {
            read_utf16_z(memory, fmt_ptr, 4096)?
        } else {
            read_ascii_z(memory, fmt_ptr, 4096)?
        };
        let tm = read_tm(memory, tm_ptr)?;
        let rendered = format_strftime(&fmt, &tm);
        let cap = usize::try_from(maxsize).unwrap_or(usize::MAX);
        if wide {
            let mut units: Vec<u16> = rendered.encode_utf16().collect();
            if units.len() + 1 > cap {
                return Ok(0);
            }
            let count = units.len() as u64;
            units.push(0);
            write_w_units(memory, dst, &units)?;
            Ok(count)
        } else {
            let mut bytes = rendered.into_bytes();
            if bytes.len() + 1 > cap {
                return Ok(0);
            }
            let count = bytes.len() as u64;
            bytes.push(0);
            memory.write(dst, &bytes).map_err(runtime_error)?;
            Ok(count)
        }
    }
}

pub(super) fn crt_wctype(thunk: Thunk, wc: u32) -> u64 {
    let u = wc as u16;
    let b = if u < 0x80 { Some(u as u8) } else { None };
    match thunk {
        Thunk::CrtIswalpha => u64::from(b.is_some_and(|c| c.is_ascii_alphabetic())),
        Thunk::CrtIswdigit => u64::from(b.is_some_and(|c| c.is_ascii_digit())),
        Thunk::CrtIswalnum => u64::from(b.is_some_and(|c| c.is_ascii_alphanumeric())),
        Thunk::CrtIswspace => {
            u64::from(b.is_some_and(|c| matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)))
        }
        Thunk::CrtIswupper => u64::from(b.is_some_and(|c| c.is_ascii_uppercase())),
        Thunk::CrtIswlower => u64::from(b.is_some_and(|c| c.is_ascii_lowercase())),
        Thunk::CrtIswxdigit => u64::from(b.is_some_and(|c| c.is_ascii_hexdigit())),
        Thunk::CrtIswprint => u64::from(b.is_some_and(|c| (0x20..=0x7e).contains(&c))),
        Thunk::CrtIswcntrl => u64::from(b.is_some_and(|c| c < 0x20 || c == 0x7f)),
        Thunk::CrtIswpunct => u64::from(b.is_some_and(|c| c.is_ascii_punctuation())),
        Thunk::CrtIswgraph => u64::from(b.is_some_and(|c| (0x21..=0x7e).contains(&c))),
        Thunk::CrtTowlower => u64::from(ascii_lower_u16(u)),
        Thunk::CrtTowupper => u64::from(ascii_upper_u16(u)),
        _ => 0,
    }
}

fn ascii_lower_u16(u: u16) -> u16 {
    if (b'A' as u16..=b'Z' as u16).contains(&u) {
        u + 32
    } else {
        u
    }
}

fn ascii_upper_u16(u: u16) -> u16 {
    if (b'a' as u16..=b'z' as u16).contains(&u) {
        u - 32
    } else {
        u
    }
}

fn read_tm(memory: &GuestAddressSpace, tm_ptr: u64) -> io::Result<[i32; 9]> {
    let mut buf = [0u8; 36];
    memory.read(tm_ptr, &mut buf).map_err(runtime_error)?;
    let mut tm = [0i32; 9];
    for (i, slot) in tm.iter_mut().enumerate() {
        *slot = i32::from_le_bytes(buf[i * 4..(i + 1) * 4].try_into().unwrap());
    }
    Ok(tm)
}

fn write_tm(memory: &mut GuestAddressSpace, tm_ptr: u64, tm: &[i32; 9]) -> io::Result<()> {
    let mut buf = [0u8; 36];
    for (i, field) in tm.iter().enumerate() {
        buf[i * 4..(i + 1) * 4].copy_from_slice(&field.to_le_bytes());
    }
    memory.write(tm_ptr, &buf).map_err(runtime_error)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m_adj = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m_adj + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn format_strftime(fmt: &str, tm: &[i32; 9]) -> String {
    const WDAY_SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const WDAY_LONG: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    const MON_SHORT: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    const MON_LONG: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let sec = tm[0];
    let min = tm[1];
    let hour = tm[2];
    let mday = tm[3];
    let mon = tm[4];
    let year = 1900 + tm[5];
    let wday = tm[6].clamp(0, 6) as usize;
    let yday = tm[7] + 1;
    let hour12 = match hour % 12 {
        0 => 12,
        h => h,
    };
    let mut out = String::new();
    let mut chars = fmt.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let Some(mut spec) = chars.next() else {
            out.push('%');
            break;
        };
        if spec == '#' || spec == 'E' || spec == 'O' {
            if let Some(next) = chars.next() {
                spec = next;
            } else {
                break;
            }
        }
        match spec {
            '%' => out.push('%'),
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'Y' => out.push_str(&format!("{year:04}")),
            'y' => out.push_str(&format!("{:02}", year.rem_euclid(100))),
            'm' => out.push_str(&format!("{:02}", mon + 1)),
            'd' => out.push_str(&format!("{mday:02}")),
            'e' => out.push_str(&format!("{mday:2}")),
            'H' => out.push_str(&format!("{hour:02}")),
            'I' => out.push_str(&format!("{hour12:02}")),
            'M' => out.push_str(&format!("{min:02}")),
            'S' => out.push_str(&format!("{sec:02}")),
            'p' => out.push_str(if hour < 12 { "AM" } else { "PM" }),
            'j' => out.push_str(&format!("{yday:03}")),
            'w' => out.push_str(&format!("{wday}")),
            'u' => out.push_str(&format!("{}", if wday == 0 { 7 } else { wday })),
            'a' => out.push_str(WDAY_SHORT[wday]),
            'A' => out.push_str(WDAY_LONG[wday]),
            'b' | 'h' => out.push_str(MON_SHORT[mon.clamp(0, 11) as usize]),
            'B' => out.push_str(MON_LONG[mon.clamp(0, 11) as usize]),
            'F' => out.push_str(&format!("{year:04}-{:02}-{mday:02}", mon + 1)),
            'T' => out.push_str(&format!("{hour:02}:{min:02}:{sec:02}")),
            'R' => out.push_str(&format!("{hour:02}:{min:02}")),
            'D' => out.push_str(&format!(
                "{:02}/{mday:02}/{:02}",
                mon + 1,
                year.rem_euclid(100)
            )),
            other => {
                out.push('%');
                out.push(other);
            }
        }
    }
    out
}
