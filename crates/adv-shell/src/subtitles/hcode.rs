//! LunaHook PC H-codes. Resolve the site once and lower its inputs to an
//! ordinary guest probe. The decoder never follows a pointer after the hit.
use super::Source;
use adv_machine::probes::{Address, End, Length, Reg, Span, Timing};
use adv_machine::text_records::ProbeHit;
use adv_os::nls::{self, Codec};
use adv_runtime::wine::session::{GuestExt, Session, TextProbe};

#[derive(Clone, Copy)]
enum Slot {
    Register(u8),
    Stack(u32),
}

// Text payload of one x86 LunaHook message (v12.1.4.11).
pub(super) const PAYLOAD: u16 = 48_416;

pub(super) enum Content {
    Text(String, bool),
    Character([u8; 4], usize, Encoding),
}

#[derive(Clone, Copy)]
struct Character {
    register: Option<u8>,
    padding: u32,
    big_endian: bool,
}

fn hex(s: &str) -> Result<u32, String> {
    u32::from_str_radix(s, 16).map_err(|_| "Expected a hexadecimal H-Code offset".into())
}

fn offset(s: &str) -> Result<u32, String> {
    match s.strip_prefix('-') {
        Some(n) => Ok(hex(n)?.wrapping_neg()),
        None => hex(s),
    }
}

