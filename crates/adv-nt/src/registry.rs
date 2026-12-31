//! Registry system calls, after Wine's `unix/registry.c`: the server holds
//! the registry; these calls pass the request on and lay out the reply.
//! Complete small value reads are cached until any registry mutation or
//! handle retirement on this execution owner, including another process's.

use adv_machine::{Env, Outcome};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};

use crate::host::{Caller, Host, Reply, read_pointer};
use crate::object::{
    Attributes, read_handle, read_u32, read_unicode_string, unicode_string, write_bytes,
    write_handle, write_u32,
};
use crate::protocol::{
    CreateKeyRequest, DeleteKeyRequest, DeleteKeyValueRequest, EnumKeyRequest, EnumKeyValueRequest,
    FlushKeyRequest, GetKeyValueRequest, GetTokenSidRequest, OpenKeyRequest, Request,
    SetKeyValueRequest,
};
use crate::server;
use crate::status::{self, Error, Status};

const OBJ_OPENIF: u32 = 0x80;
const OBJ_CASE_INSENSITIVE: u32 = 0x40;
const OBJECT_PATH_SYNTAX_BAD: Status = 0xc000_003b;
const BUFFER_OVERFLOW: Status = 0x8000_0005;
const NO_MORE_ENTRIES: Status = 0x8000_001a;
const KEY_READ: u32 = 0x2_0019;
const KEY_BASIC_INFORMATION: i32 = 0;
const KEY_NODE_INFORMATION: i32 = 1;
const KEY_FULL_INFORMATION: i32 = 2;
const KEY_NAME_INFORMATION: i32 = 3;
const KEY_CACHED_INFORMATION: i32 = 4;
/// The longest key name, in bytes.
const MAX_KEY_NAME: usize = 255 * 2;
const REG_CREATED_NEW_KEY: u32 = 1;
const REG_OPENED_EXISTING_KEY: u32 = 2;
/// The longest value name, in bytes.
const MAX_VALUE_LENGTH: usize = 16383 * 2;

const KEY_VALUE_BASIC: u32 = 0;
const KEY_VALUE_FULL: u32 = 1;
const KEY_VALUE_PARTIAL: u32 = 2;
const KEY_VALUE_PARTIAL_ALIGN64: u32 = 3;

thread_local! {
    static REVISION: Cell<u64> = const { Cell::new(0) };
    static CONTENT_REVISION: Cell<u64> = const { Cell::new(0) };
}

/// Revision bumped only when registry keys or values are mutated (not on handle
/// closes), shared by caches that depend on registry contents such as INI
/// `IniFileMapping`.
pub(crate) fn content_revision() -> u64 {
    CONTENT_REVISION.get()
}

/// Typed/raw requests and direct handle closes pass here before the server can
/// change keys or retire handles. Processes share the execution owner's revision.
pub(crate) fn invalidate_request(number: i32) {
    use crate::protocol::{
        CloseHandleRequest, DupHandleRequest, LoadRegistryRequest, RenameKeyRequest,
        UnloadRegistryRequest,
    };
    if matches!(
        number,
        CreateKeyRequest::NUMBER
            | SetKeyValueRequest::NUMBER
            | DeleteKeyValueRequest::NUMBER
            | DeleteKeyRequest::NUMBER
            | RenameKeyRequest::NUMBER
            | LoadRegistryRequest::NUMBER
            | UnloadRegistryRequest::NUMBER
    ) {
        CONTENT_REVISION.set(CONTENT_REVISION.get().wrapping_add(1));
        REVISION.set(REVISION.get().wrapping_add(1));
    } else if matches!(
        number,
        CloseHandleRequest::NUMBER | DupHandleRequest::NUMBER
    ) {
        REVISION.set(REVISION.get().wrapping_add(1));
    }
}

#[derive(Clone)]
struct Value {
    kind: u32,
    total: u32,
    data: Vec<u8>,
}

#[derive(Default)]
struct Values {
    revision: u64,
    entries: usize,
    keys: HashMap<u32, HashMap<Vec<u8>, Value>>,
}

impl Values {
    fn current(&mut self) -> &mut Self {
        if self.revision != REVISION.get() {
            self.keys.clear();
            self.entries = 0;
            self.revision = REVISION.get();
        }
        self
    }

    fn get(&mut self, key: u32, name: &[u8], limit: usize) -> Option<Value> {
        let value = self.current().keys.get(&key)?.get(name)?;
        Some(Value {
            kind: value.kind,
            total: value.total,
            data: value.data[..value.data.len().min(limit)].to_vec(),
        })
    }

    fn insert(&mut self, key: u32, name: &[u8], value: &Value) {
        if value.data.len() != value.total as usize || value.data.len() > 4096 {
            return;
        }
        self.current();
        if self.entries == 256 {
            self.keys.clear();
            self.entries = 0;
        }
        self.keys
            .entry(key)
            .or_default()
            .insert(name.to_vec(), value.clone());
        self.entries += 1;
    }
}

fn read_value(env: &mut impl Caller, key: u32, name: &[u8], limit: usize) -> Result<Value, Error> {
    if let Some(value) = env
        .ext_mut()
        .get_or_default::<Values>()
        .get(key, name, limit)
    {
        return Ok(value);
    }
    let mut request = GetKeyValueRequest {
        hkey: key,
        ..Default::default()
    };
    let mut data = vec![0; limit];
    let (reply, size) = server::request(env, &mut request, &[name], &mut data)?;
    status::check(reply.header.error)?;
    data.truncate(size);
    let value = Value {
        kind: reply.r#type as u32,
        total: reply.total,
        data,
    };
    env.ext_mut().get_mut::<Values>().insert(key, name, &value);
    Ok(value)
}

/// STATUS_PREDEFINED_HANDLE
const PREDEFINED_HANDLE: u32 = 0x4000_0016;
const REG_OPTION_VOLATILE: u32 = 1;
/// Names a key as given, whichever machine's process asks. The platform's own
/// settings name the view they mean.
const KEY_WOW64_64KEY: u32 = 0x100;
const REG_SZ: i32 = 1;
const KEY_SET_VALUE: u32 = 2;
const KEY_CREATE_SUB_KEY: u32 = 4;

