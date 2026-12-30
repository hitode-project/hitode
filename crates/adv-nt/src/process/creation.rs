//! Wine's new_process/new_thread handshake. The supervisor creates the machine
//! only after this host call returns its execution lease.
use crate::{
    file,
    object::{Attributes, read_u32, write_bytes, write_u32},
    protocol, section, server,
    status::{self, Error},
};
use adv_machine::{Env, Outcome};
use std::cell::{Cell, RefCell};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::rc::Rc;

pub struct Child {
    pub socket: UnixStream,
    pub image: String,
}

/// A child executable whose PE machine differs from the Win32 session
/// (for example an AMD64 PE32+ image launched by a 32-bit launcher).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrossArchChild {
    pub image: String,
    pub command_line: String,
    pub current_dir: String,
    pub machine: u16,
}

pub struct Children {
    pub pending: Vec<Child>,
    handoff: Rc<RefCell<Option<CrossArchChild>>>,
    live: Rc<Cell<usize>>,
    total: Rc<Cell<usize>>,
}
impl Default for Children {
    fn default() -> Self {
        Self {
            pending: vec![],
            handoff: Rc::new(RefCell::new(None)),
            live: Rc::new(Cell::new(1)),
            total: Rc::new(Cell::new(1)),
        }
    }
}
impl Children {
    pub fn fork(&self) -> Self {
        Self {
            pending: vec![],
            handoff: self.handoff.clone(),
            live: self.live.clone(),
            total: self.total.clone(),
        }
    }
    pub fn exited(&self) {
        self.live.set(self.live.get() - 1);
    }
    pub fn record_handoff(&self, child: CrossArchChild) {
        let mut slot = self.handoff.borrow_mut();
        if slot.is_none() {
            *slot = Some(child);
        }
    }
    pub fn take_handoff(&self) -> Option<CrossArchChild> {
        self.handoff.borrow_mut().take()
    }
}

pub fn create(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    if env.ext.try_get::<Children>().is_none() {
        return Outcome::Return(status::NOT_SUPPORTED);
    }
    let children = env.ext.get::<Children>();
    if children.live.get() >= 8 || children.total.get() >= 128 {
        return Outcome::Return(status::NO_MEMORY);
    }
    let prepared = match prepare(env, args) {
        Ok(value) => value,
        Err(error) => return status::finish(Err(error)),
    };
    let (info, process, thread, pid, tid, image_info) = match prepared {
        Prepared::Native(value) => value,
        Prepared::CrossArch {
            process,
            thread,
            pid,
            tid,
            image_info,
        } => {
            let result = write_creation_outputs(env, args, process, thread, pid, tid, &image_info);
            if result.is_err() {
                let _ = server::close(env, process);
                let _ = server::close(env, thread);
            }
            return status::finish(result);
        }
    };
    let args = args.to_vec();
    Outcome::host_request(move |env| {
        crate::sync::wait_then(env, info, move |env, code| {
            let result = (|| {
                status::check(code)?;
                let mut request = protocol::GetNewProcessInfoRequest {
                    info,
                    ..Default::default()
                };
                let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
                status::check(reply.header.error)?;
                if reply.success == 0 {
                    return Err((reply.exit_code as u32).max(1).into());
                }
                write_creation_outputs(env, &args, process, thread, pid, tid, &image_info)
            })();
            let _ = server::close(env, info);
            if result.is_err() {
                let _ = server::close(env, process);
                let _ = server::close(env, thread);
            }
            status::finish(result)
        })
    })
}

fn write_creation_outputs(
    env: &mut Env<'_>,
    args: &[u32],
    process: u32,
    thread: u32,
    pid: u32,
    tid: u32,
    image_info: &[u8; 48],
) -> Result<(), Error> {
    let list = args[10];
    let count = read_u32(env, list)?.saturating_sub(4) / 16;
    for index in 0..count {
        let at = list + 4 + index * 16;
        let output = match read_u32(env, at)? {
            0x10003 => [pid.to_le_bytes(), tid.to_le_bytes()].concat(),
            6 => image_info.to_vec(),
            _ => continue,
        };
        let len = (read_u32(env, at + 4)? as usize).min(output.len());
        write_bytes(env, read_u32(env, at + 8)?, &output[..len])?;
        let returned = read_u32(env, at + 12)?;
        if returned != 0 {
            write_u32(env, returned, len as u32)?;
        }
    }
    write_u32(env, args[0], process)?;
    write_u32(env, args[1], thread)?;
    Ok(())
}

const PROCESS_CREATE_FLAGS_INHERIT_HANDLES: u32 = 4;

type Created = (u32, u32, u32, u32, u32, [u8; 48]);

enum Prepared {
    Native(Created),
    CrossArch {
        process: u32,
        thread: u32,
        pid: u32,
        tid: u32,
        image_info: [u8; 48],
    },
}

