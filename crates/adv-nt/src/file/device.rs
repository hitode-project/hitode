//! Process-local Wine devices. The server owns handles, file lifetimes and
//! pending I/O. Each driver has a manager so its requests stay identifiable
//! even after the caller duplicates or closes a file handle.

use super::nsi;

use crate::host::Caller;
use crate::protocol::{
    CreateDeviceManagerRequest, CreateDeviceRequest, GetNextDeviceRequestRequest,
    SetHandleInfoRequest, SetIrpResultRequest,
};
use crate::server;
use crate::status::{self, Error, Status};

const PENDING: Status = 0x103;
pub(super) const BUFFER_OVERFLOW: Status = 0x8000_0005;
const INVALID_DEVICE_REQUEST: Status = 0xc000_0010;
const CANCELLED: Status = 0xc000_0120;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Driver {
    Nsi,
    Mouse,
    Keyboard,
}

impl Driver {
    fn lookup(name: &str) -> Option<Self> {
        let name = name.to_ascii_lowercase();
        let path = [r"\??\", r"\global??\", r"\dosdevices\", r"\device\"]
            .into_iter()
            .find_map(|prefix| name.strip_prefix(prefix))?;
        if path == "nsi" {
            return Some(Self::Nsi);
        }
        // Winebus exposes each built-in device under both its input class
        // and the HID class. The instance ID is assigned by Plug and Play.
        let mut parts = path.split('#');
        let (Some("hid"), Some(id), Some(instance), Some(class), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return None;
        };
        if instance.is_empty() || instance.contains('\\') {
            return None;
        }
        const HID: &str = "{4d1e55b2-f16f-11cf-88cb-001111000030}";
        match (id, class) {
            ("vid_845e&pid_0001", HID | "{378de44c-56ef-11d1-bc8c-00a0c91405dd}") => {
                Some(Self::Mouse)
            }
            ("vid_845e&pid_0002", HID | "{884b96c3-56ef-11d1-bc8c-00a0c91405dd}") => {
                Some(Self::Keyboard)
            }
            _ => None,
        }
    }

    fn control(self, code: u32, input: &[u8], size: u32) -> Answer {
        // IOCTL_HID_GET_WINE_RAWINPUT_HANDLE returns the same ULONG as
        // server/queue.c puts in the corresponding WM_INPUT header.
        let handle: u32 = match self {
            Self::Nsi => return nsi::control(code, input, size),
            Self::Mouse => 1,
            Self::Keyboard => 2,
        };
        match code {
            0x0b_04b0 if size < 4 => Answer::Complete(BUFFER_OVERFLOW, 0, Vec::new()),
            0x0b_04b0 => Answer::Complete(status::SUCCESS, 4, handle.to_le_bytes().to_vec()),
            _ => Answer::Complete(INVALID_DEVICE_REQUEST, 0, Vec::new()),
        }
    }
}

#[derive(Default)]
struct Devices {
    managers: Vec<(Driver, u32)>,
    notifications: Vec<u32>,
}

pub(super) fn attach(env: &mut impl Caller, name: &[u16]) -> Result<Option<Vec<u16>>, Error> {
    let Some(driver) = Driver::lookup(&String::from_utf16_lossy(name)) else {
        return Ok(None);
    };
    let kind = match driver {
        Driver::Nsi => "Nsi",
        Driver::Mouse => "Mouse",
        Driver::Keyboard => "Keyboard",
    };
    let device: Vec<u16> = format!(r"\Device\{kind}-{:x}", env.services().pid)
        .encode_utf16()
        .collect();
    if env
        .ext_mut()
        .get_or_default::<Devices>()
        .managers
        .iter()
        .any(|&(d, _)| d == driver)
    {
        return Ok(Some(device));
    }
    let mut request = CreateDeviceManagerRequest {
        access: 0x10_0000, // SYNCHRONIZE
        ..Default::default()
    };
    let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
    status::check(reply.header.error)?;
    let manager = reply.handle;
    let bytes: Vec<u8> = device.iter().copied().flat_map(u16::to_le_bytes).collect();
    let mut request = CreateDeviceRequest {
        user_ptr: 1,
        manager,
        ..Default::default()
    };
    let (reply, _) = server::request(env, &mut request, &[&bytes], &mut [])?;
    status::check(reply.header.error)?;
    // The handle is the platform's, but guests close handles by number.
    let mut request = SetHandleInfoRequest {
        handle: manager,
        flags: 2, // HANDLE_FLAG_PROTECT_FROM_CLOSE
        mask: 2,
        ..Default::default()
    };
    let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
    status::check(reply.header.error)?;
    env.ext_mut()
        .get_mut::<Devices>()
        .managers
        .push((driver, manager));
    Ok(Some(device))
}

pub(super) enum Answer {
    Complete(Status, u32, Vec<u8>),
    Pending,
}

pub(crate) fn serve(env: &mut impl Caller) -> Result<(), Error> {
    let Some(devices) = env.ext().try_get::<Devices>() else {
        return Ok(());
    };
    for index in 0..devices.managers.len() {
        let (driver, manager) = env.ext().get::<Devices>().managers[index];
        serve_manager(env, driver, manager)?;
    }
    Ok(())
}

fn serve_manager(env: &mut impl Caller, driver: Driver, manager: u32) -> Result<(), Error> {
    let mut answer = GetNextDeviceRequestRequest::default();
    let mut output = Vec::new();
    let mut input = vec![0; 256];
    loop {
        let mut request = GetNextDeviceRequestRequest { manager, ..answer };
        let (reply, size) = server::request(env, &mut request, &[&output], &mut input)?;
        answer = Default::default();
        output.clear();
        match reply.header.error {
            PENDING => return Ok(()),
            BUFFER_OVERFLOW => {
                input.resize(reply.in_size as usize, 0);
                continue;
            }
            error => status::check(error)?,
        }
        let param = |offset| word(&reply.params, offset);
        let (status, information, data) = match param(0) {
            1 | 2 => (status::SUCCESS, 0, Vec::new()), // IRP_CALL_CREATE, IRP_CALL_CLOSE
            6 => match driver.control(param(4), &input[..size], param(8)) {
                Answer::Complete(status, information, data) => (status, information, data),
                Answer::Pending => {
                    env.ext_mut()
                        .get_mut::<Devices>()
                        .notifications
                        .push(reply.next);
                    answer.status = PENDING;
                    answer.user_ptr = reply.next.into();
                    answer.pending = 1;
                    continue;
                }
            },
            8 => continue, // IRP_CALL_FREE
            9 => {
                // IRP_CALL_CANCEL
                let irp = param(8);
                let waiting = &mut env.ext_mut().get_mut::<Devices>().notifications;
                if let Some(index) = waiting.iter().position(|&handle| handle == irp) {
                    waiting.swap_remove(index);
                    let mut request = SetIrpResultRequest {
                        handle: irp,
                        status: CANCELLED,
                        ..Default::default()
                    };
                    let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
                    status::check(reply.header.error)?;
                }
                continue;
            }
            _ => (INVALID_DEVICE_REQUEST, 0, Vec::new()),
        };
        answer.prev = reply.next;
        answer.status = status;
        answer.iosb_status = status;
        answer.result = information;
        output = data;
    }
}

pub(super) fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}
