//! A 64-bit caller's memory under addresses a Win32 handler can hold.
//!
//! A [`Window`] stands for an array of the caller's. A handler that reads or
//! writes one through its [`Lens`] reaches the caller's own bytes then and there,
//! in the layout Win32 gives them: it meets the permissions they really have, two
//! arguments that share memory share it here too, and guest code it calls finds
//! what was written so far. Nothing is copied ahead, so nothing is read that the
//! handler does not read.
use super::bridge::LONGEST_NAME;
use super::bridge::shape::{self, Field};
use super::realm::{MIRROR, MirrorOp, POOL, POOL_END, Realm};
use super::{Interface, handle, wide_handle};
use adv_abi::guest::{GuestPtr64, Handle64};
use adv_cpu::amd64::{Access, GuestAddressSpace};
use adv_cpu::backend::{
    ArchitecturalState, CounterStorage, FilePage, FpuEnvironment, FpuEnvironmentError, Guest,
    HostAccess, MemFault, PageLockError, Pinned, Prot, ReadOnlyFileView, Reg, SharedRegion,
    StateError,
};
use smallvec::SmallVec;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

/// Addresses no Win32 process of the machine's maps, where windows open.
pub(super) const WINDOWS: u32 = 0x8000_0000;
const WINDOWS_END: u32 = 0xb000_0000;
/// An address that leads nowhere, and that no offset leads on from: an array
/// there is out of reach however far in it is read.
pub(super) const NOWHERE: u32 = u32::MAX;

/// What part of [`WINDOWS`] is in use, by where each window starts.
#[derive(Default)]
pub(super) struct Addresses {
    live: BTreeMap<u32, u32>,
    next: u32,
}

impl Addresses {
    /// `length` free addresses whose alignment up to a page is `like`'s.
    fn take(&mut self, length: u32, like: u64) -> Option<u32> {
        const GRANULE: u32 = 0x1000;
        let skew = like as u32 % GRANULE;
        // What follows an array is no other array.
        let room = length.checked_add(skew + GRANULE)?;
        let mut from = self.next.max(WINDOWS);
        for _ in 0..2 {
            let mut at = from.next_multiple_of(GRANULE);
            while at < WINDOWS_END && room <= WINDOWS_END - at {
                match self.live.range(..at + room).next_back() {
                    Some((_, &end)) if end > at => at = end.next_multiple_of(GRANULE),
                    _ => {
                        self.next = at + room;
                        self.live.insert(at + skew, at + room);
                        return Some(at + skew);
                    }
                }
            }
            from = WINDOWS;
        }
        None
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.live.is_empty()
    }
}

/// How the bytes of a window lie in the caller's memory.
#[derive(Clone, Copy)]
pub(super) enum Layout {
    Bytes,
    Records {
        fields: &'static [Field],
        /// The size of a record in either layout.
        sizes: (u32, u32),
        /// Records that start with their own size, which is translated.
        sized: bool,
    },
    /// Memory of the bridge's own, which the caller never sees.
    Owned(usize),
}

impl Layout {
    pub fn records(fields: &'static [Field], sized: bool) -> Self {
        Self::Records {
            fields,
            sizes: shape::sizes(fields),
            sized,
        }
    }
}

#[derive(Clone, Copy)]
struct Window {
    narrow: u32,
    length: u32,
    wide: u64,
    layout: Layout,
}

/// The windows of one call, which close when it ends in whatever way.
pub(super) struct Windows {
    addresses: Rc<RefCell<Addresses>>,
    open: RefCell<SmallVec<[Window; 4]>>,
    owned: RefCell<Vec<Vec<u8>>>,
}

impl Windows {
    pub fn new(addresses: Rc<RefCell<Addresses>>) -> Self {
        Self {
            addresses,
            open: RefCell::default(),
            owned: RefCell::default(),
        }
    }

    /// The address of `length` Win32 bytes that stand for the caller's at
    /// `wide`. An array longer than any window is [`NOWHERE`] as a whole.
    pub fn open(&self, wide: u64, length: u64, layout: Layout) -> u32 {
        self.place(wide, length, layout).unwrap_or(NOWHERE)
    }

