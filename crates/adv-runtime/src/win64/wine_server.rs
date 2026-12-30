//! wineserver client and in-process server for a Win64 process.
//!
//! The server runs inside this process on a coroutine stack (see
//! `adv-wineserver`); clients talk to it over the usual master socket and
//! per-thread pipes. Every request pumps the server through [`Progress`]
//! until the reply arrives, so no external `wineserver` binary is needed
//! on any host.

use adv_nt::protocol::{
    CloseHandleReply, CloseHandleRequest, CreateKeyReply, CreateKeyRequest, EnumKeyReply,
    EnumKeyRequest, EnumKeyValueReply, EnumKeyValueRequest, FIXED_SIZE, GetKeyValueReply,
    GetKeyValueRequest, InitProcessDoneReply, InitProcessDoneRequest, OpenKeyReply, OpenKeyRequest,
    Request, SetKeyValueReply, SetKeyValueRequest,
};
use adv_nt::server::{Connection, Progress, Time};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    fs, io,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone)]
struct GuestClock(Cell<Time>);

impl adv_wineserver::Clock for GuestClock {
    fn monotonic(&self) -> u64 {
        self.0.get().monotonic
    }

    fn unix(&self) -> u64 {
        self.0.get().unix
    }
}

struct Driver {
    server: Option<adv_wineserver::Server>,
    started: Instant,
}

thread_local! {
    static RUNNING: RefCell<Option<(PathBuf, Shared, PathBuf)>> = const { RefCell::new(None) };
}

#[derive(Clone)]
pub(super) struct Shared {
    driver: Rc<RefCell<Driver>>,
    clock: GuestClock,
}

impl Shared {
    fn step(&mut self, time: Time) {
        self.clock.0.set(time);
        let mut driver = self.driver.borrow_mut();
        if let Some(server) = driver.server.as_mut() {
            server.step(&self.clock);
        }
    }

    fn time(&self) -> Time {
        server_time(self.driver.borrow().started)
    }
}

impl Progress for Shared {
    fn run_server(&mut self, time: Time) {
        self.step(time);
    }
}

fn server_time(started: Instant) -> Time {
    let monotonic = started.elapsed().as_nanos() as u64 / 100;
    let unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() * 10_000_000 + u64::from(d.subsec_nanos() / 100))
        .unwrap_or(0);
    Time { monotonic, unix }
}

/// The in-process wineserver for one prefix.
pub struct ServerProcess {
    shared: Shared,
    pub socket_dir: PathBuf,
}

impl ServerProcess {
    pub fn start(dist: &Path, prefix: &Path) -> io::Result<Self> {
        fs::create_dir_all(prefix)?;
        let prefix = prefix
            .canonicalize()
            .unwrap_or_else(|_| prefix.to_path_buf());
        if let Some((running_prefix, shared, socket_dir)) =
            RUNNING.with(|running| running.borrow().clone())
        {
            if running_prefix != prefix {
                return Err(io::Error::other(
                    "an in-process wineserver for a different prefix is already running",
                ));
            }
            return Ok(Self { shared, socket_dir });
        }
        let started = Instant::now();
        let clock = GuestClock(Cell::new(server_time(started)));
        let mut server = adv_wineserver::Server::start(
            &adv_wineserver::Config {
                prefix: prefix.clone(),
                server_dir: prefix.join("server"),
                install: dist.to_path_buf(),
                debug: 0,
                arch: "win64",
            },
            &clock,
        )
        .map_err(|e| io::Error::other(e.to_string()))?;
        server.keep_alive();
        let socket_dir = server
            .socket_dir()
            .ok_or_else(|| io::Error::other("in-process wineserver has no socket"))?;
        let shared = Shared {
            driver: Rc::new(RefCell::new(Driver {
                server: Some(server),
                started,
            })),
            clock: clock.clone(),
        };
        RUNNING.with(|running| {
            *running.borrow_mut() = Some((prefix, shared.clone(), socket_dir.clone()));
        });
        Ok(Self { shared, socket_dir })
    }

    pub fn shared(&self) -> Shared {
        self.shared.clone()
    }
}

#[derive(Clone)]
struct CachedInproc {
    fd: Rc<adv_nt::ntsync::Fd>,
    kind: u32,
    access: u32,
}

