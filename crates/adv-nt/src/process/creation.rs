//! Wine's new_process/new_thread handshake. The supervisor creates the machine
//! only after this host call returns its execution lease.
use crate::{
    file,
    host::Caller,
    object::{Attributes, read_u32, write_bytes, write_u32},
    protocol, section, server,
    status::{self, Error},
};
use adv_machine::{Env, Outcome};
use std::cell::Cell;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::rc::Rc;

pub struct Child {
    pub socket: UnixStream,
    pub image: String,
    pub machine: u16,
}

pub struct Children {
    pub pending: Vec<Child>,
    amd64: bool,
    live: Rc<Cell<usize>>,
    total: Rc<Cell<usize>>,
}
impl Default for Children {
    fn default() -> Self {
        Self {
            pending: vec![],
            amd64: false,
            live: Rc::new(Cell::new(1)),
            total: Rc::new(Cell::new(1)),
        }
    }
}
impl Children {
    pub fn unified() -> Self {
        Self {
            amd64: true,
            ..Self::default()
        }
    }
    pub(crate) fn available(&self) -> bool {
        self.live.get() < 8 && self.total.get() < 128
    }
    pub fn fork(&self) -> Self {
        Self {
            pending: vec![],
            amd64: self.amd64,
            live: self.live.clone(),
            total: self.total.clone(),
        }
    }
    pub fn exited(&self) {
        self.live.set(self.live.get() - 1);
    }
}