    /// The same, or `None` where there is no room.
    fn place(&self, wide: u64, length: u64, layout: Layout) -> Option<u32> {
        // An empty array is a place all the same.
        let length = u32::try_from(length.max(1)).ok()?;
        let narrow = self.addresses.borrow_mut().take(length, wide)?;
        self.open.borrow_mut().push(Window {
            narrow,
            length,
            wide,
            layout,
        });
        Some(narrow)
    }

    /// The address of `bytes`, which last as long as the call.
    pub fn keep(&self, bytes: Vec<u8>) -> Option<u32> {
        let length = bytes.len() as u64;
        let index = self.owned.borrow().len();
        self.owned.borrow_mut().push(bytes);
        self.place(0, length, Layout::Owned(index))
    }

    /// The window of the name at `wide`, whose end only its reader knows.
    fn name(&self, wide: u64) -> u32 {
        let known = self
            .open
            .borrow()
            .iter()
            .find(|window| window.wide == wide && window.length == LONGEST_NAME as u32)
            .map(|window| window.narrow);
        known.unwrap_or_else(|| self.open(wide, LONGEST_NAME as u64, Layout::Bytes))
    }

    fn find(&self, address: u32) -> Option<Window> {
        let open = self.open.borrow();
        let window = open.iter().find(|window| {
            address
                .checked_sub(window.narrow)
                .is_some_and(|offset| offset < window.length)
        });
        window.copied()
    }

    /// The caller's address a handler hands back.
    fn wide(&self, address: u32) -> Option<u64> {
        let window = self.find(address)?;
        let offset = u64::from(address - window.narrow);
        matches!(window.layout, Layout::Bytes).then(|| window.wide.wrapping_add(offset))
    }
}

impl Drop for Windows {
    fn drop(&mut self) {
        let mut addresses = self.addresses.borrow_mut();
        for window in self.open.get_mut() {
            addresses.live.remove(&window.narrow);
        }
    }
}

/// Part of the caller's memory that part of a window covers.
struct Span {
    /// Bytes into the access, and how many.
    offset: usize,
    length: usize,
    /// Where the field starts or, of one that is the same in both layouts, the
    /// part.
    wide: u64,
    field: Field,
    /// Bytes of the field before the part.
    skipped: usize,
    /// Whether it lies in the size its record starts with, and that record.
    size: bool,
    record: u64,
}

/// The guest as a handler sees it whose caller is a 64-bit process.
pub(super) struct Lens<'a> {
    pub inner: &'a mut dyn Guest,
    /// Borrowed for each access alone, as window composition reads it too.
    pub space: &'a RefCell<GuestAddressSpace>,
    pub windows: &'a Windows,
    pub realm: &'a Realm,
}

type Reached<T> = Result<T, ()>;

