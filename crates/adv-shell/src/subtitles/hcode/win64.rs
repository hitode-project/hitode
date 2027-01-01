//! Win64 guest slots and registry rows. Resolve pointers only while the
//! execution owner holds the selected instruction's input state.
use super::*;
use adv_machine::amd64::{Amd64State, SparseMemory};
use adv_runtime::wine::session::{Session64, TextProbe64};
use std::rc::Rc;

fn word(memory: &SparseMemory, at: u64) -> Option<u64> {
    let mut bytes = [0; 8];
    memory.read(at, &mut bytes).ok()?;
    Some(u64::from_le_bytes(bytes))
}

impl Slot {
    fn win64(offset: i32) -> Option<Self> {
        // hook_context is laid out in save order, not x86 register order.
        const REGS: [u8; 16] = [0, 3, 1, 2, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        match offset {
            n if n >= 0 => Some(Self::Stack(n as u32)),
            n @ -136..=-16 if n % 8 == 0 => Some(Self::Register(REGS[(-n / 8 - 2) as usize])),
            _ => None,
        }
    }

    fn parse64(s: &str) -> Result<Self, String> {
        let Some(n) = s.strip_prefix('-') else {
            return Self::parse(s);
        };
        // ParseHCode subtracts four from negative offsets in both modes.
        let offset = i32::try_from(hex(n)?)
            .ok()
            .and_then(|n| (-n).checked_sub(4));
        offset
            .and_then(Self::win64)
            .ok_or_else(|| "hookRegister".into())
    }

    fn value(self, state: &Amd64State, memory: &SparseMemory) -> Option<u64> {
        match self {
            Self::Register(i) => Some(state.regs[usize::from(i)]),
            Self::Stack(n) => word(memory, state.regs[4].checked_add(n.into())?),
        }
    }
}

fn string(memory: &SparseMemory, at: u64, unit: usize, count: i32) -> Option<Vec<u8>> {
    if count != -1 {
        let n = usize::try_from(count).ok()?.checked_mul(unit)?;
        if n == 0 || n > usize::from(PAYLOAD) {
            return None;
        }
        let mut text = vec![0; n];
        memory.read(at, &mut text).ok()?;
        return Some(text);
    }
    // Never make a valid terminator depend on the readability of the next page.
    let mut text = Vec::new();
    let mut checked = 0;
    while text.len() < usize::from(PAYLOAD) {
        let old = text.len();
        let start = at.checked_add(old as u64)?;
        let n = (4096 - (start as usize & 4095))
            .min(usize::from(PAYLOAD) - old)
            .min(256);
        text.resize(old + n, 0);
        memory.read(start, &mut text[old..]).ok()?;
        while checked + unit <= text.len() {
            if text[checked..checked + unit].iter().all(|&b| b == 0) {
                text.truncate(checked);
                return (!text.is_empty()).then_some(text);
            }
            checked += unit;
        }
    }
    None
}

struct Input {
    params: Parameters,
    length: Option<Slot>,
    padding: u64,
}

impl Input {
    fn read(&self, state: &Amd64State, memory: &SparseMemory) -> Option<Vec<u8>> {
        let p = &self.params;
        let value = |slot: Slot| slot.value(state, memory);
        let mut at = value(p.slot)?;
        if let Some(index) = p.indirect {
            at = word(memory, at.wrapping_add_signed(i64::from(index as i32)))?;
        }
        at = at.wrapping_add(self.padding);
        let context = if p.context { value(Slot::Stack(0))? } else { 0 };
        let split = match p.split {
            Some(s) => value(s)?,
            None => 0,
        };
        let (codec, cp) = match p.encoding {
            Encoding::Ansi(c) => (u32::from(p.big_endian), c.acp),
            Encoding::Utf8 => (2, 0),
            Encoding::Utf16 => (3, 0),
            Encoding::Utf32 => (4, 0),
        };
        let mut data = if p.string {
            let count = match self.length {
                Some(slot) => value(slot)? as i32,
                None => -1,
            };
            string(memory, at, p.encoding.unit().into(), count)?
        } else {
            p.encoding.character(at as u32, p.big_endian)?
        };
        let mut result = Vec::with_capacity(24 + data.len());
        result.extend((codec | u32::from(p.full) << 4).to_le_bytes());
        result.extend(cp.to_le_bytes());
        result.extend(context.to_le_bytes());
        result.extend(split.to_le_bytes());
        result.append(&mut data);
        Some(result)
    }

    fn bind(self, probe: &mut TextProbe64) {
        probe.read = Some(Rc::new(move |state, memory| self.read(state, memory)));
    }
}

impl Hook {
    pub(in crate::subtitles) fn parse64(
        session: &Session64,
        code: &str,
        acp: u32,
    ) -> Result<Self, String> {
        let (input, site) = split_code(code)?;
        let mut params = Parameters::with_slots(input, Slot::parse64)?;
        if let Encoding::Ansi(c) = params.encoding {
            params.encoding = Encoding::Ansi(Codec::new(Codec::new(acp).resolve(c.acp)));
        }
        let mut site = site.splitn(3, ':');
        let offset = u64::from_str_radix(site.next().unwrap(), 16).map_err(|_| "hookOffset")?;
        let (image, rva, bytes) = session
            .text_instruction(site.next(), site.next(), offset)
            .map_err(|_| "hookSite")?;
        let mut probe = TextProbe64 {
            id: 0,
            image,
            rva,
            bytes,
            read: None,
        };
        Input {
            padding: params.padding.into(),
            params,
            length: None,
        }
        .bind(&mut probe);
        Ok(Self {
            probe: Some(Probe::Amd64(probe)),
            name: "H-Code".into(),
            revision: 0,
            acp,
            recipe: None,
        })
    }