/// Sets string value `name` of the volatile key at registry path `key`,
/// for the platform itself. Missing parents are created as lasting keys,
/// one at a time, as the server creates only the last element of a name.
pub fn set_volatile_string(
    env: &mut impl Caller,
    key: &str,
    name: &str,
    value: &str,
) -> Result<(), Error> {
    let value = bytes(&value.encode_utf16().chain([0]).collect::<Vec<_>>());
    set_volatile_value(env, key, name, REG_SZ, &value)
}

/// Sets a list of strings, terminated by an additional NUL, for the platform.
pub fn set_volatile_multi_string(
    env: &mut impl Caller,
    key: &str,
    name: &str,
    values: &[String],
) -> Result<(), Error> {
    let value: Vec<u16> = values
        .iter()
        .flat_map(|value| value.encode_utf16().chain([0]))
        .chain([0])
        .collect();
    set_volatile_value(env, key, name, 7, &bytes(&value))
}

/// Sets typed bytes of a platform-owned volatile value.
pub fn set_volatile_value(
    env: &mut impl Caller,
    key: &str,
    name: &str,
    kind: i32,
    value: &[u8],
) -> Result<(), Error> {
    let mut hkey = 0;
    let elements: Vec<&str> = key
        .split('\\')
        .filter(|element| !element.is_empty())
        .collect();
    // `\Registry\Machine` always exists.
    let (root, rest) = elements.split_at(2.min(elements.len()));
    let mut path = vec![format!("\\{}", root.join("\\"))];
    path.extend(rest.iter().map(|element| element.to_string()));
    for (index, element) in path.iter().enumerate() {
        let last = index + 1 == path.len();
        let attributes = Attributes {
            security: Vec::new(),
            root: hkey,
            attributes: OBJ_OPENIF | OBJ_CASE_INSENSITIVE,
            name: Some(element.encode_utf16().collect()),
        };
        let mut request = CreateKeyRequest {
            access: KEY_WOW64_64KEY
                | if last {
                    KEY_SET_VALUE
                } else {
                    KEY_CREATE_SUB_KEY
                },
            options: if last { REG_OPTION_VOLATILE } else { 0 },
            ..Default::default()
        };
        let created = server::request(env, &mut request, &[&attributes.wire(), &[]], &mut []);
        if hkey != 0 {
            server::close(env, hkey)?;
        }
        let (reply, _) = created?;
        if !matches!(
            reply.header.error,
            status::SUCCESS | status::OBJECT_NAME_EXISTS
        ) {
            return Err(reply.header.error.into());
        }
        hkey = reply.hkey;
    }
    let name = bytes(&name.encode_utf16().collect::<Vec<_>>());
    let mut request = SetKeyValueRequest {
        hkey,
        r#type: kind,
        namelen: name.len() as u32,
        ..Default::default()
    };
    let set = server::request(env, &mut request, &[&name, value], &mut [])
        .and_then(|(reply, _)| status::check(reply.header.error));
    server::close(env, hkey)?;
    set
}

/// Opens the key at the full path `key` in the view that the path names.
pub(crate) fn open_platform(env: &mut impl Caller, key: &str) -> Result<u32, Error> {
    let path = bytes(&key.encode_utf16().collect::<Vec<_>>());
    open_named(env, 0, KEY_READ | KEY_WOW64_64KEY, 0, &path)
}