impl Lens<'_> {
    /// Where an address leads: `None` to the machine's own memory.
    fn window(&self, address: u32) -> Option<Reached<Window>> {
        if address < WINDOWS {
            return None;
        }
        if let Some(window) = self.windows.find(address) {
            return Some(Ok(window));
        }
        let pixels = self.realm.pixels.borrow().find(address);
        match pixels {
            Some((wide, length)) => Some(Ok(Window {
                narrow: address,
                length,
                wide,
                layout: Layout::Bytes,
            })),
            None if !(POOL..POOL_END).contains(&address) => Some(Err(())),
            None => None,
        }
    }

    /// The caller's bytes that make up `length` of a window's from `address`.
    fn spans(&self, window: &Window, address: u32, length: usize) -> Reached<SmallVec<[Span; 4]>> {
        let start = address - window.narrow;
        if length > (window.length - start) as usize {
            return Err(());
        }
        let mut spans = SmallVec::new();
        let Layout::Records {
            fields,
            sizes: (narrow, wide),
            sized,
        } = window.layout
        else {
            unreachable!("only records have spans")
        };
        let (start, end) = (start as usize, start as usize + length);
        let mut element = start / narrow as usize;
        while element * (narrow as usize) < end {
            let origin = element * narrow as usize;
            let record = window
                .wide
                .checked_add(element as u64 * u64::from(wide))
                .ok_or(())?;
            for (field, from, to) in shape::places(fields) {
                let bytes = field.sizes().0 as usize;
                // The size a record starts with is translated by itself.
                let parts = match sized && from == 0 {
                    true => [(0, 4, true), (4, bytes, false)],
                    false => [(0, bytes, false), (bytes, bytes, false)],
                };
                for (first, last, size) in parts {
                    let begin = (origin + from + first).max(start);
                    let until = (origin + from + last).min(end);
                    if begin >= until {
                        continue;
                    }
                    let skipped = begin - origin - from;
                    let within = match (field, size) {
                        (Field::Same(_), false) => to + skipped,
                        _ => to,
                    };
                    spans.push(Span {
                        offset: begin - start,
                        length: until - begin,
                        wide: record.checked_add(within as u64).ok_or(())?,
                        field,
                        skipped,
                        size,
                        record,
                    });
                }
            }
            element += 1;
        }
        Ok(spans)
    }

    /// The Win32 form of the field a span is part of.
    fn narrowed(&self, window: &Window, span: &Span) -> Reached<[u8; 8]> {
        let mut value = [0; 8];
        if span.size {
            let Layout::Records { sizes, .. } = window.layout else {
                unreachable!()
            };
            let claimed = self.dword(span.wide)?;
            // No handler accepts a record of no size.
            let size = if claimed == sizes.1 { sizes.0 } else { 0 };
            value[..4].copy_from_slice(&size.to_le_bytes());
            return Ok(value);
        }
        if span.field == Field::Stored {
            // Neither value is one the front stores, so its answer shows.
            let size: u32 = if self.dword(span.wide)? >= 8 { 5 } else { 3 };
            value[..4].copy_from_slice(&size.to_le_bytes());
            return Ok(value);
        }
        let mut bytes = [0; 8];
        self.space
            .borrow()
            .read(span.wide, &mut bytes)
            .map_err(drop)?;
        let wide = u64::from_le_bytes(bytes);
        let narrow = match span.field {
            Field::Same(_) | Field::Stored => unreachable!(),
            Field::Quad => return Ok(bytes),
            Field::Pointer => self.realm.narrow(wide),
            Field::Pixels => self.pixels(span.record, wide)?,
            Field::Union => wide as u32,
            Field::Interface => Interface::from(GuestPtr64::new(wide)).0,
            // What the caller left in an output it has yet to receive.
            Field::Foreign => u32::try_from(wide).unwrap_or(u32::MAX),
            Field::Handle => handle(Handle64(wide)),
            Field::Size => shape::size(wide),
            Field::Name if wide == 0 => 0,
            Field::Name => self.windows.name(wide),
        };
        value[..4].copy_from_slice(&narrow.to_le_bytes());
        Ok(value)
    }

    fn dword(&self, wide: u64) -> Reached<u32> {
        let mut bytes = [0; 4];
        self.space.borrow().read(wide, &mut bytes).map_err(drop)?;
        Ok(u32::from_le_bytes(bytes))
    }

    /// The address a surface keeps for the pixels a description names, which
    /// outlasts the call.
    fn pixels(&self, record: u64, wide: u64) -> Reached<u32> {
        const HEIGHT: u32 = 0x2;
        const PITCH: u32 = 0x8;
        const NAMES_PIXELS: u32 = 0x800;
        let flags = self.dword(record + 4)?;
        if wide == 0 || flags & NAMES_PIXELS == 0 {
            return Ok(self.realm.narrow(wide));
        }
        // A field without its flag holds anything, and stays as the surface has it.
        let (mut height, mut pitch) = self.realm.described.get();
        if flags & HEIGHT != 0 {
            height = self.dword(record + 8)?;
        }
        if flags & PITCH != 0 {
            pitch = self.dword(record + 16)?;
        }
        let bytes = u64::from(height) * u64::from(pitch);
        Ok(self.realm.pixels.borrow_mut().keep(wide, bytes))
    }

    /// The caller's form of a whole Win32 field.
    fn widened(&self, window: &Window, span: &Span, narrow: &[u8]) -> SmallVec<[u8; 8]> {
        let value = shape::dword(narrow);
        if span.size {
            let Layout::Records { sizes, .. } = window.layout else {
                unreachable!()
            };
            let size = if value == sizes.0 { sizes.1 } else { value };
            return SmallVec::from_slice(&size.to_le_bytes());
        }
        let wide = match span.field {
            Field::Same(_) | Field::Quad => return SmallVec::from_slice(narrow),
            Field::Stored => {
                let length: u32 = if value == 4 { 8 } else { value };
                return SmallVec::from_slice(&length.to_le_bytes());
            }
            Field::Handle => wide_handle(value).0,
            Field::Foreign => self
                .realm
                .proxies
                .borrow()
                .real(value)
                .unwrap_or(value.into()),
            Field::Pointer | Field::Pixels => match self.windows.wide(value) {
                Some(wide) => wide,
                None => self.realm.wide(value),
            },
            Field::Union | Field::Interface | Field::Size | Field::Name => value.into(),
        };
        SmallVec::from_slice(&wide.to_le_bytes())
    }

    fn read_window(&self, window: &Window, address: u32, out: &mut [u8]) -> Reached<()> {
        match window.layout {
            Layout::Bytes => {
                let at = self.bytes(window, address, out.len())?;
                self.space.borrow().read(at, out).map_err(drop)
            }
            Layout::Owned(index) => {
                let owned = self.windows.owned.borrow();
                let start = (address - window.narrow) as usize;
                let bytes = owned[index].get(start..start + out.len()).ok_or(())?;
                out.copy_from_slice(bytes);
                Ok(())
            }
            Layout::Records { .. } => {
                for span in self.spans(window, address, out.len())? {
                    let out = &mut out[span.offset..][..span.length];
                    if let (Field::Same(_), false) = (span.field, span.size) {
                        self.space.borrow().read(span.wide, out).map_err(drop)?;
                        continue;
                    }
                    let value = self.narrowed(window, &span)?;
                    out.copy_from_slice(&value[span.skipped..][..span.length]);
                }
                Ok(())
            }
        }
    }

    /// The caller's address of `length` bytes of a window that agree.
    fn bytes(&self, window: &Window, address: u32, length: usize) -> Reached<u64> {
        let start = address - window.narrow;
        if length > (window.length - start) as usize {
            return Err(());
        }
        window.wide.checked_add(start.into()).ok_or(())
    }

    /// Write every byte or none.
    fn write_window(&mut self, window: &Window, address: u32, data: &[u8]) -> Reached<()> {
        match window.layout {
            Layout::Bytes => {
                let at = self.bytes(window, address, data.len())?;
                let checked = self.space.borrow().check(at, data.len(), Access::Write);
                checked.map_err(drop)?;
                self.space.borrow_mut().write(at, data).map_err(drop)
            }
            Layout::Owned(index) => {
                let mut owned = self.windows.owned.borrow_mut();
                let start = (address - window.narrow) as usize;
                let bytes = owned[index].get_mut(start..start + data.len()).ok_or(())?;
                bytes.copy_from_slice(data);
                Ok(())
            }
            Layout::Records { .. } => {
                let mut writes = SmallVec::<[(u64, SmallVec<[u8; 8]>); 4]>::new();
                for span in self.spans(window, address, data.len())? {
                    let data = &data[span.offset..][..span.length];
                    if let (Field::Same(_), false) = (span.field, span.size) {
                        writes.push((span.wide, SmallVec::from_slice(data)));
                        continue;
                    }
                    let whole = if span.size { 4 } else { span.field.sizes().0 } as usize;
                    let mut value = [0; 8];
                    if span.length != whole {
                        value = self.narrowed(window, &span)?;
                    }
                    value[span.skipped..][..span.length].copy_from_slice(data);
                    writes.push((span.wide, self.widened(window, &span, &value[..whole])));
                }
                for (at, bytes) in &writes {
                    let checked = self.space.borrow().check(*at, bytes.len(), Access::Write);
                    checked.map_err(drop)?;
                }
                for (at, bytes) in &writes {
                    self.space.borrow_mut().write(*at, bytes).map_err(drop)?;
                }
                Ok(())
            }
        }
    }

    fn reaches(&self, window: &Window, address: u32, length: usize, access: Access) -> bool {
        let check = |at, length| self.space.borrow().check(at, length, access).is_ok();
        match window.layout {
            Layout::Bytes => self
                .bytes(window, address, length)
                .is_ok_and(|at| check(at, length)),
            Layout::Owned(_) => {
                access != Access::Execute && self.bytes(window, address, length).is_ok()
            }
            Layout::Records { .. } => self.spans(window, address, length).is_ok_and(|spans| {
                spans.iter().all(|span| match (span.field, span.size) {
                    (Field::Same(_), false) => check(span.wide, span.length),
                    (_, true) | (Field::Stored, _) => check(span.wide, 4),
                    _ => check(span.wide, 8),
                })
            }),
        }
    }

    /// Split an access where storage the caller has [mapped](Realm::lend)
    /// starts and ends.
    fn pieces(&self, address: u32, length: usize) -> Pieces {
        let lent = self.realm.lent.borrow();
        let end = u64::from(address) + length as u64;
        let mut at = u64::from(address);
        let mut pieces = Pieces::new();
        while at < end {
            let within = lent.iter().find(|lent| lent.range().contains(&at));
            let until = match within {
                Some(lent) => lent.range().end,
                None => lent
                    .iter()
                    .map(|lent| lent.range().start)
                    .filter(|&start| start > at)
                    .min()
                    .unwrap_or(end),
            }
            .min(end);
            pieces.push((
                at as u32,
                (at - u64::from(address)) as usize..(until - u64::from(address)) as usize,
                within.is_some(),
            ));
            at = until;
        }
        pieces
    }

    /// Whether an access may meet storage the caller has mapped.
    fn is_lent(&self, address: u32, length: usize) -> bool {
        let end = u64::from(address) + length as u64;
        let lent = self.realm.lent.borrow();
        lent.iter()
            .any(|lent| lent.range().start < end && u64::from(address) < lent.range().end)
    }
}

