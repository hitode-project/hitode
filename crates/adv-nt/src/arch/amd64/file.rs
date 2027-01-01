//! Synchronous Wine regular-file operations suspend just their calling thread.
//! The worker owns the descriptor and bytes. Only the scheduler accesses the
//! shared file position, guest buffers, journal and server event.
use super::*;
use crate::file::{self, RecentReads};
use std::{
    cell::Cell,
    fs::File,
    os::{
        fd::{AsRawFd, BorrowedFd},
        unix::fs::FileExt,
    },
    rc::Rc,
    sync::Arc,
};

/// The common regular-file service completed a native write using its
/// actual offset (including append) and the count returned by pwrite.
pub(crate) struct FileWrite {
    pub id: (u64, u64),
    pub offset: u64,
    pub bytes: Vec<u8>,
}

pub struct Request {
    descriptor: File,
    offset: Option<i64>,
    operation: Operation,
    target: Target,
}

enum Operation {
    Read { len: usize, ahead: bool },
    Write(Vec<u8>),
    Flush,
}

pub struct Target {
    handle: u32,
    flush: bool,
    event: u32,
    io: u64,
    buffer: u64,
    cursor: Rc<Cell<i64>>,
    revision: (u64, u64, u64),
    observed: Option<(RecentReads, Arc<File>)>,
}

// A single, forward-only read window per process. The worker does all
// data I/O. Never reuse bytes across opens or a change to the file.
#[derive(PartialEq)]
struct Stamp {
    size: libc::off_t,
    modified: (libc::time_t, libc::c_long),
    changed: (libc::time_t, libc::c_long),
}

fn stamp(fd: i32) -> Option<Stamp> {
    // SAFETY: the server or the worker retains fd throughout fstat.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return None;
    }
    Some(Stamp {
        size: stat.st_size,
        modified: (stat.st_mtime, stat.st_mtime_nsec),
        changed: (stat.st_ctime, stat.st_ctime_nsec),
    })
}

// Read only after a full transfer. A speculative short read or error
// must not change the result, event or file position of this request.
fn read_ahead(file: &File, start: i64, len: usize) -> Option<(Stamp, Vec<u8>)> {
    let before = stamp(file.as_raw_fd())?;
    let extra = (before.size - start).clamp(0, 128 * 1024) as usize;
    if extra < len {
        return None;
    }
    let mut bytes = vec![0; extra];
    if file.read_at(&mut bytes, start as u64).ok()? != extra || stamp(file.as_raw_fd())? != before {
        return None;
    }
    Some((before, bytes))
}

struct ReadWindow {
    cursor: Rc<Cell<i64>>,
    offset: i64,
    used: usize,
    revision: (u64, u64, u64),
    stamp: Stamp,
    bytes: Vec<u8>,
}

impl ReadWindow {
    fn next(&mut self, fd: i32, cursor: &Rc<Cell<i64>>, offset: i64, len: usize) -> Option<&[u8]> {
        if !Rc::ptr_eq(cursor, &self.cursor)
            || offset != self.offset
            || offset != cursor.get()
            || file::probe_revision() != self.revision
            || stamp(fd)? != self.stamp
        {
            return None;
        }
        let bytes = self.bytes.get(self.used..self.used + len)?;
        self.used += len;
        self.offset += len as i64;
        Some(bytes)
    }
}

#[derive(Default)]
pub struct Completion {
    ahead: Option<(Stamp, Vec<u8>)>,
    status: Status,
    count: usize,
    end: Option<i64>,
    bytes: Option<Vec<u8>>,
    written: Option<((u64, u64), Vec<u8>)>,
}

impl Completion {
    pub(crate) fn failed(status: Status) -> Self {
        Self {
            status,
            ..Self::default()
        }
    }
}