/// Read a platform-owned setting before a temporary host override.
pub fn platform_value(
    env: &mut impl Caller,
    key: &str,
    name: &str,
) -> Result<Option<(u32, Vec<u8>)>, Error> {
    let hkey = match open_platform(env, key) {
        Ok(key) => key,
        Err(Error::Status(status::OBJECT_NAME_NOT_FOUND | status::OBJECT_PATH_NOT_FOUND)) => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let name = bytes(&name.encode_utf16().collect::<Vec<_>>());
    let result = read_value(env, hkey, &name, MAX_VALUE_LENGTH);
    server::close(env, hkey)?;
    match result {
        Ok(value) => Ok(Some((value.kind, value.data))),
        Err(Error::Status(status::OBJECT_NAME_NOT_FOUND)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Remove a temporary platform setting that had no original value.
pub fn delete_platform_value(env: &mut impl Caller, key: &str, name: &str) -> Result<(), Error> {
    let hkey = open_named(
        env,
        0,
        KEY_SET_VALUE | KEY_WOW64_64KEY,
        0,
        &bytes(&key.encode_utf16().collect::<Vec<_>>()),
    )?;
    let mut request = DeleteKeyValueRequest {
        hkey,
        ..Default::default()
    };
    let name = bytes(&name.encode_utf16().collect::<Vec<_>>());
    let result = server::request(env, &mut request, &[&name], &mut [])
        .and_then(|(reply, _)| status::check(reply.header.error));
    server::close(env, request.hkey)?;
    result
}

/// NtOpenKey(*key, access, *attributes)
pub fn open<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    status::finish(open_key(env, args[0], args[1] as u32, args[2]))
}

/// NtOpenKeyEx(*key, access, *attributes, options)
pub fn open_ex<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    status::finish(open_key(env, args[0], args[1] as u32, args[2]))
}

fn open_key(env: &mut impl Host, key: u64, access: u32, attributes: u64) -> Result<(), Error> {
    write_handle(env, key, 0)?;
    // OBJECT_ATTRIBUTES is six pointer-sized fields.
    let size = env.pointer();
    if u64::from(read_u32(env, attributes)?) != 6 * size {
        return Err(status::INVALID_PARAMETER.into());
    }
    let name = read_pointer(env, attributes + 2 * size)?;
    if env.is_64() && unicode_string(env, name)?.2 & 1 != 0 {
        return Err(0x8000_0002.into()); // STATUS_DATATYPE_MISALIGNMENT
    }
    let name = read_unicode_string(env, name)?;
    let root = read_handle(env, attributes + size)?;
    let flags = read_u32(env, attributes + 3 * size)?;
    let opened = open_named(env, root, access, flags, &bytes(&name))?;
    write_handle(env, key, opened)?;
    Ok(())
}

fn open_named(
    env: &mut impl Caller,
    parent: u32,
    access: u32,
    attributes: u32,
    name: &[u8],
) -> Result<u32, Error> {
    let mut request = OpenKeyRequest {
        parent,
        access,
        attributes: attributes | OBJ_CASE_INSENSITIVE,
        ..Default::default()
    };
    let (reply, _) = server::request(env, &mut request, &[name], &mut [])?;
    status::check(reply.header.error)?;
    Ok(reply.hkey)
}

/// Opens key `name` under `parent`, or a full `\Registry` path, for the
/// platform's own reads.
pub fn open_for_reading(env: &mut impl Caller, parent: u32, name: &str) -> Result<u32, Error> {
    let name: Vec<u16> = name.encode_utf16().collect();
    open_named(env, parent, KEY_READ, 0, &bytes(&name))
}

/// The name of subkey `index` of `key`, or `None` past the last one.
pub fn subkey(env: &mut impl Caller, key: u32, index: u32) -> Result<Option<Vec<u16>>, Error> {
    let mut request = EnumKeyRequest {
        hkey: key,
        index: index as i32,
        info_class: KEY_BASIC_INFORMATION,
        ..Default::default()
    };
    let mut name = vec![0u8; MAX_KEY_NAME];
    let (reply, size) = server::request(env, &mut request, &[], &mut name)?;
    match reply.header.error {
        NO_MORE_ENTRIES => return Ok(None),
        error => status::check(error)?,
    }
    let size = size.min(reply.namelen as usize);
    Ok(Some(
        name[..size]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect(),
    ))
}

/// The type and data of value `name` of `key`, if it exists and holds at
/// most `limit` bytes.
pub fn value(
    env: &mut impl Caller,
    key: u32,
    name: &str,
    limit: usize,
) -> Result<Option<(u32, Vec<u8>)>, Error> {
    let name: Vec<u16> = name.encode_utf16().collect();
    let mut request = GetKeyValueRequest {
        hkey: key,
        ..Default::default()
    };
    let mut data = vec![0u8; limit];
    let (reply, size) = server::request(env, &mut request, &[&bytes(&name)], &mut data)?;
    if reply.header.error != status::SUCCESS || reply.total as usize > limit {
        return Ok(None);
    }
    data.truncate(size);
    Ok(Some((reply.r#type as u32, data)))
}

/// One enumerated registry value.
pub struct NamedValue {
    pub name: Vec<u16>,
    pub kind: u32,
    pub data: Vec<u8>,
}

/// Value `index` of `key`, or `None` past the last one. Data beyond `limit`
/// bytes is cut off.
pub fn value_at(
    env: &mut impl Caller,
    key: u32,
    index: u32,
    limit: usize,
) -> Result<Option<NamedValue>, Error> {
    let mut request = EnumKeyValueRequest {
        hkey: key,
        index: index as i32,
        info_class: KEY_VALUE_FULL as i32,
        ..Default::default()
    };
    let mut data = vec![0u8; MAX_KEY_NAME + limit];
    let (reply, size) = server::request(env, &mut request, &[], &mut data)?;
    match reply.header.error {
        NO_MORE_ENTRIES => return Ok(None),
        BUFFER_OVERFLOW => {}
        error => status::check(error)?,
    }
    let name_length = (reply.namelen as usize).min(size);
    let name = data[..name_length]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect();
    data.truncate(size);
    Ok(Some(NamedValue {
        name,
        kind: reply.r#type as u32,
        data: data.split_off(name_length),
    }))
}

/// NtCreateKey(*key, access, *attributes, index, *class, options, *disposition)
pub fn create<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[key, access, attributes, _, class, options, disposition] = args else {
        unreachable!()
    };
    let [access, options] = [access, options].map(|arg| arg as u32);
    status::finish((|| {
        write_handle(env, key, 0)?;
        let mut attributes = Attributes::read(env, attributes)?;
        if attributes.name.as_ref().is_none_or(Vec::is_empty) && attributes.root == 0 {
            return Err(OBJECT_PATH_SYNTAX_BAD.into());
        }
        attributes.attributes |= OBJ_OPENIF | OBJ_CASE_INSENSITIVE;
        let class = match class {
            0 => Vec::new(),
            class => bytes(&read_unicode_string(env, class)?),
        };
        let mut request = CreateKeyRequest {
            access,
            options,
            ..Default::default()
        };
        let objattr = attributes.wire();
        let (reply, _) = server::request(env, &mut request, &[&objattr, &class], &mut [])?;
        let created = match reply.header.error {
            status::SUCCESS => REG_CREATED_NEW_KEY,
            status::OBJECT_NAME_EXISTS => REG_OPENED_EXISTING_KEY,
            error => return Err(error.into()),
        };
        write_handle(env, key, reply.hkey)?;
        if disposition != 0 {
            write_u32(env, disposition, created)?;
        }
        crate::journal::on_registry_create(
            env,
            reply.hkey,
            options,
            created == REG_CREATED_NEW_KEY,
        );
        Ok(())
    })())
}

/// NtQueryValueKey(key, *name, class, *info, length, *result_length)
pub fn query_value<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[key, name, class, info, length, result_length] = args else {
        unreachable!()
    };
    let [key, class, length] = [key, class, length].map(|arg| arg as u32);
    status::finish((|| {
        let name = read_unicode_string(env, name)?;
        if 2 * name.len() > MAX_VALUE_LENGTH {
            return Err(status::OBJECT_NAME_NOT_FOUND.into());
        }
        let name = bytes(&name);
        // Where the name and the data go, and how much comes before them.
        let (minimum, name_at, data_at) = match class {
            KEY_VALUE_BASIC => (12, Some(12), None),
            KEY_VALUE_FULL => (20, Some(20), Some(20 + name.len() as u32)),
            KEY_VALUE_PARTIAL => (12, None, Some(12)),
            KEY_VALUE_PARTIAL_ALIGN64 => (8, None, Some(8)),
            _ => return Err(status::INVALID_PARAMETER.into()),
        };
        let fixed = minimum
            + if name_at.is_some() {
                name.len() as u32
            } else {
                0u32
            };
        if let Some(at) = name_at.filter(|_| length > minimum) {
            let count = name.len().min((length - minimum) as usize);
            write_bytes(env, info + at, &name[..count])?;
        }
        let limit = if data_at.is_some() {
            length.saturating_sub(fixed) as usize
        } else {
            0
        };
        let value = read_value(env, key, &name, limit)?;
        if let Some(at) = data_at {
            write_bytes(env, info + u64::from(at), &value.data)?;
        }
        let kind = value.kind;
        let header: Vec<u32> = match class {
            KEY_VALUE_BASIC => vec![0, kind, name.len() as u32],
            KEY_VALUE_FULL => vec![
                0,
                kind,
                20 + name.len() as u32,
                value.total,
                name.len() as u32,
            ],
            KEY_VALUE_PARTIAL => vec![0, kind, value.total],
            _ => vec![kind, value.total],
        };
        let header: Vec<u8> = header
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        write_bytes(env, info, &header[..header.len().min(length as usize)])?;
        let needed = fixed
            + if class == KEY_VALUE_BASIC {
                0
            } else {
                value.total
            };
        write_u32(env, result_length, needed)?;
        if length < minimum {
            Err(status::BUFFER_TOO_SMALL.into())
        } else if length < needed {
            Err(BUFFER_OVERFLOW.into())
        } else {
            Ok(())
        }
    })())
}

/// NtSetValueKey(key, *name, index, type, *data, size)
pub fn set_value<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[key, name, _, kind, data, size] = args else {
        unreachable!()
    };
    let [key, kind, size] = [key, kind, size].map(|arg| arg as u32);
    status::finish((|| {
        let name = read_unicode_string(env, name)?;
        if 2 * name.len() > MAX_VALUE_LENGTH {
            return Err(status::INVALID_PARAMETER.into());
        }
        let name = bytes(&name);
        let mut value = vec![0u8; size as usize];
        env.load(data, &mut value)?;
        let mut request = SetKeyValueRequest {
            hkey: key,
            r#type: kind as i32,
            namelen: name.len() as u32,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&name, &value], &mut [])?;
        status::check(reply.header.error)?;
        crate::journal::on_registry_write(env, key);
        Ok(())
    })())
}

/// NtNotifyChangeKey(key, event, apc, apc_context, *io, filter, subtree,
/// *buffer, length, asynchronous)
pub fn notify_change<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[
        key,
        event,
        apc,
        context,
        io,
        filter,
        subtree,
        buffer,
        length,
        asynchronous,
    ] = args
    else {
        unreachable!()
    };
    notify_change_multiple(
        env,
        &[
            key,
            0,
            0,
            event,
            apc,
            context,
            io,
            filter,
            subtree,
            buffer,
            length,
            asynchronous,
        ],
    )
}