pub struct Client {
    connection: Connection,
    progress: Shared,
    // Handles can be closed and reused by any thread in this process.
    inproc: Rc<RefCell<HashMap<u32, CachedInproc>>>,
    pub pid: u32,
    pub tid: u32,
}

impl Client {
    pub fn connect(shared: Shared, socket_dir: &Path) -> io::Result<Self> {
        let mut progress = shared.clone();
        let time = progress.time();
        let (connection, first) =
            Connection::connect(socket_dir, &mut progress, time).map_err(io::Error::other)?;
        Ok(Self {
            connection,
            progress: shared,
            inproc: Rc::default(),
            pid: first.pid,
            tid: first.tid,
        })
    }

    fn request<R: Request>(
        &mut self,
        request: &mut R,
        data: &[&[u8]],
        reply_data: &mut [u8],
    ) -> io::Result<R::Reply> {
        let time = self.progress.time();
        let (reply, _) = self
            .connection
            .request(&mut self.progress, time, request, data, reply_data)
            .map_err(io::Error::other)?;
        Ok(reply)
    }

    pub fn open_key(
        &mut self,
        parent: u32,
        access: u32,
        attributes: u32,
        name: &[u8],
    ) -> io::Result<(u32, u32)> {
        let mut request = OpenKeyRequest {
            parent,
            access,
            attributes,
            ..Default::default()
        };
        let reply: OpenKeyReply = self.request(&mut request, &[name], &mut [])?;
        Ok((reply.header.error, reply.hkey))
    }

    pub fn create_key(
        &mut self,
        access: u32,
        options: u32,
        attributes: &[u8],
        name: &[u8],
    ) -> io::Result<(u32, u32)> {
        let mut request = CreateKeyRequest {
            access,
            options,
            ..Default::default()
        };
        let reply: CreateKeyReply = self.request(&mut request, &[attributes, name], &mut [])?;
        Ok((reply.header.error, reply.hkey))
    }