pub(super) fn prepare(
    env: &mut NtCtx<'_>,
    machine: &mut Machine64,
    process: &mut Process64,
    name: &str,
    a: &Args,
) -> Result<Option<Action>, Error> {
    let mem = &mut machine.vm.memory;
    let handle = a[0] as u32;
    let flush = name == "NtFlushBuffersFile";
    // A synchronous handle posts no completion packet, so the context that
    // ReadFile and WriteFile pass with an OVERLAPPED does not matter.
    if !flush && a[2] != 0 {
        return Ok(None);
    }
    let fd = match server::handle_fd(env, handle) {
        Ok(fd) => fd,
        Err(Error::Status(status::BAD_DEVICE_TYPE)) => return Ok(None),
        Err(e) => return Err(e),
    };
    let Some(state) = &fd.file else {
        return Ok(None);
    };
    let mounts = file::volume::mounts(env);
    if (!flush && fd.options & 0x30 == 0)
        || mounts.info(fd.fd).is_some()
        || mounts.network().is_some_and(|s| s.of_fd(fd.fd).is_some())
    {
        return Ok(None);
    }
    let read = name == "NtReadFile";
    if fd.access & if read { 1 } else { 6 } == 0 {
        return Err(0xc000_0022.into());
    }
    let io = if flush { a[1] } else { a[4] };
    output(mem, io, 16)?;
    let len = a[6] as u32 as usize;
    let offset = if !flush && !read && fd.access & 6 == 4 {
        Some(-1)
    } else if flush || a[7] == 0 {
        None
    } else {
        match wide(mem, a[7])? as i64 {
            -2 => None,
            -1 if !read => Some(-1),
            n if n >= 0 => Some(n),
            _ => return Err(status::INVALID_PARAMETER.into()),
        }
    };
    let observed = if read {
        env.ext
            .try_get::<RecentReads>()
            .cloned()
            .and_then(|recent| Some((recent, RecentReads::source(&fd)?)))
    } else {
        None
    };
    let operation = if flush {
        Operation::Flush
    } else if read {
        output(mem, a[5], len)?;
        let ahead = (4096..=16384).contains(&len)
            && a[1] == 0
            && fd.access & 6 == 0
            && fd.options & 0x808 == 0 // buffered, without FILE_RANDOM_ACCESS
            && !views::written_directly(fd.fd);
        let at = offset.unwrap_or_else(|| state.position.get());
        if ahead
            && let Some(bytes) = env
                .ext
                .try_get_mut::<ReadWindow>()
                .and_then(|r| r.next(fd.fd, &state.position, at, len))
        {
            state.position.set(at + len as i64);
            process.write_guest(mem, a[5], bytes)?;
            if let Some((recent, file)) = observed {
                recent.record(file, a[5], at as u64, len as u32);
            }
            process.write_guest(mem, io, &0u32.to_le_bytes())?;
            process.write_guest(mem, io + 8, &(len as u64).to_le_bytes())?;
            machine.state.regs[0] = 0;
            return Ok(Some(Action::Resume));
        }
        Operation::Read { len, ahead }
    } else {
        if mem.check(a[5], len, Access::Read).is_err() {
            return Err(file::invalid_write_buffer(env, a[1] as u32));
        }
        let mut bytes = vec![0; len];
        mem.read(a[5], &mut bytes).map_err(|_| ACCESS_VIOLATION)?;
        Operation::Write(bytes)
    };
    // SAFETY: the server keeps the descriptor open through this duplication.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd.fd) };
    let descriptor = borrowed
        .try_clone_to_owned()
        .map_err(|_| status::TOO_MANY_OPENED_FILES)?
        .into();
    let event = if !flush && a[1] != 0 {
        retain(env, a[1] as u32)?
    } else {
        0
    };
    let handle = if !flush && !read && crate::journal::active(env) {
        match retain(env, handle) {
            Ok(retained) => {
                crate::journal::duplicate_handle(env, u32::MAX, handle, u32::MAX, retained, 2);
                retained
            }
            Err(err) => {
                if event != 0 {
                    server::close(env, event)?;
                }
                return Err(err);
            }
        }
    } else {
        0
    };
    Ok(Some(Action::File(Box::new(Request {
        descriptor,
        offset,
        operation,
        target: Target {
            handle,
            flush,
            event,
            io,
            buffer: a[5],
            cursor: state.position.clone(),
            revision: file::probe_revision(),
            observed,
        },
    }))))
}