/// NtNotifyChangeMultipleKeys(key, count, *attributes, event, apc,
/// apc_context, *io, filter, subtree, *buffer, length, asynchronous), as
/// Wine implements it: the other keys, the APC and the buffer are ignored.
pub fn notify_change_multiple<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[
        key,
        _,
        _,
        event,
        _,
        _,
        _,
        filter,
        subtree,
        _,
        _,
        asynchronous,
    ] = args
    else {
        unreachable!()
    };
    let [key, event, filter] = [key, event, filter].map(|arg| arg as u32);
    let asynchronous = asynchronous as u8 != 0;
    let event = if asynchronous {
        event
    } else {
        let mut request = crate::protocol::CreateEventRequest {
            access: EVENT_ALL_ACCESS,
            ..Default::default()
        };
        match server::request(env, &mut request, &[], &mut []) {
            Ok((reply, _)) if reply.header.error == status::SUCCESS => reply.handle,
            Ok((reply, _)) => return status::done(reply.header.error),
            Err(error) => return status::finish(Err::<(), _>(error)),
        }
    };
    let mut request = crate::protocol::SetRegistryNotificationRequest {
        hkey: key,
        event,
        subtree: i32::from(subtree as u8 != 0),
        filter,
        ..Default::default()
    };
    let result = server::request(env, &mut request, &[], &mut []);
    if asynchronous {
        return status::finish(result.and_then(|(reply, _)| status::check(reply.header.error)));
    }
    match result {
        Ok((reply, _)) if reply.header.error == status::PENDING => {
            crate::sync::wait_then(env, event, move |env, status| {
                end_notify(env, event, status)
            })
        }
        Ok((reply, _)) => end_notify(env, event, reply.header.error),
        Err(error) => {
            let _ = server::close(env, event);
            status::finish(Err::<(), _>(error))
        }
    }
}

/// Ends a synchronous notification, whose event is the platform's own.
fn end_notify<H: Caller>(env: &mut H, event: u32, status: Status) -> Reply<H> {
    match server::close(env, event) {
        Ok(()) => status::done(status),
        Err(error) => status::finish(Err::<(), _>(error)),
    }
}

const EVENT_ALL_ACCESS: u32 = 0x1f_0003;

/// NtDeleteKey(key)
pub fn delete<H: Caller>(env: &mut H, args: &[u64]) -> Reply<H> {
    let mut request = DeleteKeyRequest {
        hkey: args[0] as u32,
        ..Default::default()
    };
    status::finish(
        server::request(env, &mut request, &[], &mut [])
            .and_then(|(reply, _)| status::check(reply.header.error)),
    )
}

/// NtFlushKey(key)
pub fn flush<H: Caller>(env: &mut H, args: &[u64]) -> Reply<H> {
    let mut request = FlushKeyRequest {
        hkey: args[0] as u32,
        ..Default::default()
    };
    status::finish(
        server::request(env, &mut request, &[], &mut [])
            .and_then(|(reply, _)| status::check(reply.header.error)),
    )
}

/// NtDeleteValueKey(key, *name)
pub fn delete_value<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[key, name] = args else { unreachable!() };
    let key = key as u32;
    status::finish((|| {
        let name = read_unicode_string(env, name)?;
        if 2 * name.len() > MAX_VALUE_LENGTH {
            return Err(status::OBJECT_NAME_NOT_FOUND.into());
        }
        let mut request = DeleteKeyValueRequest {
            hkey: key,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&bytes(&name)], &mut [])?;
        status::check(reply.header.error)?;
        crate::journal::on_registry_write(env, key);
        Ok(())
    })())
}