fn prepare(env: &mut Env<'_>, args: &[u32]) -> Result<Prepared, Error> {
    let [
        process_out,
        thread_out,
        process_access,
        thread_access,
        process_attr,
        thread_attr,
        flags,
        thread_flags,
        params,
        _,
        list,
    ] = *<&[u32; 11]>::try_from(args).unwrap();
    write_u32(env, process_out, 0)?;
    write_u32(env, thread_out, 0)?;
    if thread_flags & !1 != 0 {
        return Err(status::INVALID_PARAMETER.into());
    }
    let mut image =
        super::read_unicode_string(env.cpu, params + 0x38).ok_or(status::ACCESS_VIOLATION)?;
    let count = read_u32(env, list)?.saturating_sub(4) / 16;
    let mut parent = 0;
    let mut token = 0;
    for index in 0..count {
        let at = list + 4 + index * 16;
        match read_u32(env, at)? {
            0x20000 => parent = read_u32(env, at + 8)?,
            0x60002 => token = read_u32(env, at + 8)?,
            0x20005 => {
                let size = read_u32(env, at + 4)?;
                let mut bytes = vec![0; size as usize];
                env.cpu
                    .read(read_u32(env, at + 8)?, &mut bytes)
                    .map_err(|_| status::ACCESS_VIOLATION)?;
                image = String::from_utf16_lossy(
                    &bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|b| u16::from_le_bytes(*b))
                        .collect::<Vec<_>>(),
                );
            }
            0x60001 => return Err(status::NOT_SUPPORTED.into()),
            _ => {}
        }
    }
    let request = Request {
        process_access,
        thread_access,
        process_attr,
        thread_attr,
        flags,
        thread_flags,
        parent,
        token,
    };
    launch(env, image, params, &request)
}

/// What NtCreateUserProcess asks of a new process besides its image and
/// parameters.
#[derive(Default)]
struct Request {
    process_access: u32,
    thread_access: u32,
    process_attr: u32,
    thread_attr: u32,
    flags: u32,
    thread_flags: u32,
    parent: u32,
    token: u32,
}

/// Starts a copy of the current process from its own parameters: its image,
/// command line, directory and environment. The copy inherits no handles.
pub(crate) fn respawn(env: &mut Env<'_>) -> Result<(), Error> {
    let children = env.ext.try_get::<Children>().ok_or(status::NOT_SUPPORTED)?;
    if children.live.get() >= 8 || children.total.get() >= 128 {
        return Err(status::NO_MEMORY.into());
    }
    let params = read_u32(env, env.sys.peb + super::peb::PROCESS_PARAMETERS)?;
    let image =
        super::read_unicode_string(env.cpu, params + 0x38).ok_or(status::ACCESS_VIOLATION)?;
    let request = Request {
        process_access: 0x001f_ffff,
        thread_access: 0x001f_ffff,
        ..Request::default()
    };
    match launch(env, image, params, &request)? {
        Prepared::Native((info, process, thread, ..)) => {
            for handle in [info, process, thread] {
                server::close(env, handle)?;
            }
        }
        Prepared::CrossArch {
            process, thread, ..
        } => {
            for handle in [process, thread] {
                server::close(env, handle)?;
            }
        }
    }
    Ok(())
}

fn read_param_string(env: &Env<'_>, params: u32, field: u32) -> String {
    let Ok(flags) = read_u32(env, params + 8) else {
        return String::new();
    };
    let normalized = flags & 1 != 0;
    let Ok(header) = read_u32(env, params + field) else {
        return String::new();
    };
    let len = (header & 0xffff) as usize;
    let Ok(mut ptr) = read_u32(env, params + field + 4) else {
        return String::new();
    };
    if len == 0 || ptr == 0 || len > 65536 {
        return String::new();
    }
    if !normalized {
        ptr = ptr.wrapping_add(params);
    }
    let mut bytes = vec![0u8; len];
    if env.cpu.read(ptr, &mut bytes).is_err() {
        return String::new();
    }
    String::from_utf16_lossy(
        &bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes(*b))
            .take_while(|&u| u != 0)
            .collect::<Vec<_>>(),
    )
}

fn create_signaled_placeholder_handle(env: &mut Env<'_>) -> Result<u32, Error> {
    let mut request = protocol::CreateEventRequest {
        access: 0x001f_0003,
        manual_reset: 1,
        initial_state: 1,
        ..Default::default()
    };
    let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
    status::check(reply.header.error)?;
    Ok(reply.handle)
}

const STATUS_INVALID_IMAGE_WIN_64: u32 = 0xc000_035a;