fn retain(env: &mut NtCtx<'_>, handle: u32) -> Result<u32, Error> {
    let reply = env.request(&mut crate::protocol::DupHandleRequest {
        src_process: u32::MAX,
        src_handle: handle,
        dst_process: u32::MAX,
        options: 2,
        ..Default::default()
    })?;
    status::check(reply.header.error)?;
    Ok(reply.handle)
}

impl Request {
    /// Resolve FILE_USE_FILE_POINTER_POSITION only after preceding requests
    /// (including those made via duplicate handles) have completed.
    pub fn begin(self) -> (Target, impl FnOnce() -> Completion + Send + 'static) {
        let Self {
            descriptor,
            offset,
            operation,
            mut target,
        } = self;
        let offset = offset.unwrap_or_else(|| target.cursor.get());
        target.revision = file::probe_revision();
        (target, move || {
            let mut done = Completion::default();
            let result = match operation {
                Operation::Flush => {
                    done.status = file::flush_fd(descriptor.as_raw_fd(), 1);
                    return done;
                }
                Operation::Read { len, ahead } => {
                    let mut bytes = vec![0; len];
                    descriptor.read_at(&mut bytes, offset as u64).map(|n| {
                        if n == 0 && len != 0 {
                            done.status = 0xc000_0011;
                        }
                        bytes.truncate(n);
                        done.bytes = Some(bytes);
                        if ahead && n == len {
                            done.ahead = read_ahead(&descriptor, offset + n as i64, len);
                        }
                        (offset, n)
                    })
                }
                Operation::Write(bytes) => {
                    let start = if offset == -1 {
                        descriptor.metadata().map(|m| m.len() as i64)
                    } else {
                        Ok(offset)
                    };
                    start.and_then(|at| {
                        descriptor.write_at(&bytes, at as u64).map(|n| {
                            done.written = crate::journal::fd_file_id(descriptor.as_raw_fd())
                                .map(|id| (id, bytes));
                            (at, n)
                        })
                    })
                }
            };
            match result {
                Ok((at, n)) => {
                    done.count = n;
                    done.end = Some(at + n as i64);
                }
                Err(_) => return Completion::failed(file::write_error()),
            }
            done
        })
    }
}

impl Target {
    fn close(&mut self, env: &mut NtCtx<'_>) {
        for handle in [&mut self.handle, &mut self.event] {
            if *handle != 0 {
                let _ = crate::object::close_handle(env, std::mem::take(handle));
            }
        }
    }
    pub fn finish(
        mut self,
        env: &mut NtCtx<'_>,
        mem: &mut SparseMemory,
        process: &mut Process64,
        result: Completion,
    ) -> Result<Status, Error> {
        let status = self.publish(env, mem, process, result);
        self.close(env);
        status
    }
    // The issuing thread is gone. The write still changed the shared file,
    // but neither the old IOSB nor its event belongs to a live request now.
    pub fn finish_detached(
        mut self,
        env: &mut NtCtx<'_>,
        mem: &mut SparseMemory,
        process: &mut Process64,
        result: Completion,
    ) -> Result<(), Status> {
        let status = if result.bytes.is_none() {
            self.written(env, mem, process, &result)
        } else {
            Ok(())
        };
        self.close(env);
        status
    }
    fn written(
        &self,
        env: &mut NtCtx<'_>,
        mem: &mut SparseMemory,
        process: &mut Process64,
        result: &Completion,
    ) -> Result<(), Status> {
        let Some(end) = result.end else { return Ok(()) };
        self.cursor.set(end);
        if result.count != 0 {
            file::invalidate_all();
            if self.handle != 0 {
                crate::journal::on_write(env, self.handle);
            }
            if let Some((id, bytes)) = &result.written {
                process.update_views(
                    mem,
                    *id,
                    end as u64 - result.count as u64,
                    &bytes[..result.count],
                )?;
            }
        }
        Ok(())
    }
    fn publish(
        &self,
        env: &mut NtCtx<'_>,
        mem: &mut SparseMemory,
        process: &mut Process64,
        result: Completion,
    ) -> Result<Status, Error> {
        if let Some(end) = result.end {
            self.cursor.set(end);
            if let Some(bytes) = result.bytes {
                process.write_guest(mem, self.buffer, &bytes)?;
                if let Some((recent, file)) = &self.observed
                    && let Ok(offset) = u64::try_from(end - bytes.len() as i64)
                    && !bytes.is_empty()
                {
                    recent.record(file.clone(), self.buffer, offset, bytes.len() as u32);
                }
                if let Some((stamp, bytes)) = result.ahead
                    && file::probe_revision() == self.revision
                {
                    env.ext.insert(ReadWindow {
                        cursor: self.cursor.clone(),
                        offset: end,
                        used: 0,
                        revision: self.revision,
                        stamp,
                        bytes,
                    });
                }
            } else {
                self.written(env, mem, process, &result)?;
            }
        }
        if self.flush || result.end.is_some() {
            process.write_guest(mem, self.io, &result.status.to_le_bytes())?;
            process.write_guest(mem, self.io + 8, &(result.count as u64).to_le_bytes())?;
        }
        if self.event != 0 {
            file::event_op(env, self.event, if result.end.is_some() { 1 } else { 2 })?;
        }
        Ok(result.status)
    }
}