/// NtEnumerateKey(key, index, class, *info, length, *result_length)
pub fn enumerate<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[key, index, class, info, length, result_length] = args else {
        unreachable!()
    };
    let [key, index, class, length] = [key, index, class, length].map(|arg| arg as u32);
    // Index -1 queries the key itself.
    if index == u32::MAX {
        return status::done(NO_MORE_ENTRIES);
    }
    status::finish(key_information(
        env,
        key,
        index as i32,
        class as i32,
        info,
        length,
        result_length,
    ))
}

/// NtQueryKey(key, class, *info, length, *result_length)
pub fn query<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[key, class, info, length, result_length] = args else {
        unreachable!()
    };
    let [key, class, length] = [key, class, length].map(|arg| arg as u32);
    status::finish(key_information(
        env,
        key,
        -1,
        class as i32,
        info,
        length,
        result_length,
    ))
}

/// The KEY_*_INFORMATION of subkey `index` of `key`, or of `key` itself
/// for -1, as Wine's `enumerate_key` lays it out.
fn key_information(
    env: &mut impl Host,
    key: u32,
    index: i32,
    class: i32,
    info: u64,
    length: u32,
    result_length: u64,
) -> Result<(), Error> {
    let fixed: u32 = match class {
        KEY_BASIC_INFORMATION => 16,
        KEY_FULL_INFORMATION => 44,
        KEY_NODE_INFORMATION => 24,
        KEY_NAME_INFORMATION => 4,
        KEY_CACHED_INFORMATION => 40,
        _ => return Err(status::INVALID_PARAMETER.into()),
    };
    let mut request = EnumKeyRequest {
        hkey: key,
        index,
        info_class: class,
        ..Default::default()
    };
    let mut data = vec![0u8; length.saturating_sub(fixed) as usize];
    let (reply, size) = server::request(env, &mut request, &[], &mut data)?;
    status::check(reply.header.error)?;
    write_bytes(env, info + u64::from(fixed), &data[..size])?;
    let (low, high) = (reply.modif as u32, (reply.modif >> 32) as u32);
    let size = size as u32;
    let header: Vec<u32> = match class {
        KEY_BASIC_INFORMATION => vec![low, high, 0, reply.namelen],
        KEY_FULL_INFORMATION => vec![
            low,
            high,
            0,
            if size != 0 { fixed } else { u32::MAX },
            size,
            reply.subkeys as u32,
            reply.max_subkey as u32,
            reply.max_class as u32,
            reply.values as u32,
            reply.max_value as u32,
            reply.max_data as u32,
        ],
        KEY_NODE_INFORMATION => {
            let (class_offset, class_length) = if reply.namelen < size {
                (fixed + reply.namelen, size - reply.namelen)
            } else {
                (u32::MAX, 0)
            };
            vec![low, high, 0, class_offset, class_length, reply.namelen]
        }
        KEY_NAME_INFORMATION => vec![reply.namelen],
        _ => vec![
            low,
            high,
            0,
            reply.subkeys as u32,
            reply.max_subkey as u32,
            reply.values as u32,
            reply.max_value as u32,
            reply.max_data as u32,
            reply.namelen,
        ],
    };
    let header: Vec<u8> = header
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    write_bytes(env, info, &header[..header.len().min(length as usize)])?;
    let needed = fixed + reply.total;
    write_u32(env, result_length, needed)?;
    if length < fixed {
        Err(status::BUFFER_TOO_SMALL.into())
    } else if length < needed {
        Err(BUFFER_OVERFLOW.into())
    } else {
        Ok(())
    }
}

/// NtEnumerateValueKey(key, index, class, *info, length, *result_length)
pub fn enumerate_value<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[key, index, class, info, length, result_length] = args else {
        unreachable!()
    };
    let [key, index, class, length] = [key, index, class, length].map(|arg| arg as u32);
    status::finish((|| {
        let fixed: u32 = match class {
            KEY_VALUE_BASIC => 12,
            KEY_VALUE_FULL => 20,
            KEY_VALUE_PARTIAL => 12,
            _ => return Err(status::INVALID_PARAMETER.into()),
        };
        let mut request = EnumKeyValueRequest {
            hkey: key,
            index: index as i32,
            info_class: class as i32,
            ..Default::default()
        };
        let mut data = vec![0u8; length.saturating_sub(fixed) as usize];
        let (reply, size) = server::request(env, &mut request, &[], &mut data)?;
        status::check(reply.header.error)?;
        write_bytes(env, info + u64::from(fixed), &data[..size])?;
        let kind = reply.r#type as u32;
        let data_length = size as u32 - reply.namelen.min(size as u32);
        let header: Vec<u32> = match class {
            KEY_VALUE_BASIC => vec![0, kind, reply.namelen],
            KEY_VALUE_FULL => vec![0, kind, fixed + reply.namelen, data_length, reply.namelen],
            _ => vec![0, kind, data_length],
        };
        let header: Vec<u8> = header
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        write_bytes(env, info, &header[..header.len().min(length as usize)])?;
        let needed = fixed + reply.total;
        write_u32(env, result_length, needed)?;
        if length < needed {
            Err(BUFFER_OVERFLOW.into())
        } else {
            Ok(())
        }
    })())
}

fn bytes(text: &[u16]) -> Vec<u8> {
    text.iter().flat_map(|unit| unit.to_le_bytes()).collect()
}

/// Wine's fixed registry stubs: no output or registry state changes.
pub fn stub_success(_: &mut Env<'_>, _: &[u32]) -> Outcome {
    Outcome::Return(status::SUCCESS)
}

/// NtCreateKeyTransacted is unimplemented in Wine.
pub fn create_transacted(_: &mut Env<'_>, _: &[u32]) -> Outcome {
    Outcome::Return(status::NOT_IMPLEMENTED)
}