pub fn create(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    if env.ext.try_get::<Children>().is_none() {
        return Outcome::Return(status::NOT_SUPPORTED);
    }
    let children = env.ext.get::<Children>();
    if !children.available() {
        return Outcome::Return(status::NO_MEMORY);
    }
    let result = prepare(env, args);
    let Created {
        info,
        process,
        thread,
        pid,
        tid,
        pe_info,
    } = match result {
        Ok(value) => value,
        Err(error) => return status::finish(Err(error)),
    };
    let args = args.to_vec();
    Outcome::host_request(move |env| {
        crate::sync::wait_then(env, info, move |env, code| {
            let result = (|| {
                check_startup(env, info, code)?;
                let list = args[10];
                let count = read_u32(env, list)?.saturating_sub(4) / 16;
                for index in 0..count {
                    let at = list + 4 + index * 16;
                    let output = match read_u32(env, at)? {
                        0x10003 => [pid.to_le_bytes(), tid.to_le_bytes()].concat(),
                        6 => section::image_information(&pe_info).to_vec(),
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

pub(crate) fn check_startup(env: &mut impl Caller, info: u32, code: u32) -> Result<(), Error> {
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
    Ok(())
}

const PROCESS_CREATE_FLAGS_INHERIT_HANDLES: u32 = 4;

pub(crate) struct Created {
    pub info: u32,
    pub process: u32,
    pub thread: u32,
    pub pid: u32,
    pub tid: u32,
    pub pe_info: [u8; section::PE_IMAGE_INFO_SIZE],
}

fn prepare(env: &mut Env<'_>, args: &[u32]) -> Result<Created, Error> {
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
    if !children.available() {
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
    let Created {
        info,
        process,
        thread,
        ..
    } = launch(env, image, params, &request)?;
    for handle in [info, process, thread] {
        server::close(env, handle)?;
    }
    Ok(())
}

fn launch(
    env: &mut Env<'_>,
    mut image: String,
    params: u32,
    request: &Request,
) -> Result<Created, Error> {
    let pe_info = inspect(env, &mut image)?;
    // Sysnative is an alias in the WoW64 caller's namespace only. The
    // unredirected child must open the same file that inspect just mapped.
    const SYSNATIVE: &str = r"\??\C:\windows\sysnative\";
    if section::ImageInfo::parse(&pe_info).machine == section::MACHINE_AMD64
        && image
            .get(..SYSNATIVE.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(SYSNATIVE))
    {
        image.replace_range(..SYSNATIVE.len(), r"\??\C:\windows\system32\");
    }
    let (startup, environment) = crate::params::serialize_startup(env, params, &image)?;
    let attributes = |address| {
        if address == 0 {
            Ok(Attributes {
                root: 0,
                attributes: 0,
                name: None,
                security: vec![],
            })
        } else {
            Attributes::read(env, address)
        }
    };
    let process_attr = attributes(request.process_attr)?;
    let thread_attr = attributes(request.thread_attr)?;
    start(
        env,
        image,
        pe_info,
        &Launch {
            process_access: request.process_access,
            thread_access: request.thread_access,
            flags: request.flags,
            thread_flags: request.thread_flags,
            parent: request.parent,
            token: request.token,
            process_attr: process_attr.wire(),
            thread_attr: thread_attr.wire(),
            startup,
            environment,
        },
    )
}

pub(crate) fn inspect(
    env: &mut impl Caller,
    image: &mut String,
) -> Result<[u8; section::PE_IMAGE_INFO_SIZE], Error> {
    if !image.starts_with(r"\??\") {
        *image = format!(r"\??\{image}");
    }
    let file = file::open_path(env, image.encode_utf16().collect(), 0x80100000, 5, 0x60)?;
    let mapping = section::create_mapping(env, 0xf001f, None, 0, 0x20, 0x1000000, file);
    server::close(env, file)?;
    let (mapping, _) = mapping?;
    let mut request = protocol::GetMappingInfoRequest {
        handle: mapping,
        access: 1,
        ..Default::default()
    };
    let mut pe_info = [0; section::PE_IMAGE_INFO_SIZE];
    let answer = server::request(env, &mut request, &[], &mut pe_info);
    server::close(env, mapping)?;
    status::check(answer?.0.header.error)?;
    let machine = section::ImageInfo::parse(&pe_info).machine;
    match machine {
        server::MACHINE_I386 => (),
        section::MACHINE_AMD64 if env.ext().get::<Children>().amd64 => (),
        section::MACHINE_AMD64 => return Err(status::INVALID_IMAGE_WIN_64.into()),
        _ => return Err(status::INVALID_IMAGE_FORMAT.into()),
    }
    Ok(pe_info)
}

pub(crate) struct Launch {
    pub process_access: u32,
    pub thread_access: u32,
    pub flags: u32,
    pub thread_flags: u32,
    pub parent: u32,
    pub token: u32,
    pub process_attr: Vec<u8>,
    pub thread_attr: Vec<u8>,
    pub startup: Vec<u8>,
    pub environment: Vec<u8>,
}

pub(crate) fn start(
    env: &mut impl Caller,
    image: String,
    pe_info: [u8; section::PE_IMAGE_INFO_SIZE],
    request: &Launch,
) -> Result<Created, Error> {
    let machine = section::ImageInfo::parse(&pe_info).machine;
    let &Launch {
        process_access,
        thread_access,
        flags,
        thread_flags,
        parent,
        token,
        ..
    } = request;
    let Launch {
        process_attr,
        thread_attr,
        startup,
        environment,
        ..
    } = request;
    let (socket, other) = UnixStream::pair().map_err(|_| status::NO_MEMORY)?;
    server::pass_fd(env, other.as_raw_fd())?;
    let mut request = protocol::NewProcessRequest {
        token,
        parent_process: parent,
        flags,
        socket_fd: other.as_raw_fd(),
        access: process_access,
        machine,
        info_size: startup.len() as u32,
        ..Default::default()
    };
    if flags & PROCESS_CREATE_FLAGS_INHERIT_HANDLES != 0 {
        section::revoke_inherited_coherence(env);
    }
    let (process, _) = server::request(
        env,
        &mut request,
        &[process_attr, startup, environment],
        &mut [],
    )?;
    let thread = status::check(process.header.error)
        .and_then(|()| {
            let mut request = protocol::NewThreadRequest {
                process: process.handle,
                access: thread_access,
                flags: thread_flags,
                request_fd: -1,
                ..Default::default()
            };
            let (thread, _) = server::request(env, &mut request, &[thread_attr], &mut [])?;
            status::check(thread.header.error)?;
            Ok(thread)
        })
        .inspect_err(|_| {
            // Wine can allocate both handles even on a failed new_process reply.
            for handle in [process.handle, process.info] {
                if handle != 0 {
                    let _ = server::close(env, handle);
                }
            }
        })?;
    let children = env.ext_mut().get_mut::<Children>();
    children.live.set(children.live.get() + 1);
    children.total.set(children.total.get() + 1);
    children.pending.push(Child {
        socket,
        machine,
        image: image.trim_start_matches(r"\??\").to_owned(),
    });
    Ok(Created {
        info: process.info,
        process: process.handle,
        thread: thread.handle,
        pid: process.pid,
        tid: thread.tid,
        pe_info,
    })
}
