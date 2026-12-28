//! `\Device\Nsi`, the network configuration device behind `iphlpapi`
//! (NT-NSI-1, NT-NSI-2), as Wine's `nsiproxy.sys` serves it.
//!
//! Wine loads that driver in a process of its own. A machine holds one
//! process, so the platform is the driver: it registers the device with the
//! server's device manager on the first open, and answers the requests the
//! server queues before the calling thread waits for them.
//!
//! The machine has one Ethernet adapter without a cable, since a session
//! reaches no network, and tells the guest nothing about the host's.

use adv_machine::Env;

use crate::protocol::{
    CreateDeviceManagerRequest, CreateDeviceRequest, GetNextDeviceRequestRequest,
    SetHandleInfoRequest, SetIrpResultRequest,
};
use crate::server;
use crate::status::{self, Error, Status};

const PENDING: Status = 0x103;
const BUFFER_OVERFLOW: Status = 0x8000_0005;
const INVALID_DEVICE_REQUEST: Status = 0xc000_0010;
const CANCELLED: Status = 0xc000_0120;

/// The registered device and its requests that wait for a change.
struct Device {
    manager: u32,
    notifications: Vec<u32>,
}

/// Registers the device before an open of `name`, and returns the name to
/// open. The processes of a session share the server's namespace, and each
/// answers only its own requests, so each has a device of its own.
pub(super) fn attach(env: &mut Env<'_>, name: &[u16]) -> Result<Option<Vec<u16>>, Error> {
    let name = String::from_utf16_lossy(name);
    let named = [
        r"\??\Nsi",
        r"\Device\Nsi",
        r"\GLOBAL??\Nsi",
        r"\DosDevices\Nsi",
    ]
    .iter()
    .any(|device| name.eq_ignore_ascii_case(device));
    if !named {
        return Ok(None);
    }
    let device: Vec<u16> = format!(r"\Device\Nsi-{:x}", env.sys.pid)
        .encode_utf16()
        .collect();
    if env.ext.try_get::<Device>().is_some() {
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
    env.ext.insert(Device {
        manager,
        notifications: Vec::new(),
    });
    Ok(Some(device))
}

/// How the driver ends one request.
enum Answer {
    Complete(Status, u32, Vec<u8>),
    /// A change notification: the machine's configuration is fixed, so it
    /// ends when it is cancelled.
    Pending,
}

/// Answers every request the server has queued for the device.
pub(crate) fn serve(env: &mut Env<'_>) -> Result<(), Error> {
    let Some(manager) = env.ext.try_get::<Device>().map(|device| device.manager) else {
        return Ok(());
    };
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
            6 => match control(param(4), &input[..size], param(8)) {
                Answer::Complete(status, information, data) => (status, information, data),
                Answer::Pending => {
                    env.ext.get_mut::<Device>().notifications.push(reply.next);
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
                let waiting = &mut env.ext.get_mut::<Device>().notifications;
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

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

/// Carries out one `IOCTL_NSIPROXY_WINE_*` request.
fn control(code: u32, input: &[u8], out_size: u32) -> Answer {
    let result = match code {
        0x12_1000 => enumerate(input, out_size),
        0x12_1004 => all_parameters(input, out_size),
        0x12_1008 => parameter(input, out_size),
        0x12_1010 if input.len() >= 28 => return Answer::Pending,
        0x12_1010 => Err(status::INVALID_PARAMETER),
        _ => {
            log::warn!("network configuration request {code:#x} is not supported");
            Err(status::NOT_SUPPORTED)
        }
    };
    match result {
        Ok((status, data)) => Answer::Complete(status, out_size, data),
        Err(status) => Answer::Complete(status, 0, Vec::new()),
    }
}

/// Every row of a table, column by column, each column `count` rows long.
fn enumerate(input: &[u8], out_size: u32) -> Result<(Status, Vec<u8>), Status> {
    if input.len() != 56 {
        return Err(status::INVALID_PARAMETER);
    }
    let sizes = [36, 40, 44, 48].map(|offset| word(input, offset) as usize);
    let count = word(input, 52) as usize;
    let table = Table::find(input, word(input, 32))?;
    table.check(&sizes)?;
    let room = 4 + sizes.iter().sum::<usize>() as u64 * count as u64;
    if room > u64::from(out_size) {
        return Err(status::INVALID_PARAMETER);
    }
    let mut data = vec![0; room as usize];
    let wanted = sizes.iter().any(|&size| size != 0);
    let mut at = 4;
    for (column, &size) in sizes.iter().enumerate() {
        if size != 0 {
            for (index, row) in table.rows.iter().take(count).enumerate() {
                data[at + index * size..][..size].copy_from_slice(&row[column]);
            }
        }
        at += size * count;
    }
    let fits = !wanted || table.rows.len() <= count;
    let total = if fits { table.rows.len() } else { count };
    data[..4].copy_from_slice(&(total as u32).to_le_bytes());
    Ok((
        if fits {
            status::SUCCESS
        } else {
            BUFFER_OVERFLOW
        },
        data,
    ))
}

/// The data columns of the row a key names.
fn all_parameters(input: &[u8], out_size: u32) -> Result<(Status, Vec<u8>), Status> {
    if input.len() < 48 {
        return Err(status::INVALID_PARAMETER);
    }
    let sizes = [32, 36, 40, 44].map(|offset| word(input, offset) as usize);
    let key = input[48..]
        .get(..sizes[0])
        .ok_or(status::INVALID_PARAMETER)?;
    let table = Table::find(input, word(input, 28))?;
    table.check(&sizes)?;
    if sizes[1..].iter().sum::<usize>() > out_size as usize {
        return Err(status::INVALID_PARAMETER);
    }
    let row = table.row(key)?;
    let mut data = Vec::new();
    for (column, &size) in sizes.iter().enumerate().skip(1) {
        data.extend_from_slice(&row[column][..size]);
    }
    Ok((status::SUCCESS, data))
}

/// Part of one data column of the row a key names.
fn parameter(input: &[u8], out_size: u32) -> Result<(Status, Vec<u8>), Status> {
    if input.len() < 44 {
        return Err(status::INVALID_PARAMETER);
    }
    let [key_size, kind, offset] = [32, 36, 40].map(|offset| word(input, offset) as usize);
    let key = input[44..]
        .get(..key_size)
        .ok_or(status::INVALID_PARAMETER)?;
    let table = Table::find(input, word(input, 28))?;
    table.check(&[key_size, 0, 0, 0])?;
    if key_size == 0 || kind > 2 {
        return Err(status::INVALID_PARAMETER);
    }
    let part = offset..offset.saturating_add(out_size as usize);
    if part.end > table.sizes[kind + 1] {
        return Err(status::INVALID_PARAMETER);
    }
    Ok((status::SUCCESS, table.row(key)?[kind + 1][part].to_vec()))
}

/// One interface of the guest machine.
struct Interface {
    index: u32,
    kind: u32,
    alias: &'static str,
    description: &'static str,
    hardware: &'static [u8],
    guid: [u8; 16],
    mtu: u32,
}

const LOOPBACK: Interface = Interface {
    index: 1,
    kind: 24, // IF_TYPE_SOFTWARE_LOOPBACK
    alias: "Loopback Pseudo-Interface 1",
    description: "Software Loopback Interface 1",
    hardware: &[],
    guid: *b"\x01\0\0\0\0\0\0\0\0\0NetDev",
    mtu: u32::MAX,
};

/// The adapter's address is locally administered and the same on every
/// host, so it identifies neither the host nor its player.
const ETHERNET: Interface = Interface {
    index: 2,
    kind: 6, // IF_TYPE_ETHERNET_CSMACD
    alias: "Ethernet",
    description: "Ethernet Adapter",
    hardware: &[0x02, 0x48, 0x49, 0x54, 0x4f, 0x01],
    guid: *b"\x02\0\0\0\0\0\0\0\0\0NetDev",
    mtu: 1500,
};

impl Interface {
    fn luid(&self) -> u64 {
        u64::from(self.index) << 24 | u64::from(self.kind) << 48
    }
}

/// A zeroed structure filled by offset.
struct Record(Vec<u8>);

impl Record {
    fn new(size: usize) -> Record {
        Record(vec![0; size])
    }

    fn put(mut self, offset: usize, bytes: &[u8]) -> Record {
        self.0[offset..offset + bytes.len()].copy_from_slice(bytes);
        self
    }

    fn u32(self, offset: usize, value: u32) -> Record {
        self.put(offset, &value.to_le_bytes())
    }

    fn u64(self, offset: usize, value: u64) -> Record {
        self.put(offset, &value.to_le_bytes())
    }

    /// `IF_COUNTED_STRING`, whose length is in bytes.
    fn string(self, offset: usize, text: &str) -> Record {
        let text: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        self.put(offset, &(text.len() as u16).to_le_bytes())
            .put(offset + 2, &text)
    }

    /// `IF_PHYSICAL_ADDRESS`.
    fn hardware(self, offset: usize, address: &[u8]) -> Record {
        self.put(offset, &(address.len() as u16).to_le_bytes())
            .put(offset + 2, address)
    }
}

/// The key, read-write, dynamic and static columns of one row.
type Row = [Vec<u8>; 4];

struct Table {
    sizes: [usize; 4],
    rows: Vec<Row>,
    missing: Status,
}

impl Table {
    /// The table a request's module identifier and table number select, in
    /// the layouts of Wine's `wine/nsi.h`.
    fn find(module: &[u8], number: u32) -> Result<Table, Status> {
        // NPI_MS_*_MODULEID GUIDs differ in the low byte of their first field.
        let known = word(module, 4) == 1
            && module[9..24]
                == [
                    0x4a, 0x00, 0xeb, 0x1a, 0x9b, 0xd4, 0x11, 0x91, 0x23, 0x00, 0x50, 0x04, 0x77,
                    0x59, 0xbc,
                ];
        let mut table = Table {
            sizes: [0; 4],
            rows: Vec::new(),
            missing: status::OBJECT_NAME_NOT_FOUND,
        };
        let v6 = module[8] == 1;
        match (module[8], number) {
            (0x11, 0) if known => {
                table.sizes = [8, 1092, 216, 600];
                table.rows = vec![interface(&LOOPBACK), interface(&ETHERNET)];
            }
            (0x11, 2) if known => {
                table.sizes = [4, 0, 0, 8];
                table.rows = [&LOOPBACK, &ETHERNET]
                    .map(|interface| {
                        [
                            interface.index.to_le_bytes().to_vec(),
                            Vec::new(),
                            Vec::new(),
                            interface.luid().to_le_bytes().to_vec(),
                        ]
                    })
                    .into();
            }
            (0 | 1, 7) if known => {
                table.sizes = [8, 240, 88, 32];
                table.missing = 0xc000_0225; // STATUS_NOT_FOUND
                table.rows = vec![ip_interface(&LOOPBACK, v6), ip_interface(&ETHERNET, v6)];
            }
            (0 | 1, 10) if known => {
                table.sizes = [if v6 { 24 } else { 16 }, 28, 8, 8];
                table.rows = vec![loopback_address(v6)];
            }
            (0 | 1, 11) if known => {
                // Nothing resolves neighbors for the guest.
                table.sizes = [if v6 { 32 } else { 24 }, 32, 16, 0];
            }
            (0 | 1, 16) if known => {
                table.sizes = if v6 { [72, 32, 32, 8] } else { [48, 32, 20, 8] };
                table.rows = loopback_routes(v6);
            }
            _ => {
                log::warn!(
                    "network configuration table {:#x}:{number} is not supported",
                    module[8]
                );
                return Err(status::NOT_SUPPORTED);
            }
        }
        Ok(table)
    }

    /// Whether the caller's columns are absent or the table's.
    fn check(&self, sizes: &[usize; 4]) -> Result<(), Status> {
        let fits = sizes
            .iter()
            .zip(self.sizes)
            .all(|(&size, own)| size == 0 || size == own);
        if fits {
            Ok(())
        } else {
            Err(status::INVALID_PARAMETER)
        }
    }

    fn row(&self, key: &[u8]) -> Result<&Row, Status> {
        self.rows
            .iter()
            .find(|row| row[0] == key)
            .ok_or(self.missing)
    }
}

/// `nsi_ndis_ifinfo_*`.
fn interface(interface: &Interface) -> Row {
    let loopback = interface.kind == LOOPBACK.kind;
    let state = if loopback { 1 } else { 2 };
    let speed = 1_000_000_000;
    [
        interface.luid().to_le_bytes().to_vec(),
        Record::new(1092)
            .u32(16, 1) // MIB_IF_ADMIN_STATUS_UP
            .string(20, interface.alias)
            .hardware(536, interface.hardware)
            .0,
        Record::new(216)
            .u32(0, state) // IfOperStatusUp, IfOperStatusDown
            .u32(4, u32::from(!loopback) << 1)
            .u32(8, state) // MediaConnectStateConnected, MediaConnectStateDisconnected
            .u32(16, interface.mtu)
            .u64(24, speed)
            .u64(32, speed)
            .0,
        Record::new(600)
            .u32(0, interface.index)
            .string(4, interface.description)
            .u32(520, interface.kind)
            .u32(524, if loopback { 1 } else { 2 }) // NET_IF_ACCESS_LOOPBACK, _BROADCAST
            .u32(532, 1) // NET_IF_CONNECTION_DEDICATED
            .put(536, &interface.guid)
            .put(552, &u16::from(!loopback).to_le_bytes())
            .hardware(554, interface.hardware)
            .u32(588, u32::from(!loopback))
            .0,
    ]
}

/// `nsi_ip_interface_*`, with the values Wine reports for an interface.
fn ip_interface(interface: &Interface, v6: bool) -> Row {
    let loopback = interface.kind == LOOPBACK.kind;
    let attempts = match (loopback, v6) {
        (true, _) => 0,
        (false, true) => 1,
        (false, false) => 3,
    };
    [
        interface.luid().to_le_bytes().to_vec(),
        Record::new(240)
            .u32(36, 1000)
            .u32(40, 600_000)
            .u32(44, attempts)
            .u32(48, if v6 { 2 } else { 1 }) // LinkLocalAlwaysOn, LinkLocalDelayed
            .u32(52, if v6 { 0 } else { 6500 })
            .u32(120, interface.mtu)
            .u32(124, 64)
            .0,
        Record::new(88)
            .u32(0, interface.index)
            .u32(16, loopback.into())
            .0,
        vec![0; 32],
    ]
}

/// The loopback address's octets and prefix length.
fn localhost(v6: bool) -> (Vec<u8>, u32) {
    if v6 {
        (std::net::Ipv6Addr::LOCALHOST.octets().to_vec(), 128)
    } else {
        (vec![127, 0, 0, 1], 8)
    }
}

/// `nsi_ip_unicast_*`.
fn loopback_address(v6: bool) -> Row {
    let (address, prefix) = localhost(v6);
    [
        Record::new(if v6 { 24 } else { 16 })
            .u64(0, LOOPBACK.luid())
            .put(8, &address)
            .0,
        Record::new(28)
            .u32(0, 60000)
            .u32(4, 60000)
            .u32(8, 1) // IpPrefixOriginManual
            .u32(12, 1) // IpSuffixOriginManual
            .u32(16, prefix)
            .0,
        Record::new(8).u32(4, 4).0, // IpDadStatePreferred
        vec![0; 8],
    ]
}

/// `nsi_ip_forward_*`.
fn loopback_routes(v6: bool) -> Vec<Row> {
    let (size, bits, luid) = if v6 { (72, 20, 40) } else { (48, 8, 24) };
    let (address, _) = localhost(v6);
    let route = |prefix: &[u8], length: u8| {
        [
            Record::new(size)
                .put(4, prefix)
                .put(bits, &[length])
                .u64(luid, LOOPBACK.luid())
                .u64(luid + 8, LOOPBACK.luid())
                .0,
            Record::new(32)
                .u32(4, u32::MAX)
                .u32(8, u32::MAX)
                .u32(12, 256)
                .u32(16, 2) // MIB_IPPROTO_LOCAL
                .put(20, &[1, 1, 0, 1])
                .0,
            vec![0; if v6 { 32 } else { 20 }],
            Record::new(8).u32(4, LOOPBACK.index).0,
        ]
    };
    if v6 {
        vec![route(&address, 128)]
    } else {
        vec![route(&[127, 0, 0, 0], 8), route(&address, 32)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(low: u8) -> Vec<u8> {
        let mut bytes = vec![0; 24];
        bytes[..2].copy_from_slice(&24u16.to_le_bytes());
        bytes[4] = 1;
        bytes[8..].copy_from_slice(&[
            low, 0x4a, 0x00, 0xeb, 0x1a, 0x9b, 0xd4, 0x11, 0x91, 0x23, 0x00, 0x50, 0x04, 0x77,
            0x59, 0xbc,
        ]);
        bytes
    }

    fn enumerate_request(sizes: [u32; 4], count: u32) -> Vec<u8> {
        let mut input = module(0x11);
        input.extend([1u32, 0, 0].map(u32::to_le_bytes).concat());
        input.extend(sizes.map(u32::to_le_bytes).concat());
        input.extend(count.to_le_bytes());
        input
    }

    // spec: NT-NSI-1
    #[test]
    fn every_table_fills_the_columns_it_declares() {
        for (low, number) in [
            (0x11, 0),
            (0x11, 2),
            (0, 7),
            (1, 7),
            (0, 10),
            (1, 10),
            (0, 11),
            (1, 11),
            (0, 16),
            (1, 16),
        ] {
            let table = Table::find(&module(low), number).ok().unwrap();
            for row in &table.rows {
                let sizes = [0, 1, 2, 3].map(|column: usize| row[column].len());
                assert_eq!(sizes, table.sizes, "{low:#x}:{number}");
                assert!(std::ptr::eq(table.row(&row[0]).unwrap(), row));
            }
        }
        for (low, number) in [(3, 3), (0, 6), (0x11, 1)] {
            assert_eq!(
                Table::find(&module(low), number).err(),
                Some(status::NOT_SUPPORTED)
            );
        }
    }

    // spec: NT-NSI-1
    #[test]
    fn every_view_of_an_interface_has_its_index() {
        for (low, number, column, offset) in
            [(0x11, 0, 3, 0), (0x11, 2, 0, 0), (0, 7, 2, 0), (1, 7, 2, 0)]
        {
            let table = Table::find(&module(low), number).ok().unwrap();
            let indexes: Vec<u32> = (table.rows.iter())
                .map(|row| word(&row[column], offset))
                .collect();
            assert_eq!(indexes, [LOOPBACK.index, ETHERNET.index]);
        }
    }

    // spec: NT-NSI-2
    #[test]
    fn only_loopback_is_connected_and_the_adapter_address_is_local() {
        let interfaces = Table::find(&module(0x11), 0).ok().unwrap();
        let [loopback, ethernet] = interfaces.rows.as_slice() else {
            panic!("the machine has two interfaces");
        };
        let state = |row: &Row| (word(&row[2], 0), word(&row[2], 8));
        assert_eq!((state(loopback), state(ethernet)), ((1, 1), (2, 2)));
        assert_eq!(ethernet[3][554..556], [6, 0]);
        // Locally administered and unicast.
        assert_eq!(ethernet[3][556] & 3, 2);
        assert_eq!(ethernet[3][556..562], ethernet[1][538..544]);
        // No address or route belongs to the adapter.
        for (low, number, luid) in [(0, 10, 0), (1, 10, 0), (0, 16, 24), (1, 16, 40)] {
            let table = Table::find(&module(low), number).ok().unwrap();
            assert!(!table.rows.is_empty());
            for row in &table.rows {
                assert_eq!(row[0][luid..luid + 8], LOOPBACK.luid().to_le_bytes());
            }
        }
    }

    // spec: NT-NSI-1
    #[test]
    fn enumeration_reports_short_buffers_and_bare_counts() {
        let (status, data) = enumerate(&enumerate_request([0; 4], 0), 4).unwrap();
        assert_eq!((status, word(&data, 0)), (status::SUCCESS, 2));
        let (status, data) = enumerate(&enumerate_request([8, 0, 0, 0], 1), 12).unwrap();
        assert_eq!((status, word(&data, 0)), (BUFFER_OVERFLOW, 1));
        let (status, data) = enumerate(&enumerate_request([8, 0, 0, 600], 3), 1828).unwrap();
        assert_eq!((status, word(&data, 0)), (status::SUCCESS, 2));
        assert_eq!(data[12..20], ETHERNET.luid().to_le_bytes());
        assert_eq!(word(&data, 4 + 3 * 8 + 600), ETHERNET.index);
        // A caller's column must have the table's size, and its room.
        for (sizes, room) in [([8, 0, 0, 4], 4096), ([8, 0, 0, 600], 1827)] {
            assert_eq!(
                enumerate(&enumerate_request(sizes, 3), room),
                Err(status::INVALID_PARAMETER)
            );
        }
    }
}