/// NtRenameKey(key, *name)
pub fn rename(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        let name = args[1];
        if name == 0 {
            return Err(status::ACCESS_VIOLATION.into());
        }
        let length = crate::object::read_u32(env, name)? & 0xffff;
        let buffer = crate::object::read_u32(env, name + 4)?;
        if buffer == 0 || length == 0 {
            return Err(status::INVALID_PARAMETER.into());
        }
        let name = crate::object::read_bytes(env, buffer, length)?;
        let mut request = crate::protocol::RenameKeyRequest {
            hkey: args[0],
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&name], &mut [])?;
        status::check(reply.header.error)?;
        crate::journal::on_registry_rename(env, args[0]);
        Ok(())
    })())
}

/// NtLoadKey, NtLoadKey2 and NtLoadKeyEx ignore their optional parameters,
/// as Wine does. The server reads the hive through the opened guest file.
pub fn load(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        let file = crate::file::open_registry_file(env, args[1].into())?;
        let mut attributes = Attributes::read(env, args[0])?;
        attributes.attributes |= OBJ_OPENIF | OBJ_CASE_INSENSITIVE;
        let result = (|| {
            let mut request = crate::protocol::LoadRegistryRequest {
                file,
                ..Default::default()
            };
            let (reply, _) = server::request(env, &mut request, &[&attributes.wire()], &mut [])?;
            match reply.header.error {
                status::OBJECT_NAME_EXISTS => Ok(()),
                code => status::check(code),
            }
        })();
        server::close(env, file)?;
        result
    })())
}

/// NtUnloadKey(*attributes)
pub fn unload(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        let address = args[0];
        if address == 0 || crate::object::read_u32(env, address + 8)? == 0 {
            return Err(status::ACCESS_VIOLATION.into());
        }
        if crate::object::read_u32(env, address)? != 24 {
            return Err(status::INVALID_PARAMETER.into());
        }
        let name = read_unicode_string(env, crate::object::read_u32(env, address + 8)?)?;
        let mut request = crate::protocol::UnloadRegistryRequest {
            parent: crate::object::read_u32(env, address + 4)?,
            attributes: crate::object::read_u32(env, address + 12)?,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&bytes(&name)], &mut [])?;
        status::check(reply.header.error)
    })())
}

/// NtSaveKey(key, file)
pub fn save(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        let mut request = crate::protocol::SaveRegistryRequest {
            hkey: args[0],
            file: args[1],
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)
    })())
}

/// NtQueryLicenseValue reads the same Wine registry key as unix/registry.c.
pub fn query_license(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[name, kind, output, length, returned] = args else {
        unreachable!()
    };
    status::finish((|| {
        if name == 0
            || read_u32(env, name + 4)? == 0
            || read_u32(env, name)? & 0xffff == 0
            || returned == 0
        {
            return Err(status::INVALID_PARAMETER.into());
        }
        let name = read_unicode_string(env, name)?;
        let key = match open_for_reading(
            env,
            0,
            r"\Registry\Machine\Software\Wine\LicenseInformation",
        ) {
            Ok(key) => key,
            Err(Error::Status(_)) => return Err(status::OBJECT_NAME_NOT_FOUND.into()),
            Err(error) => return Err(error),
        };
        let result = (|| {
            if name.len() * 2 > MAX_VALUE_LENGTH {
                return Err(status::OBJECT_NAME_NOT_FOUND.into());
            }
            let mut request = GetKeyValueRequest {
                hkey: key,
                ..Default::default()
            };
            let mut data = vec![0; length as usize];
            let (reply, count) = server::request(env, &mut request, &[&bytes(&name)], &mut data)?;
            status::check(reply.header.error)?;
            if kind != 0 {
                write_u32(env, kind, reply.r#type as u32)?;
            }
            write_u32(env, returned, reply.total)?;
            if reply.total > length {
                return Err(status::BUFFER_TOO_SMALL.into());
            }
            if count != 0 {
                write_bytes(env, output, &data[..count])?;
            }
            Ok(())
        })();
        server::close(env, key)?;
        result
    })())
}

/// Snapshot of a registry subtree: relative subkey path (empty string for root)
/// to value name (empty string for the default value) to `(reg_type, raw_bytes)`.
pub type TreeSnapshot = BTreeMap<String, BTreeMap<String, (u32, Vec<u8>)>>;

/// Direct server-side registry access outside a guest machine.
pub struct Client<'a> {
    connection: &'a mut server::Connection,
    progress: &'a mut dyn server::Progress,
    time: server::Time,
}

impl<'a> Client<'a> {
    pub fn new(
        connection: &'a mut server::Connection,
        progress: &'a mut dyn server::Progress,
        time: server::Time,
    ) -> Self {
        Self {
            connection,
            progress,
            time,
        }
    }

    fn call<R: Request>(
        &mut self,
        request: &mut R,
        data: &[&[u8]],
        reply_data: &mut [u8],
    ) -> Result<(R::Reply, usize), Error> {
        self.connection
            .request(self.progress, self.time, request, data, reply_data)
            .map_err(|e| Error::Unsupported(format!("registry server: {e}")))
    }

    fn close(&mut self, handle: u32) -> Result<(), Error> {
        self.connection
            .close(self.progress, self.time, handle)
            .map_err(|e| Error::Unsupported(format!("registry close: {e}")))
    }

    /// `\Registry\User\<sid>` for the prefix's user.
    pub fn user_key(&mut self) -> Result<String, Error> {
        const EFFECTIVE_TOKEN: u32 = 0xffff_fffa;
        const TOKEN_USER: u32 = 1;
        let mut request = GetTokenSidRequest {
            handle: EFFECTIVE_TOKEN,
            which_sid: TOKEN_USER,
            ..Default::default()
        };
        let mut sid = [0u8; 68];
        let (reply, size) = self.call(&mut request, &[], &mut sid)?;
        status::check(reply.header.error)?;
        crate::environment::user_key_from_sid(&sid[..size])
    }

    fn open_key(&mut self, parent: u32, access: u32, name: &str) -> Result<u32, Error> {
        let name = bytes(&name.encode_utf16().collect::<Vec<_>>());
        let mut request = OpenKeyRequest {
            parent,
            access,
            attributes: OBJ_CASE_INSENSITIVE,
            ..Default::default()
        };
        let (reply, _) = self.call(&mut request, &[&name], &mut [])?;
        status::check(reply.header.error)?;
        Ok(reply.hkey)
    }