// spec: NT-FILE-1, WINE-SYS-3
#[cfg(test)]
#[test]
fn sequential_reads_follow_one_open_and_discard_changed_data() {
    let path = std::env::temp_dir().join(format!("adv-ahead-{}", std::process::id()));
    let file = File::options()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(path).unwrap();
    file.write_all_at(&[1; 4096], 4096).unwrap();
    file.write_all_at(&[2; 4096], 8192).unwrap();
    let fd = file.as_raw_fd();
    let cursor = Rc::new(Cell::new(4096));
    let (stamp, bytes) = read_ahead(&file, 4096, 4096).unwrap();
    let mut window = ReadWindow {
        cursor: cursor.clone(),
        offset: 4096,
        used: 0,
        revision: file::probe_revision(),
        stamp,
        bytes,
    };
    assert!(
        window
            .next(fd, &Rc::new(Cell::new(4096)), 4096, 4096)
            .is_none()
    );
    assert!(window.next(fd, &cursor, 8192, 4096).is_none());
    assert_eq!(window.next(fd, &cursor, 4096, 4096).unwrap(), &[1; 4096]);
    assert_eq!(cursor.get(), 4096);
    cursor.set(8192);
    file.set_len(8192).unwrap();
    assert!(window.next(fd, &cursor, 8192, 4096).is_none());
    assert!(read_ahead(&file, 8192, 4096).is_none());
}

// spec: NT-FILE-1, WINE-SYS-3
#[cfg(test)]
#[test]
fn read_window_rejects_invalidation_without_timestamp_change() {
    let path = std::env::temp_dir().join(format!("adv-ahead-rev-{}", std::process::id()));
    let file = File::options()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(path).unwrap();
    file.write_all_at(&[1; 4096], 0).unwrap();
    file.write_all_at(&[2; 4096], 4096).unwrap();
    let fd = file.as_raw_fd();
    let cursor = Rc::new(Cell::new(0));
    let req = Request {
        descriptor: file.try_clone().unwrap(),
        offset: Some(0),
        operation: Operation::Read {
            len: 4096,
            ahead: true,
        },
        target: Target {
            handle: 0,
            flush: false,
            event: 0,
            io: 0,
            buffer: 0,
            cursor: cursor.clone(),
            revision: (0, 0, 0),
            observed: None,
        },
    };
    let (target, job) = req.begin();
    let done = job();
    let (ahead_stamp, bytes) = done.ahead.unwrap();
    cursor.set(4096);
    // Simulate a coarse-timestamp writeback (or concurrent peer write) while
    // the file stamp itself stays unchanged.
    file::invalidate_all();
    assert_ne!(file::probe_revision(), target.revision);
    let mut window = ReadWindow {
        cursor: cursor.clone(),
        offset: 4096,
        used: 0,
        revision: target.revision,
        stamp: ahead_stamp,
        bytes,
    };
    assert!(window.next(fd, &cursor, 4096, 4096).is_none());
}