type Pieces = SmallVec<[(u32, std::ops::Range<usize>, bool); 2]>;

fn length(bytes: usize) -> u32 {
    u32::try_from(bytes).unwrap_or(u32::MAX)
}

impl Guest for Lens<'_> {
    fn read(&self, addr: u32, buf: &mut [u8]) -> Result<(), MemFault> {
        if let Some(window) = self.window(addr) {
            let read = window.and_then(|window| self.read_window(&window, addr, buf));
            let len = length(buf.len());
            return read.map_err(|()| MemFault { addr, len });
        }
        if !self.is_lent(addr, buf.len()) {
            return self.inner.read(addr, buf);
        }
        for (at, range, lent) in self.pieces(addr, buf.len()) {
            let buf = &mut buf[range];
            if lent {
                let len = length(buf.len());
                let read = self.space.borrow().read(MIRROR + u64::from(at), buf);
                read.map_err(|_| MemFault { addr: at, len })?;
            } else {
                self.inner.read(at, buf)?;
            }
        }
        Ok(())
    }

    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), MemFault> {
        if let Some(window) = self.window(addr) {
            let written = window.and_then(|window| self.write_window(&window, addr, data));
            let len = length(data.len());
            return written.map_err(|()| MemFault { addr, len });
        }
        if !self.is_lent(addr, data.len()) {
            return self.inner.write(addr, data);
        }
        for (at, range, lent) in self.pieces(addr, data.len()) {
            let data = &data[range];
            if lent {
                let len = length(data.len());
                let written = self.space.borrow_mut().write(MIRROR + u64::from(at), data);
                written.map_err(|_| MemFault { addr: at, len })?;
            } else {
                self.inner.write(at, data)?;
            }
        }
        Ok(())
    }

    fn accessible(&self, addr: u32, len: u32, prot: Prot) -> bool {
        match self.window(addr) {
            Some(window) => window.is_ok_and(|window| {
                [
                    (Prot::READ, Access::Read),
                    (Prot::WRITE, Access::Write),
                    (Prot::EXEC, Access::Execute),
                ]
                .into_iter()
                .filter(|&(wanted, _)| prot.contains(wanted))
                .all(|(_, access)| self.reaches(&window, addr, len as usize, access))
            }),
            None => self.inner.accessible(addr, len, prot),
        }
    }

    fn copy_memory(&mut self, src: u32, dst: u32, len: usize) -> Result<(), MemFault> {
        let own = |at| at < WINDOWS && !self.is_lent(at, len);
        if own(src) && own(dst) {
            return self.inner.copy_memory(src, dst, len);
        }
        let mut bytes = vec![0; len];
        self.read(src, &mut bytes)?;
        self.write(dst, &bytes)
    }

    fn fill_memory(&mut self, addr: u32, byte: u8, len: usize) -> Result<(), MemFault> {
        if addr < WINDOWS && !self.is_lent(addr, len) {
            return self.inner.fill_memory(addr, byte, len);
        }
        self.write(addr, &vec![byte; len])
    }

    // Only the machine's own memory can be borrowed.
    fn shared_bytes(&self, addr: u32, len: usize) -> Option<&[u8]> {
        if addr >= WINDOWS || self.is_lent(addr, len) {
            return None;
        }
        self.inner.shared_bytes(addr, len)
    }
    fn writable_bytes(&mut self, addr: u32, len: usize) -> Option<&mut [u8]> {
        if addr >= WINDOWS || self.is_lent(addr, len) {
            return None;
        }
        self.inner.writable_bytes(addr, len)
    }
    fn pinned(&self, addr: u32, len: usize) -> Option<Pinned> {
        if addr >= WINDOWS || self.is_lent(addr, len) {
            return None;
        }
        self.inner.pinned(addr, len)
    }

    fn map(&mut self, addr: u32, size: u32, prot: Prot) -> Result<(), MemFault> {
        let fault = MemFault { addr, len: size };
        match self.realm.mirroring.take() {
            MirrorOp::None => self.inner.map(addr, size, prot),
            MirrorOp::MapOnly => self
                .realm
                .map_mirror(&mut self.space.borrow_mut(), addr, size)
                .map_err(|_| fault),
            MirrorOp::MapAndCopyIn => {
                if !self.inner.accessible(addr, size, Prot::READ) {
                    return Err(fault);
                }
                let mut space = self.space.borrow_mut();
                self.realm
                    .map_mirror(&mut space, addr, size)
                    .map_err(|_| fault)?;
                if let Some(src) = self.inner.shared_bytes(addr, size as usize) {
                    return space
                        .write(MIRROR + u64::from(addr), src)
                        .map_err(|_| fault);
                }
                let mut buf = [0u8; 65536];
                let mut offset = 0usize;
                let total = size as usize;
                while offset < total {
                    let n = (total - offset).min(buf.len());
                    let chunk = &mut buf[..n];
                    self.inner.read(addr + offset as u32, chunk)?;
                    space
                        .write(MIRROR + u64::from(addr) + offset as u64, chunk)
                        .map_err(|_| fault)?;
                    offset += n;
                }
                Ok(())
            }
            MirrorOp::CopyOut => {
                if let Some(dst) = self.inner.writable_bytes(addr, size as usize) {
                    // SparseMemory::read validates the full range before writing to dst.
                    return self
                        .space
                        .borrow()
                        .read(MIRROR + u64::from(addr), dst)
                        .map_err(|_| fault);
                }
                let mut bytes = vec![0u8; size as usize];
                self.space
                    .borrow()
                    .read(MIRROR + u64::from(addr), &mut bytes)
                    .map_err(|_| fault)?;
                self.inner.write(addr, &bytes)
            }
        }
    }

    // The rest concerns the machine alone.
    fn protect(&mut self, addr: u32, size: u32, prot: Prot) -> Result<(), MemFault> {
        self.inner.protect(addr, size, prot)
    }
    fn unmap(&mut self, addr: u32, size: u32) -> Result<(), MemFault> {
        self.inner.unmap(addr, size)
    }
    fn reg(&self, r: Reg) -> u32 {
        self.inner.reg(r)
    }
    fn set_reg(&mut self, r: Reg, v: u32) {
        self.inner.set_reg(r, v);
    }
    fn debug_registers(&self) -> [u32; 6] {
        self.inner.debug_registers()
    }
    fn set_debug_registers(&mut self, regs: [u32; 6]) {
        self.inner.set_debug_registers(regs);
    }
    fn wants_code_images(&self) -> bool {
        self.inner.wants_code_images()
    }
    fn register_code_image(&mut self, image: adv_cpu::AotImage) {
        self.inner.register_code_image(image);
    }
    fn quiesce_memory(&mut self) {
        self.inner.quiesce_memory();
    }
    fn take_clock_read(&mut self) -> bool {
        self.inner.take_clock_read()
    }
    fn lock_pages(&mut self, addr: u32, len: u32) -> Result<(), PageLockError> {
        self.inner.lock_pages(addr, len)
    }
    fn unlock_pages(&mut self, addr: u32, len: u32) -> Result<(), PageLockError> {
        self.inner.unlock_pages(addr, len)
    }
    fn has_locked_pages(&self, addr: u32, len: u32) -> bool {
        self.inner.has_locked_pages(addr, len)
    }
    fn retire_locked_pages(&mut self) -> Result<(), PageLockError> {
        self.inner.retire_locked_pages()
    }
    fn capture_architecture(&mut self) -> Result<ArchitecturalState, StateError> {
        self.inner.capture_architecture()
    }
    fn restore_architecture(&mut self, state: &ArchitecturalState) -> Result<(), StateError> {
        self.inner.restore_architecture(state)
    }
    fn fpu_environment(&mut self) -> Result<FpuEnvironment, FpuEnvironmentError> {
        self.inner.fpu_environment()
    }
    fn set_fpu_environment(
        &mut self,
        environment: FpuEnvironment,
    ) -> Result<(), FpuEnvironmentError> {
        self.inner.set_fpu_environment(environment)
    }
    fn last_indirect_branch(&self) -> Option<adv_cpu::IndirectBranch> {
        self.inner.last_indirect_branch()
    }
    fn cpuid_features(&self) -> u32 {
        self.inner.cpuid_features()
    }
    fn push_f32(&mut self, value: f32) {
        self.inner.push_f32(value);
    }
    fn push_f64(&mut self, value: f64) {
        self.inner.push_f64(value);
    }
    fn pop_f64(&mut self) -> Option<f64> {
        self.inner.pop_f64()
    }
    fn map_shared_audio(&mut self, addr: u32, len: u32) -> Result<SharedRegion, MemFault> {
        self.inner.map_shared_audio(addr, len)
    }
    fn map_shared_counters(
        &mut self,
        addr: u32,
        len: u32,
    ) -> Result<Rc<dyn CounterStorage>, MemFault> {
        self.inner.map_shared_counters(addr, len)
    }
    fn map_file_pages(
        &mut self,
        addr: u32,
        pages: &[Rc<FilePage>],
        prot: Prot,
        copy_on_write: bool,
    ) -> Result<(), MemFault> {
        self.inner.map_file_pages(addr, pages, prot, copy_on_write)
    }
    fn file_page_copy_on_write(&self, addr: u32) -> Option<bool> {
        self.inner.file_page_copy_on_write(addr)
    }
    fn private_copy_epoch(&self) -> Option<u64> {
        self.inner.private_copy_epoch()
    }
    fn map_private_copy_pages(
        &mut self,
        addr: u32,
        bytes: &[u8],
        prot: Prot,
    ) -> Result<(), MemFault> {
        self.inner.map_private_copy_pages(addr, bytes, prot)
    }
    fn privatize_copy_pages(&mut self, addr: u32, len: u32) -> Result<(), MemFault> {
        self.inner.privatize_copy_pages(addr, len)
    }
    fn attach_memory(&self) -> Result<(), String> {
        self.inner.attach_memory()
    }
    fn still_pinned(&self, pinned: &Pinned) -> bool {
        self.inner.still_pinned(pinned)
    }
    fn host_access(&self) -> HostAccess {
        self.inner.host_access()
    }
    fn read_only_file_view(&self, addr: u32, len: usize) -> Option<ReadOnlyFileView> {
        self.inner.read_only_file_view(addr, len)
    }
    fn next_mapped_page(&self, addr: u32, limit: u64) -> Result<Option<u32>, MemFault> {
        self.inner.next_mapped_page(addr, limit)
    }
}