    fn ensure_key(&mut self, key: &str, leaf_access: u32) -> Result<u32, Error> {
        let elements: Vec<&str> = key
            .split('\\')
            .filter(|element| !element.is_empty())
            .collect();
        if elements.len() < 2 {
            return Err(status::OBJECT_PATH_NOT_FOUND.into());
        }
        let (root, rest) = elements.split_at(2);
        let mut path = vec![format!("\\{}", root.join("\\"))];
        path.extend(rest.iter().map(|element| (*element).to_string()));
        let mut hkey = 0;
        for (index, element) in path.iter().enumerate() {
            let last = index + 1 == path.len();
            let attributes = Attributes {
                security: Vec::new(),
                root: hkey,
                attributes: OBJ_OPENIF | OBJ_CASE_INSENSITIVE,
                name: Some(element.encode_utf16().collect()),
            };
            let mut request = CreateKeyRequest {
                access: if last {
                    leaf_access
                } else {
                    KEY_CREATE_SUB_KEY
                },
                options: 0,
                ..Default::default()
            };
            let created = self.call(&mut request, &[&attributes.wire(), &[]], &mut []);
            if hkey != 0 {
                let _ = self.close(hkey);
            }
            let (reply, _) = created?;
            if !matches!(
                reply.header.error,
                status::SUCCESS | status::OBJECT_NAME_EXISTS
            ) {
                return Err(reply.header.error.into());
            }
            hkey = reply.hkey;
        }
        Ok(hkey)
    }