impl Slot {
    fn parse(s: &str) -> Result<Self, String> {
        if let Some(n) = s.strip_prefix('-') {
            // Upstream x86 H-code register offsets start at -4 (EAX).
            let n = hex(n)?;
            if !(4..=32).contains(&n) || n % 4 != 0 {
                return Err("Invalid x86 H-Code register".into());
            }
            Ok(Self::Register((n / 4 - 1) as u8))
        } else {
            Ok(Self::Stack(if s.is_empty() { 0 } else { hex(s)? }))
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Encoding {
    Ansi(Codec),
    Utf8,
    Utf16,
    Utf32,
}

impl Encoding {
    fn guest(flags: u32, cp: u32, acp: u32) -> Option<Self> {
        match flags & 7 {
            0 | 1 => Some(Self::Ansi(Codec::new(Codec::new(acp).resolve(cp)))),
            2 => Some(Self::Utf8),
            3 => Some(Self::Utf16),
            4 => Some(Self::Utf32),
            _ => None,
        }
    }

    fn content(self, bytes: &[u8], full: bool) -> Content {
        let text = self.decode(bytes);
        // A non-full string hook can send one character per call.
        if !full && bytes.len() <= 4 && text.chars().count() == 1 {
            let mut word = [0; 4];
            word[..bytes.len()].copy_from_slice(bytes);
            return Content::Character(word, bytes.len(), self);
        }
        Content::Text(text, full)
    }

    fn unit(self) -> u8 {
        match self {
            Self::Ansi(_) | Self::Utf8 => 1,
            Self::Utf16 => 2,
            Self::Utf32 => 4,
        }
    }

    pub(super) fn decode(self, bytes: &[u8]) -> String {
        match self {
            Self::Ansi(codec) => codec.decode(bytes),
            Self::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
            Self::Utf16 => char::decode_utf16(
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(u16::from_le_bytes),
            )
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect(),
            Self::Utf32 => bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&b| {
                    char::from_u32(u32::from_le_bytes(b)).unwrap_or(char::REPLACEMENT_CHARACTER)
                })
                .collect(),
        }
    }
}

struct Recipe {
    encoding: Encoding,
    character: Option<Character>,
    full: bool,
    context: bool,
    split: Option<Slot>,
    spans: [Option<Span>; 2],
}

pub(super) struct Hook {
    pub probe: Option<TextProbe>,
    pub name: String,
    pub revision: u32,
    acp: u32,
    recipe: Option<Recipe>,
}

fn address(index: u8, displacement: u32) -> Address {
    Address {
        base: Some(Reg {
            index,
            shift: 0,
            width: 4,
        }),
        index: None,
        scale: 1,
        displacement,
        word: false,
        fs: false,
    }
}

// The subset of x86 HookParam understood by the native reader. Keep the
// input syntax separate from the probe recipe and guest memory layout.
struct Parameters {
    encoding: Encoding,
    string: bool,
    full: bool,
    big_endian: bool,
    slot: Slot,
    indirect: Option<u32>,
    padding: u32,
    context: bool,
    split: Option<Slot>,
}

impl Parameters {
    fn parse(input: &str) -> Result<Self, String> {
        let mut args = input.chars();
        let kind = args.next().ok_or("Missing H-Code type")?;
        let args = args.as_str();
        let string = matches!(kind, 'S' | 'Q' | 'V' | 'U');
        let full = string && args.starts_with('F');
        let args = if full { &args[1..] } else { args };
        let context = !args.starts_with('N');
        let args = args.strip_prefix('N').unwrap_or(args);
        let (cp, args) = match args.split_once('#') {
            Some((cp, args)) => (cp.parse::<u32>().map_err(|_| "Invalid code page")?, args),
            None => (0, args),
        };
        let encoding = match kind {
            'A' | 'B' | 'S' if nls::is_modeled(cp) => Encoding::Ansi(Codec::new(cp)),
            'A' | 'B' | 'S' => return Err("Unsupported H-Code code page".into()),
            'C' | 'V' => Encoding::Utf8,
            'W' | 'Q' => Encoding::Utf16,
            'I' | 'U' => Encoding::Utf32,
            _ => return Err("Unsupported H-Code type".into()),
        };
        let (padding, args) = match args.split_once('+') {
            Some((padding, rest)) => (hex(padding)?, rest),
            None => (0, args),
        };
        let (data, split) = match args.split_once(':') {
            Some((data, split)) => (data, Some(Slot::parse(split)?)),
            None => (args, None),
        };
        let (base, indirect) = match data.split_once('*') {
            Some((base, index)) => (base, Some(offset(index)?)),
            None => (data, None),
        };
        Ok(Self {
            encoding,
            string,
            full,
            big_endian: kind == 'A',
            slot: Slot::parse(base)?,
            indirect,
            padding,
            context,
            split,
        })
    }

    fn lower(self, acp: u32) -> Recipe {
        let Self {
            encoding,
            string,
            full,
            big_endian,
            slot,
            indirect,
            padding,
            context,
            split,
        } = self;
        let encoding = match encoding {
            Encoding::Ansi(codec) => Encoding::Ansi(Codec::new(Codec::new(acp).resolve(codec.acp))),
            unicode => unicode,
        };
        // An unmodified register is already present in the hit. For a
        // character the slot holds the value itself, not a string pointer.
        let mut register = None;
        let (at, follow) = match (slot, indirect) {
            (Slot::Stack(n), Some(index)) => {
                (address(4, n), [Some(index), string.then_some(padding)])
            }
            (Slot::Stack(n), None) => (address(4, n), [string.then_some(padding), None]),
            (Slot::Register(r), Some(index)) => {
                (address(r, index), [string.then_some(padding), None])
            }
            (Slot::Register(r), None) => {
                if !string {
                    register = Some(r);
                }
                (address(r, padding), [None; 2])
            }
        };
        let character = (!string).then_some(Character {
            register,
            padding,
            big_endian,
        });
        let text = register.is_none().then_some(Span {
            address: at,
            follow,
            operand: false,
            length: if string {
                Length::Terminated {
                    unit: encoding.unit(),
                    limit: PAYLOAD,
                }
            } else {
                Length::Bytes(4)
            },
        });
        let stack = match split {
            Some(Slot::Stack(4)) if context => Some((0, Length::Bytes(8))),
            Some(Slot::Stack(n)) if context && n != 0 => {
                Some((0, Length::WordPair { displacement: n }))
            }
            Some(Slot::Stack(n)) => Some((n, Length::Bytes(4))),
            _ if context => Some((0, Length::Bytes(4))),
            _ => None,
        }
        .map(|(n, length)| Span {
            address: address(4, n),
            follow: [None; 2],
            operand: false,
            length,
        });
        Recipe {
            encoding,
            character,
            full,
            context,
            split,
            spans: [text, stack],
        }
    }
}

impl Recipe {
    fn extract(&self, hit: &ProbeHit) -> Option<(Source, Content)> {
        let stack = |n: usize| {
            let bytes = &hit.spans[1].as_ref()?.bytes;
            Some(u32::from_le_bytes(bytes.get(n..n + 4)?.try_into().ok()?))
        };
        let ctx = if self.context { stack(0)? } else { 0 };
        let split = match self.split {
            Some(Slot::Stack(n)) => stack(if self.context && n != 0 { 4 } else { 0 })?,
            Some(Slot::Register(r)) => hit.regs[r as usize],
            None => 0,
        };
        let source = Source::Hook(hit.probe, ctx, split);
        let Some(character) = self.character else {
            let data = hit.spans[0].as_ref()?;
            if !matches!(data.end, End::Terminated | End::Complete) || data.bytes.is_empty() {
                return None;
            }
            return Some((source, self.encoding.content(&data.bytes, self.full)));
        };
        let value = match character.register {
            Some(r) => hit.regs[r as usize],
            None => u32::from_le_bytes(hit.spans[0].as_ref()?.bytes.as_slice().try_into().ok()?),
        };
        let mut bytes = value.wrapping_add(character.padding).to_le_bytes();
        let len = match self.encoding {
            Encoding::Ansi(codec) => {
                if character.big_endian && bytes[1] != 0 {
                    bytes.swap(0, 1);
                }
                1 + usize::from(
                    nls::lead_byte_ranges(codec.acp)
                        .iter()
                        .any(|&(lo, hi)| (lo..=hi).contains(&bytes[0])),
                )
            }
            Encoding::Utf8 => match bytes[0] {
                0..=0x7f => 1,
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => return None,
            },
            Encoding::Utf16 => 2,
            Encoding::Utf32 => 4,
        };
        bytes[..len]
            .iter()
            .any(|&byte| byte != 0)
            .then_some((source, Content::Character(bytes, len, self.encoding)))
    }
}

impl Hook {
    pub fn parse(session: &Session, code: &str, acp: u32) -> Result<Self, String> {
        let code = code.trim();
        let code = code.strip_prefix('/').unwrap_or(code);
        let (input, site) = code
            .strip_prefix('H')
            .and_then(|code| code.split_once('@'))
            .ok_or("Expected /H…@address[:module[:function]]")?;
        let recipe = Parameters::parse(input)?.lower(acp);
        let mut site = site.splitn(3, ':');
        let offset = hex(site.next().unwrap())?;
        let (image, rva, bytes) = session.text_instruction(site.next(), site.next(), offset)?;
        let probe = TextProbe {
            id: 0,
            image,
            rva,
            bytes,
            timing: Timing::Entry,
            spans: recipe.spans,
        };
        Ok(Self {
            probe: Some(probe),
            revision: 0,
            acp,
            recipe: Some(recipe),
            name: "H-Code".into(),
        })
    }

    /// HitodeAttach uses the actual x86 HookParam offsets, which include
    /// the saved flags word between EAX and the return address.
    pub fn registered(session: &Session, entry: [u32; 11], acp: u32) -> Option<Self> {
        let [
            id,
            pc,
            data,
            index,
            padding,
            split,
            revision,
            length,
            cp,
            flags,
            name,
        ] = entry;
        let slot = |offset: u32| match offset as i32 {
            n if n >= 0 => Some(Slot::Stack(offset)),
            n @ -36..=-8 if n % 4 == 0 => Some(Slot::Register(((-n - 8) / 4) as u8)),
            _ => None,
        };
        if id == 0 {
            return None;
        }
        let native = || {
            Some(
                Parameters {
                    encoding: Encoding::guest(flags, cp, acp)?,
                    string: flags & 8 != 0,
                    full: flags & 16 != 0,
                    big_endian: flags & 7 == 1,
                    context: flags & 32 == 0,
                    slot: slot(data)?,
                    indirect: (flags & 64 != 0).then_some(index),
                    padding,
                    split: if flags & 128 != 0 {
                        Some(slot(split)?)
                    } else {
                        None
                    },
                }
                .lower(acp),
            )
        };
        let (recipe, timing, spans) = if flags & 0x300 == 0
            && (length as i32) >= 0
            && let Some(mut recipe) = native()
        {
            if length > 0 && recipe.character.is_none() {
                recipe.spans[0].as_mut()?.length = Length::Counted {
                    displacement: length.checked_mul(4)?,
                    unit: recipe.encoding.unit(),
                    limit: PAYLOAD,
                };
            }
            let spans = recipe.spans;
            (Some(recipe), Timing::Entry, spans)
        } else {
            (None, Timing::Callback, [None; 2])
        };
        let probe = if flags & 0x400 != 0 {
            None
        } else {
            let (image, rva, bytes) = session.text_instruction(None, None, pc).ok()?;
            Some(TextProbe {
                id,
                image,
                rva,
                bytes,
                timing,
                spans,
            })
        };
        let name = session
            .machine
            .cpu
            .read_cstr(name, 60)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "Hook".into());
        Some(Self {
            probe,
            recipe,
            name,
            acp,
            revision,
        })
    }

    pub fn reading(&self, id: u32, payload: &[u8]) -> Option<(Source, Content)> {
        let (header, data) = payload.split_at_checked(16)?;
        let [flags, cp, context, split] =
            (*header.as_chunks::<4>().0.first_chunk::<4>()?).map(u32::from_le_bytes);
        let encoding = Encoding::guest(flags, cp, self.acp)?;
        Some((
            Source::Hook(id, context, split),
            encoding.content(data, flags & 16 != 0),
        ))
    }

    pub fn extract(&self, hit: &ProbeHit) -> Option<(Source, Content)> {
        // A one-shot callback owns this hit, even if it returned no text
        // and replaced itself with a native recipe before the commit.
        match &hit.payload {
            Some(payload) => self.reading(hit.probe, payload),
            None => self.recipe.as_ref()?.extract(hit),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_machine::text_records::ProbeSpan;

    // Same cases as the MSVC reference in tools/fixtures/check_hcode.py.
    #[test]
    fn upstream_parameters() {
        fn offset(slot: Slot) -> i32 {
            match slot {
                Slot::Stack(n) => n as i32,
                Slot::Register(reg) => -8 - 4 * i32::from(reg),
            }
        }
        let cases = include_str!("../../tests/probe/hcode.tsv");
        for expected in cases.lines().skip(1) {
            let input = expected.split_once('\t').unwrap().0;
            let p = Parameters::parse(input).unwrap();
            let (codec, cp) = match p.encoding {
                Encoding::Utf16 => ("utf16", 0),
                Encoding::Utf32 => ("utf32", 0),
                Encoding::Utf8 => ("utf8", 0),
                Encoding::Ansi(codec) => (if p.big_endian { "be" } else { "ansi" }, codec.acp),
            };
            let values = [
                p.string as i32,
                p.full as i32,
                offset(p.slot),
                p.indirect.is_some() as i32,
                p.padding as i32,
                p.indirect.unwrap_or(0) as i32,
                !p.context as i32,
                p.split.is_some() as i32,
                p.split.map_or(0, offset),
                cp as i32,
                i32::from(PAYLOAD),
            ];
            let fields = values.map(|value| value.to_string()).join("\t");
            assert_eq!(format!("{input}\t{codec}\t{fields}"), expected);
        }
    }

    // spec: HOST-OVL-10
    #[test]
    fn x86_offsets_and_japanese_code_pages() {
        let mut hit = ProbeHit {
            payload: None,
            sequence: 0,
            thread: 1,
            probe: 1,
            generation: 1,
            pc: 0,
            regs: [0; 8],
            spans: [None, None],
        };
        let utf8 = Parameters::parse("VN2+4*8:-C").unwrap().lower(932);
        let span = utf8.spans[0].unwrap();
        assert_eq!(span.address, address(4, 4));
        assert_eq!(span.follow, [Some(8), Some(2)]);
        assert!(utf8.spans[1].is_none());
        hit.regs[2] = 17;
        hit.spans[0] = Some(ProbeSpan {
            address: 0,
            bytes: "仮名".as_bytes().to_vec(),
            end: End::Terminated,
        });
        assert!(
            matches!(utf8.extract(&hit), Some((Source::Hook(1,0,17), Content::Text(text, false))) if text == "仮名")
        );

        let sjis = Parameters::parse("S932#-4").unwrap().lower(936);
        assert_eq!(sjis.spans[0].unwrap().address, address(0, 0));
        hit.spans[0].as_mut().unwrap().bytes = vec![0x82, 0xa0, 0x82, 0xa2];
        hit.spans[1] = Some(ProbeSpan {
            address: 0,
            bytes: 11_u32.to_le_bytes().to_vec(),
            end: End::Complete,
        });
        assert!(
            matches!(sjis.extract(&hit), Some((Source::Hook(1,11,0), Content::Text(text, false))) if text == "あい")
        );
        let recipe = Parameters::parse("S-4:1E8").unwrap().lower(932);
        assert_eq!(
            recipe.spans[1].unwrap().length,
            Length::WordPair {
                displacement: 0x1e8
            }
        );
        hit.spans[1]
            .as_mut()
            .unwrap()
            .bytes
            .extend(17u32.to_le_bytes());
        let rebound = Hook {
            probe: None,
            name: String::new(),
            revision: 2,
            acp: 932,
            recipe: Some(recipe),
        };
        assert!(matches!(
            rebound.extract(&hit),
            Some((Source::Hook(1, 11, 17), Content::Text(_, false)))
        ));
        hit.payload = Some(Vec::new());
        assert!(rebound.extract(&hit).is_none());
        hit.payload = None;

        for (kind, word) in [("AN-4", 0x82a0), ("BN-4", 0xa082)] {
            hit.regs[0] = word;
            let recipe = Parameters::parse(kind).unwrap().lower(932);
            assert!(matches!(
                recipe.extract(&hit),
                Some((
                    Source::Hook(1, 0, 0),
                    Content::Character([0x82, 0xa0, _, _], 2, _)
                ))
            ));
        }
        assert_eq!(
            Parameters::parse("U-8").unwrap().lower(932).spans[0]
                .unwrap()
                .address,
            address(1, 0)
        );
    }
}