fn prepare_amd64_handoff(
    env: &mut Env<'_>,
    image: &str,
    params: u32,
    image_info: [u8; 48],
) -> Result<Prepared, Error> {
    let current_dir = read_param_string(env, params, 0x24);
    let command_line = read_param_string(env, params, 0x40);
    let process = create_signaled_placeholder_handle(env)?;
    let thread = match create_signaled_placeholder_handle(env) {
        Ok(handle) => handle,
        Err(error) => {
            let _ = server::close(env, process);
            return Err(error);
        }
    };
    let children = env.ext.get_mut::<Children>();
    let next = children.total.get() + 1;
    children.total.set(next);
    children.record_handoff(CrossArchChild {
        image: image.trim_start_matches(r"\??\").to_owned(),
        command_line,
        current_dir,
        machine: section::MACHINE_AMD64,
    });
    let pid = 0x4000_0000u32.wrapping_add((next as u32) * 8);
    let tid = pid.wrapping_add(4);
    Ok(Prepared::CrossArch {
        process,
        thread,
        pid,
        tid,
        image_info,
    })
}

fn try_pe64_image_info(env: &Env<'_>, image: &str) -> Option<[u8; 48]> {
    let devices = env.ext.try_get::<file::Files>()?.dosdevices.clone();
    let mounts = env
        .ext
        .try_get::<file::volume::Mounts>()
        .cloned()
        .unwrap_or_default();
    let nt_name: Vec<u16> = image.encode_utf16().collect();
    let lookup = mounts
        .lookup(&devices, &nt_name)
        .unwrap_or_else(|| crate::path::lookup(&devices, &nt_name));
    let Ok(crate::path::Lookup::Found(host)) = lookup else {
        return None;
    };
    let opened = std::fs::File::open(host).ok()?;
    let bytes = file::volume::read_all(&mounts, opened.as_raw_fd()).ok()?;
    let pe = adv_pe::Pe64Image::parse(&bytes).ok()?;
    Some(section::image_information_pe64(&bytes, &pe))
}

fn launch(
    env: &mut Env<'_>,
    mut image: String,
    params: u32,
    request: &Request,
) -> Result<Prepared, Error> {
    let &Request {
        process_access,
        thread_access,
        process_attr,
        thread_attr,
        flags,
        thread_flags,
        parent,
        token,
    } = request;
    if !image.starts_with(r"\??\") {
        image = format!(r"\??\{image}");
    }
    let file = file::open_path(env, image.encode_utf16().collect(), 0x80100000, 5, 0x60)?;
    let mapping = section::create_mapping(env, 0xf001f, None, 0, 0x20, 0x1000000, file);
    server::close(env, file)?;
    let (mapping, _) = match mapping {
        Ok(value) => value,
        Err(Error::Status(STATUS_INVALID_IMAGE_WIN_64)) => {
            if let Some(image_info) = try_pe64_image_info(env, &image) {
                return prepare_amd64_handoff(env, &image, params, image_info);
            }
            return Err(STATUS_INVALID_IMAGE_WIN_64.into());
        }
        Err(error) => return Err(error),
    };
    let mut request = protocol::GetMappingInfoRequest {
        handle: mapping,
        access: 1,
        ..Default::default()
    };
    let mut pe_info = [0; section::PE_IMAGE_INFO_SIZE];
    let answer = server::request(env, &mut request, &[], &mut pe_info);
    server::close(env, mapping)?;
    status::check(answer?.0.header.error)?;
    let image_info = section::image_information(&pe_info);
    let machine = section::image_machine(&pe_info);
    if machine == section::MACHINE_AMD64 {
        return prepare_amd64_handoff(env, &image, params, image_info);
    }
    let (startup, environment) = crate::params::serialize_startup(env, params, &image)?;
    let (socket, other) = UnixStream::pair().map_err(|_| status::NO_MEMORY)?;
    server::pass_fd(env, other.as_raw_fd())?;
    let attr = if process_attr == 0 {
        Attributes {
            root: 0,
            attributes: 0,
            name: None,
            security: vec![],
        }
    } else {
        Attributes::read(env, process_attr)?
    };
    let mut request = protocol::NewProcessRequest {
        token,
        parent_process: parent,
        flags,
        socket_fd: other.as_raw_fd(),
        access: process_access,
        machine: server::MACHINE_I386,
        info_size: startup.len() as u32,
        ..Default::default()
    };
    if flags & PROCESS_CREATE_FLAGS_INHERIT_HANDLES != 0 {
        section::revoke_inherited_coherence(env);
    }
    let (process, _) = server::request(
        env,
        &mut request,
        &[&attr.wire(), &startup, &environment],
        &mut [],
    )?;
    status::check(process.header.error)?;
    let attr = if thread_attr == 0 {
        Attributes {
            root: 0,
            attributes: 0,
            name: None,
            security: vec![],
        }
    } else {
        Attributes::read(env, thread_attr)?
    };
    let mut request = protocol::NewThreadRequest {
        process: process.handle,
        access: thread_access,
        flags: thread_flags,
        request_fd: -1,
        ..Default::default()
    };
    let (thread, _) = server::request(env, &mut request, &[&attr.wire()], &mut [])?;
    status::check(thread.header.error)?;
    let children = env.ext.get_mut::<Children>();
    children.live.set(children.live.get() + 1);
    children.total.set(children.total.get() + 1);
    children.pending.push(Child {
        socket,
        image: image.trim_start_matches(r"\??\").to_owned(),
    });
    Ok(Prepared::Native((
        process.info,
        process.handle,
        thread.handle,
        process.pid,
        thread.tid,
        image_info,
    )))
}