    /// Whether the registry has `key`.
    pub fn has_key(&mut self, key: &str) -> Result<bool, Error> {
        match self.open_key(0, KEY_READ, key) {
            Ok(hkey) => self.close(hkey).map(|()| true),
            // Performance data has keys that only the system opens.
            Err(Error::Status(PREDEFINED_HANDLE)) => Ok(true),
            Err(Error::Status(status::OBJECT_NAME_NOT_FOUND | status::OBJECT_PATH_NOT_FOUND)) => {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Creates a persistent registry key and any missing parents.
    pub fn create_key(&mut self, key: &str) -> Result<(), Error> {
        let hkey = self.ensure_key(key, KEY_CREATE_SUB_KEY)?;
        self.close(hkey)
    }

    /// Sets a persistent registry value, creating missing keys along the path.
    pub fn set_value(
        &mut self,
        key: &str,
        name: &str,
        kind: i32,
        value: &[u8],
    ) -> Result<(), Error> {
        let hkey = self.ensure_key(key, KEY_SET_VALUE)?;
        let name = bytes(&name.encode_utf16().collect::<Vec<_>>());
        let mut request = SetKeyValueRequest {
            hkey,
            r#type: kind,
            namelen: name.len() as u32,
            ..Default::default()
        };
        let result = self
            .call(&mut request, &[&name, value], &mut [])
            .and_then(|(reply, _)| status::check(reply.header.error));
        let _ = self.close(hkey);
        result
    }

    /// Deletes a value if both the key and value exist. Returns `true` if deleted.
    pub fn delete_value(&mut self, key: &str, name: &str) -> Result<bool, Error> {
        let hkey = match self.open_key(0, KEY_SET_VALUE, key) {
            Ok(hkey) => hkey,
            Err(Error::Status(status::OBJECT_NAME_NOT_FOUND | status::OBJECT_PATH_NOT_FOUND)) => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        let name = bytes(&name.encode_utf16().collect::<Vec<_>>());
        let mut request = DeleteKeyValueRequest {
            hkey,
            ..Default::default()
        };
        let result = self.call(&mut request, &[&name], &mut []);
        let _ = self.close(hkey);
        match result {
            Ok((reply, _)) if reply.header.error == status::SUCCESS => Ok(true),
            Ok((reply, _)) if reply.header.error == status::OBJECT_NAME_NOT_FOUND => Ok(false),
            Ok((reply, _)) => Err(reply.header.error.into()),
            Err(error) => Err(error),
        }
    }

    /// Recursively deletes a key and its subkeys if it exists. Returns `true` if deleted.
    pub fn delete_key_tree(&mut self, key: &str) -> Result<bool, Error> {
        const DELETE: u32 = 0x1_0000;
        let hkey = match self.open_key(0, KEY_READ | DELETE, key) {
            Ok(hkey) => hkey,
            Err(Error::Status(status::OBJECT_NAME_NOT_FOUND | status::OBJECT_PATH_NOT_FOUND)) => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        let subkeys = self.list_subkeys(hkey);
        let subkeys = match subkeys {
            Ok(subkeys) => subkeys,
            Err(error) => {
                let _ = self.close(hkey);
                return Err(error);
            }
        };
        for sub in subkeys {
            let child = format!("{key}\\{sub}");
            if let Err(error) = self.delete_key_tree(&child) {
                let _ = self.close(hkey);
                return Err(error);
            }
        }
        let mut request = DeleteKeyRequest {
            hkey,
            ..Default::default()
        };
        let result = self
            .call(&mut request, &[], &mut [])
            .and_then(|(reply, _)| status::check(reply.header.error));
        let _ = self.close(hkey);
        result.map(|()| true)
    }

    /// Lists direct subkey names under `root_key`, or empty if absent.
    pub fn subkeys(&mut self, root_key: &str) -> Result<Vec<String>, Error> {
        let hkey = match self.open_key(0, KEY_READ, root_key) {
            Ok(hkey) => hkey,
            Err(Error::Status(status::OBJECT_NAME_NOT_FOUND | status::OBJECT_PATH_NOT_FOUND)) => {
                return Ok(Vec::new());
            }
            Err(error) => return Err(error),
        };
        let result = self.list_subkeys(hkey);
        let _ = self.close(hkey);
        result
    }

    /// Returns true if `root_key` or any descendant subkey contains at least
    /// one value, without reading value payloads.
    pub fn has_any_value(&mut self, root_key: &str) -> Result<bool, Error> {
        let hkey = match self.open_key(0, KEY_READ, root_key) {
            Ok(hkey) => hkey,
            Err(Error::Status(status::OBJECT_NAME_NOT_FOUND | status::OBJECT_PATH_NOT_FOUND)) => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        let mut request = EnumKeyRequest {
            hkey,
            index: -1,
            info_class: KEY_FULL_INFORMATION,
            ..Default::default()
        };
        let info = self.call(&mut request, &[], &mut []);
        let (values, subkeys_count) = match info {
            Ok((reply, _)) => match reply.header.error {
                status::SUCCESS | BUFFER_OVERFLOW => (reply.values, reply.subkeys),
                error => {
                    let _ = self.close(hkey);
                    return Err(error.into());
                }
            },
            Err(error) => {
                let _ = self.close(hkey);
                return Err(error);
            }
        };
        if values > 0 {
            let _ = self.close(hkey);
            return Ok(true);
        }
        if subkeys_count <= 0 {
            let _ = self.close(hkey);
            return Ok(false);
        }
        let subkeys = self.list_subkeys(hkey);
        let _ = self.close(hkey);
        for sub in subkeys? {
            let child = format!("{root_key}\\{sub}");
            if self.has_any_value(&child)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Snapshots every key and value beneath `root_key`, or empty if absent.
    pub fn snapshot(&mut self, root_key: &str) -> Result<TreeSnapshot, Error> {
        let mut tree = TreeSnapshot::new();
        self.snapshot_into(root_key, "", &mut tree)?;
        Ok(tree)
    }

    fn snapshot_into(
        &mut self,
        full_key: &str,
        relative: &str,
        tree: &mut TreeSnapshot,
    ) -> Result<(), Error> {
        let hkey = match self.open_key(0, KEY_READ, full_key) {
            Ok(hkey) => hkey,
            Err(Error::Status(status::OBJECT_NAME_NOT_FOUND | status::OBJECT_PATH_NOT_FOUND)) => {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let values = self.list_values(hkey);
        let subkeys = match values {
            Ok(values) => {
                tree.insert(relative.to_owned(), values);
                self.list_subkeys(hkey)
            }
            Err(error) => {
                let _ = self.close(hkey);
                return Err(error);
            }
        };
        let _ = self.close(hkey);
        for sub in subkeys? {
            let child_full = format!("{full_key}\\{sub}");
            let child_rel = if relative.is_empty() {
                sub
            } else {
                format!("{relative}\\{sub}")
            };
            self.snapshot_into(&child_full, &child_rel, tree)?;
        }
        Ok(())
    }

    fn list_subkeys(&mut self, hkey: u32) -> Result<Vec<String>, Error> {
        let mut out = Vec::new();
        for index in 0.. {
            let mut request = EnumKeyRequest {
                hkey,
                index,
                info_class: KEY_BASIC_INFORMATION,
                ..Default::default()
            };
            let mut buf = vec![0u8; MAX_KEY_NAME];
            let (reply, size) = self.call(&mut request, &[], &mut buf)?;
            match reply.header.error {
                NO_MORE_ENTRIES => break,
                error => status::check(error)?,
            }
            let size = size.min(reply.namelen as usize);
            let units: Vec<u16> = buf[..size]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&pair| u16::from_le_bytes(pair))
                .collect();
            out.push(String::from_utf16_lossy(&units));
        }
        Ok(out)
    }

    fn list_values(&mut self, hkey: u32) -> Result<BTreeMap<String, (u32, Vec<u8>)>, Error> {
        let mut out = BTreeMap::new();
        for index in 0.. {
            let mut limit = 4096usize;
            loop {
                let mut request = EnumKeyValueRequest {
                    hkey,
                    index,
                    info_class: KEY_VALUE_FULL as i32,
                    ..Default::default()
                };
                let mut buf = vec![0u8; MAX_KEY_NAME + limit];
                let (reply, size) = self.call(&mut request, &[], &mut buf)?;
                match reply.header.error {
                    NO_MORE_ENTRIES => return Ok(out),
                    BUFFER_OVERFLOW => {
                        let needed = (reply.total as usize).saturating_add(64);
                        if needed > limit && needed <= 16 * 1024 * 1024 {
                            limit = needed;
                            continue;
                        }
                    }
                    error => status::check(error)?,
                }
                let name_len = (reply.namelen as usize).min(size);
                let units: Vec<u16> = buf[..name_len]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&pair| u16::from_le_bytes(pair))
                    .collect();
                let name = String::from_utf16_lossy(&units);
                out.insert(name, (reply.r#type as u32, buf[name_len..size].to_vec()));
                break;
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-SYS-13
    #[test]
    fn cached_values_follow_family_mutations_and_handle_retirement() {
        let mut first = Values::default();
        let mut second = Values::default();
        let value = Value {
            kind: 4,
            total: 4,
            data: 42u32.to_le_bytes().to_vec(),
        };
        for cache in [&mut first, &mut second] {
            cache.insert(12, b"value", &value);
            let short = cache.get(12, b"value", 1).unwrap();
            assert_eq!((short.kind, short.total, short.data), (4, 4, vec![42]));
        }
        invalidate_request(SetKeyValueRequest::NUMBER);
        assert!(first.get(12, b"value", 4).is_none());
        assert!(second.get(12, b"value", 4).is_none());
        first.insert(12, b"value", &value);
        invalidate_request(crate::protocol::CloseHandleRequest::NUMBER);
        assert!(first.get(12, b"value", 4).is_none());
    }

    // spec: WINE-SYS-13
    #[test]
    fn only_complete_bounded_values_are_retained() {
        let mut cache = Values::default();
        let mut value = Value {
            kind: 3,
            total: 4,
            data: vec![42],
        };
        cache.insert(12, b"partial", &value);
        assert!(cache.get(12, b"partial", 4).is_none());
        value.total = 4097;
        value.data.resize(4097, 0);
        cache.insert(12, b"large", &value);
        assert!(cache.get(12, b"large", 4097).is_none());
        value.total = 4;
        value.data.truncate(4);
        for key in 0..257 {
            cache.insert(key, b"value", &value);
            assert!(cache.keys.values().map(HashMap::len).sum::<usize>() <= 256);
        }
    }
}