    pub fn key_value(
        &mut self,
        hkey: u32,
        name: &[u8],
        data: &mut [u8],
    ) -> io::Result<(u32, i32, u32, usize)> {
        let mut request = GetKeyValueRequest {
            hkey,
            ..Default::default()
        };
        request.header().req = GetKeyValueRequest::NUMBER;
        let mut fixed = [0u8; FIXED_SIZE];
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&request as *const GetKeyValueRequest).cast(),
                fixed.as_mut_ptr(),
                size_of::<GetKeyValueRequest>(),
            )
        };
        let size = self.call_raw(&mut fixed, &[name], data)?;
        let reply = unsafe { std::ptr::read_unaligned(fixed.as_ptr().cast::<GetKeyValueReply>()) };
        Ok((reply.header.error, reply.r#type, reply.total, size))
    }

    pub fn set_key_value(
        &mut self,
        hkey: u32,
        r#type: i32,
        name: &[u8],
        data: &[u8],
    ) -> io::Result<u32> {
        let mut request = SetKeyValueRequest {
            hkey,
            r#type,
            namelen: name.len() as u32,
            ..Default::default()
        };
        let reply: SetKeyValueReply = self.request(&mut request, &[name, data], &mut [])?;
        Ok(reply.header.error)
    }

    pub fn enum_key(
        &mut self,
        hkey: u32,
        index: i32,
        info_class: i32,
        data: &mut [u8],
    ) -> io::Result<(EnumKeyReply, usize)> {
        let mut request = EnumKeyRequest {
            hkey,
            index,
            info_class,
            ..Default::default()
        };
        request.header().req = EnumKeyRequest::NUMBER;
        let mut fixed = [0u8; FIXED_SIZE];
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&request as *const EnumKeyRequest).cast(),
                fixed.as_mut_ptr(),
                size_of::<EnumKeyRequest>(),
            )
        };
        let size = self.call_raw(&mut fixed, &[], data)?;
        let reply = unsafe { std::ptr::read_unaligned(fixed.as_ptr().cast::<EnumKeyReply>()) };
        Ok((reply, size))
    }

    pub fn enum_key_value(
        &mut self,
        hkey: u32,
        index: i32,
        info_class: i32,
        data: &mut [u8],
    ) -> io::Result<(EnumKeyValueReply, usize)> {
        let mut request = EnumKeyValueRequest {
            hkey,
            index,
            info_class,
            ..Default::default()
        };
        request.header().req = EnumKeyValueRequest::NUMBER;
        let mut fixed = [0u8; FIXED_SIZE];
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&request as *const EnumKeyValueRequest).cast(),
                fixed.as_mut_ptr(),
                size_of::<EnumKeyValueRequest>(),
            )
        };
        let size = self.call_raw(&mut fixed, &[], data)?;
        let reply = unsafe { std::ptr::read_unaligned(fixed.as_ptr().cast::<EnumKeyValueReply>()) };
        Ok((reply, size))
    }

    pub fn seed_locale(&mut self, codepage: u32) -> io::Result<()> {
        let utf16 = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(u16::to_le_bytes).collect() };
        let utf16z = |s: &str| -> Vec<u8> {
            s.encode_utf16()
                .chain(std::iter::once(0))
                .flat_map(u16::to_le_bytes)
                .collect()
        };
        let set_strings =
            |this: &mut Self, key_path: &str, pairs: &[(&str, &str)]| -> io::Result<()> {
                let path_bytes = utf16(key_path);
                let mut attrs = [0u8; 16];
                // rootdir=0, attributes=OBJ_CASE_INSENSITIVE(0x40), sd_len=0, name_len=path_bytes.len()
                attrs[4..8].copy_from_slice(&0x40u32.to_le_bytes());
                attrs[12..16].copy_from_slice(&(path_bytes.len() as u32).to_le_bytes());
                let (err, hkey) = this.create_key(0x000f_003f, 0, &attrs, &path_bytes)?;
                if err == 0 && hkey != 0 {
                    for &(name, val) in pairs {
                        let _ = this.set_key_value(hkey, 1, &utf16(name), &utf16z(val));
                    }
                    let _ = this.close_handle(hkey);
                }
                Ok(())
            };
        let acp = codepage.to_string();
        let (maccp, lang) = match codepage {
            936 => ("10008", "0804"),
            950 => ("10002", "0404"),
            932 => ("10001", "0411"),
            _ => ("10000", "0409"),
        };
        set_strings(
            self,
            r"\Registry\Machine\System\CurrentControlSet\Control\Nls\Codepage",
            &[("ACP", &acp), ("OEMCP", &acp), ("MACCP", maccp)],
        )?;
        set_strings(
            self,
            r"\Registry\Machine\System\CurrentControlSet\Control\Nls\Language",
            &[("Default", lang), ("InstallLanguage", lang)],
        )?;
        Ok(())
    }

    pub fn close_handle(&mut self, handle: u32) -> io::Result<u32> {
        self.inproc.borrow_mut().remove(&handle);
        let mut request = CloseHandleRequest {
            handle,
            ..Default::default()
        };
        let reply: CloseHandleReply = self.request(&mut request, &[], &mut [])?;
        Ok(reply.header.error)
    }

    pub fn init_process_done(&mut self, teb: u64, peb: u64) -> io::Result<()> {
        let mut request = InitProcessDoneRequest {
            teb,
            peb,
            ..Default::default()
        };
        let reply: InitProcessDoneReply = self.request(&mut request, &[], &mut [])?;
        if reply.header.error != 0 {
            return Err(io::Error::other(format!(
                "init_process_done failed with {:#x}",
                reply.header.error
            )));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn spawn_thread(
        &mut self,
        process: u32,
        access: u32,
        flags: u32,
        objattr: &[u8],
        unix_tid: i32,
        teb: u64,
        entry: u64,
    ) -> io::Result<Result<(u32, u32, bool, Self), u32>> {
        use adv_nt::protocol::NewThreadRequest;
        let prepared = self
            .connection
            .prepare_thread(self.tid)
            .map_err(io::Error::other)?;
        let request_fd = prepared.request_fd();
        let mut new_req = NewThreadRequest {
            process,
            access,
            flags,
            request_fd,
            ..Default::default()
        };
        let new_reply: adv_nt::protocol::NewThreadReply =
            self.request(&mut new_req, &[objattr], &mut [])?;
        if new_reply.header.error != 0 {
            return Ok(Err(new_reply.header.error));
        }
        let tid = new_reply.tid;
        let handle = new_reply.handle;
        let socket = self
            .connection
            .try_clone_socket()
            .map_err(io::Error::other)?;
        let mut progress = self.progress.clone();
        let time = progress.time();
        let (connection, suspended) =
            match prepared.init(socket, &mut progress, time, tid, unix_tid, teb, entry) {
                Ok(pair) => pair,
                Err(error) => {
                    let _ = self.close_handle(handle);
                    return Err(io::Error::other(error.to_string()));
                }
            };
        Ok(Ok((
            tid,
            handle,
            suspended,
            Self {
                connection,
                progress: self.progress.clone(),
                inproc: self.inproc.clone(),
                pid: self.pid,
                tid,
            },
        )))
    }

    pub fn suspend_thread(&mut self, handle: u32) -> io::Result<(u32, i32)> {
        use adv_nt::protocol::SuspendThreadRequest;
        let mut req = SuspendThreadRequest {
            handle,
            ..Default::default()
        };
        let reply = self.request(&mut req, &[], &mut [])?;
        Ok((reply.header.error, reply.count))
    }

    pub fn resume_thread(&mut self, handle: u32) -> io::Result<(u32, i32)> {
        use adv_nt::protocol::ResumeThreadRequest;
        let mut req = ResumeThreadRequest {
            handle,
            ..Default::default()
        };
        let reply = self.request(&mut req, &[], &mut [])?;
        Ok((reply.header.error, reply.count))
    }

    pub fn terminate_thread(&mut self, handle: u32, exit_code: u32) -> io::Result<(u32, bool)> {
        use adv_nt::protocol::TerminateThreadRequest;
        let mut req = TerminateThreadRequest {
            handle,
            exit_code: exit_code as i32,
            ..Default::default()
        };
        let reply = self.request(&mut req, &[], &mut [])?;
        Ok((reply.header.error, reply.self_ != 0))
    }

    pub fn duplicate_handle(
        &mut self,
        src_process: u32,
        src_handle: u32,
        dst_process: u32,
        access: u32,
        attributes: u32,
        options: u32,
    ) -> io::Result<(u32, u32)> {
        use adv_nt::protocol::DupHandleRequest;
        let mut req = DupHandleRequest {
            src_process,
            src_handle,
            dst_process,
            access,
            attributes,
            options,
            ..Default::default()
        };
        let reply = self.request(&mut req, &[], &mut [])?;
        if options & 1 != 0 {
            self.inproc.borrow_mut().remove(&src_handle);
        }
        Ok((reply.header.error, reply.handle))
    }

    pub fn has_inproc_sync(&self) -> bool {
        self.connection.inproc_device_fd().is_some()
    }

    fn inproc_fd(&mut self, handle: u32) -> io::Result<Result<CachedInproc, u32>> {
        if let Some(cached) = self.inproc.borrow().get(&handle) {
            return Ok(Ok(cached.clone()));
        }
        let time = self.progress.time();
        let result = self
            .connection
            .inproc_sync_fd(&mut self.progress, time, handle)
            .map_err(io::Error::other)?;
        match result {
            Ok((fd, kind, access)) => {
                let entry = CachedInproc {
                    fd: Rc::new(fd),
                    kind,
                    access,
                };
                if handle < 0xffff_fffa {
                    self.inproc.borrow_mut().insert(handle, entry.clone());
                }
                Ok(Ok(entry))
            }
            Err(status) => Ok(Err(status)),
        }
    }

    /// Executes an ntsync object ioctl when the server uses in-process sync.
    /// Returns `Ok(None)` when the server does not expose in-process sync.
    pub fn inproc_operation(
        &mut self,
        handle: u32,
        kind: u32,
        access: u32,
        command: u32,
        mut value: [u32; 2],
    ) -> io::Result<Option<Result<[u32; 2], u32>>> {
        if !self.has_inproc_sync() {
            return Ok(None);
        }
        let cached = match self.inproc_fd(handle)? {
            Ok(v) => v,
            Err(adv_nt::status::NOT_IMPLEMENTED) => return Ok(None),
            Err(status) => return Ok(Some(Err(status))),
        };
        if kind != 0 && kind != cached.kind {
            return Ok(Some(Err(adv_nt::status::OBJECT_TYPE_MISMATCH)));
        }
        if cached.access & access != access {
            return Ok(Some(Err(0xc000_0022)));
        }
        // SAFETY: value holds the two u32 words used by every ntsync object ioctl.
        match unsafe { adv_nt::ntsync::ioctl(cached.fd.as_raw_fd(), command, value.as_mut_ptr()) } {
            Ok(_) => Ok(Some(Ok(value))),
            Err(libc::EOWNERDEAD) if command == adv_nt::ntsync::MUTEX_READ => {
                value[0] = u32::MAX;
                Ok(Some(Ok(value)))
            }
            Err(errno) => Ok(Some(Err(inproc_errno_to_status(errno, command)))),
        }
    }

    /// Performs a single zero-timeout ntsync wait poll when in-process sync is active.
    pub fn inproc_wait_immediate(
        &mut self,
        handles: &[u32],
        wait_all: bool,
    ) -> io::Result<Option<u32>> {
        let Some(device_fd) = self.connection.inproc_device_fd() else {
            return Ok(None);
        };
        let time = self.progress.time();
        self.progress.step(time);
        let mut fds = Vec::with_capacity(handles.len());
        let mut raw_fds = Vec::with_capacity(handles.len());
        for &handle in handles {
            match self.inproc_fd(handle)? {
                Ok(cached) => {
                    if cached.access & 0x0010_0000 == 0 {
                        return Ok(Some(0xc000_0022));
                    }
                    raw_fds.push(cached.fd.as_raw_fd());
                    fds.push(cached.fd);
                }
                Err(adv_nt::status::NOT_IMPLEMENTED) => return Ok(None),
                Err(status) => return Ok(Some(status)),
            }
        }
        let args = adv_nt::ntsync::WaitArgs {
            timeout: 0,
            objs: raw_fds.as_ptr() as u64,
            count: raw_fds.len() as u32,
            index: 0,
            flags: 0,
            owner: self.tid.max(1),
            alert: 0,
            pad: 0,
        };
        let request = if wait_all {
            adv_nt::ntsync::WAIT_ALL
        } else {
            adv_nt::ntsync::WAIT_ANY
        };
        // SAFETY: raw_fds lives through the wait_ioctl call and contains valid ntsync descriptors.
        let pending = match unsafe { adv_nt::ntsync::wait_ioctl(device_fd, request, &args) } {
            Ok(p) => p,
            Err(errno) => return Ok(Some(inproc_errno_to_status(errno, request))),
        };
        let status = match pending.result() {
            Some(Ok((index, abandoned))) => {
                if abandoned {
                    0x80 + index
                } else {
                    index
                }
            }
            Some(Err(errno)) => inproc_errno_to_status(errno, request),
            None => 0x102,
        };
        drop(pending);
        drop(fds);
        Ok(Some(status))
    }

    pub fn call_raw(
        &mut self,
        fixed: &mut [u8; FIXED_SIZE],
        data: &[&[u8]],
        reply_data: &mut [u8],
    ) -> io::Result<usize> {
        let time = self.progress.time();
        self.connection
            .call_raw(&mut self.progress, time, fixed, data, reply_data)
            .map_err(io::Error::other)
    }

    pub(super) fn lookup_atom(&mut self, name: &[u8], add: bool) -> io::Result<(u32, u32)> {
        use adv_nt::protocol::{AddAtomRequest, FindAtomRequest};
        if add {
            let reply = self.request(&mut AddAtomRequest::default(), &[name], &mut [])?;
            Ok((reply.header.error, reply.atom))
        } else {
            let reply = self.request(&mut FindAtomRequest::default(), &[name], &mut [])?;
            Ok((reply.header.error, reply.atom))
        }
    }

    pub(super) fn delete_atom(&mut self, atom: u16) -> io::Result<u32> {
        use adv_nt::protocol::DeleteAtomRequest;
        let mut request = DeleteAtomRequest {
            atom: u32::from(atom),
            ..Default::default()
        };
        Ok(self.request(&mut request, &[], &mut [])?.header.error)
    }

    pub(super) fn call<R: Request>(
        &mut self,
        request: &mut R,
        data: &[&[u8]],
        reply_data: &mut [u8],
    ) -> io::Result<R::Reply> {
        self.request(request, data, reply_data)
    }
}

fn inproc_errno_to_status(errno: i32, command: u32) -> u32 {
    match errno {
        libc::EOVERFLOW if command == adv_nt::ntsync::SEM_RELEASE => 0xc000_0047,
        libc::EOVERFLOW => 0xc000_0191,
        libc::EPERM => 0xc000_0046,
        libc::EINVAL => adv_nt::status::INVALID_PARAMETER,
        libc::ETIMEDOUT => 0x102,
        libc::EBADF => adv_nt::status::INVALID_HANDLE,
        libc::ENOMEM => adv_nt::status::NO_MEMORY,
        _ => adv_nt::status::INVALID_PARAMETER,
    }
}