    pub(in crate::subtitles) fn registered64(
        session: &Session64,
        row: &[u8; 64],
        acp: u32,
    ) -> Option<Self> {
        let dword = |i: usize| u32::from_le_bytes(row[i..i + 4].try_into().unwrap());
        let qword = |i: usize| u64::from_le_bytes(row[i..i + 8].try_into().unwrap());
        let flags = dword(48);
        let id = dword(0);
        if id == 0 {
            return None;
        }
        let probe = if flags & 0x400 != 0 {
            None
        } else {
            let (image, rva, bytes) = session
                .text_instruction(None, None, qword(8))
                .inspect_err(|reason| log::debug!("Skipping text reader site {id}: {reason}"))
                .ok()?;
            let mut probe = TextProbe64 {
                id,
                image,
                rva,
                bytes,
                read: None,
            };
            let native = || {
                let length = dword(40) as i32;
                Some(Input {
                    params: Parameters {
                        encoding: Encoding::guest(flags, dword(44), acp)?,
                        string: flags & 8 != 0,
                        full: flags & 16 != 0,
                        big_endian: flags & 7 == 1,
                        context: flags & 32 == 0,
                        slot: Slot::win64(dword(16) as i32)?,
                        indirect: (flags & 64 != 0).then(|| dword(20)),
                        padding: 0,
                        split: if flags & 128 != 0 {
                            Some(Slot::win64(dword(32) as i32)?)
                        } else {
                            None
                        },
                    },
                    length: if length == 0 {
                        None
                    } else {
                        Some(Slot::win64(length.checked_mul(8)?)?)
                    },
                    padding: qword(24),
                })
            };
            if flags & 0x300 == 0
                && let Some(input) = native()
            {
                input.bind(&mut probe);
            }
            Some(Probe::Amd64(probe))
        };
        let mut name = [0; 60];
        let name = session
            .text_memory()
            .read(qword(56), &mut name)
            .ok()
            .and_then(|_| std::str::from_utf8(name.split(|&b| b == 0).next()?).ok())
            .filter(|s| !s.is_empty())
            .unwrap_or("Hook")
            .to_owned();
        Some(Self {
            probe,
            name,
            revision: dword(36),
            acp,
            recipe: None,
        })
    }

    pub(in crate::subtitles) fn reading64(
        &self,
        id: u32,
        payload: &[u8],
    ) -> Option<(Source, Content)> {
        let (head, text) = payload.split_at_checked(24)?;
        let [flags, cp] = (*head.as_chunks::<4>().0.first_chunk::<2>()?).map(u32::from_le_bytes);
        let [context, split] =
            (*head[8..].as_chunks::<8>().0.first_chunk::<2>()?).map(u64::from_le_bytes);
        let encoding = Encoding::guest(flags, cp, self.acp)?;
        Some((
            Source::Hook(id, context, split),
            encoding.content(text, flags & 16 != 0),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-OVL-10, EXEC-PROBE-1
    #[test]
    fn high_pointers_registers_and_stack_counts_survive_a_read() {
        const BASE: u64 = 0x1_4000_0000;
        let mut memory = SparseMemory::new(2);
        memory
            .map_zeroed(BASE, 8192, adv_machine::amd64::RW)
            .unwrap();
        let mut state = Amd64State::new(BASE);
        state.regs[4] = BASE;
        state.regs[1] = BASE + 64;
        state.regs[8] = BASE + 123;
        memory.write(BASE, &(BASE + 99).to_le_bytes()).unwrap();
        memory
            .write(BASE + 56, &(BASE + 4095).to_le_bytes())
            .unwrap();
        memory
            .write(BASE + 4095, &[0x42, 0x30, 0, 0, 0x44, 0x30])
            .unwrap();
        let input = Input {
            params: Parameters::with_slots("QF-1C*-8:-4C", Slot::parse64).unwrap(),
            padding: 0,
            length: None,
        };
        let data = input.read(&state, &memory).unwrap();
        assert_eq!(&data[8..16], &(BASE + 99).to_le_bytes());
        assert_eq!(&data[16..24], &(BASE + 123).to_le_bytes());
        assert_eq!(&data[24..], &[0x42, 0x30]);
        memory.write(BASE + 40, &3u64.to_le_bytes()).unwrap();
        let input = Input {
            length: Some(Slot::Stack(40)),
            ..input
        };
        assert_eq!(
            &input.read(&state, &memory).unwrap()[24..],
            &[0x42, 0x30, 0, 0, 0x44, 0x30]
        );
        state.regs[9] = 1;
        let input = Input {
            length: Slot::win64(-88),
            ..input
        };
        assert_eq!(&input.read(&state, &memory).unwrap()[24..], &[0x42, 0x30]);
        state.regs[1] = 0;
        assert!(input.read(&state, &memory).is_none());
        assert!(matches!(Slot::parse64("-14"), Ok(Slot::Register(3))));
        assert!(matches!(Slot::parse64("-24"), Ok(Slot::Register(2))));
        assert!(Slot::parse64("-10").is_err());
    }
}
