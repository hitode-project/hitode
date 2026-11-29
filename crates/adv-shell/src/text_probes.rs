//! `--text-probes`: a local file of text probes (EXEC-PROBE-1) whose hits
//! join `--text-log`. Probe sites name game code, so the file stays local.
//!
//! Each line holds one probe; `#` starts a comment:
//!
//! ```text
//! ID IMAGE RVA BYTES TIMING [SPAN [SPAN]]
//! 1 game.exe 0x1234 8b06 inputs [esi]:z1 operand:ecx*2
//! ```
//!
//! BYTES is the instruction in hex and TIMING is `inputs` or `outputs`. A
//! span reads from an address, `[base+index*scale+disp]` with its registers
//! read at TIMING, or `operand` for the instruction's memory operand as it
//! runs. Its length is a byte count, a register times a unit, such as
//! `ecx*2`, or `z` and a unit for a zero-terminated run.
use adv_machine::probes::{Address, Length, Reg, SPANS, Span, Timing, operand_address};
use adv_runtime::wine::session::TextProbe;

/// The probes of the file at `path`.
pub(crate) fn read(path: &std::path::Path) -> Result<Vec<TextProbe>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("text probes {}: {error}", path.display()))?;
    parse(&text).map_err(|error| format!("text probes {}: {error}", path.display()))
}

fn parse(text: &str) -> Result<Vec<TextProbe>, String> {
    let mut probes = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let probe = probe(line).map_err(|error| format!("line {}: {error}", number + 1))?;
        probes.push(probe);
    }
    Ok(probes)
}

fn probe(line: &str) -> Result<TextProbe, String> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let [id, image, rva, bytes, timing, spans @ ..] = fields.as_slice() else {
        return Err("expected ID IMAGE RVA BYTES TIMING [SPAN [SPAN]]".into());
    };
    let bytes = hex(bytes)?;
    let timing = match *timing {
        "inputs" => Timing::Inputs,
        "outputs" => Timing::Outputs,
        other => return Err(format!("timing {other:?} is not inputs or outputs")),
    };
    if spans.len() > SPANS {
        return Err(format!("{} spans, at most {}", spans.len(), SPANS));
    }
    let mut parsed = [None; SPANS];
    for (slot, text) in parsed.iter_mut().zip(spans) {
        *slot = Some(span(text, &bytes)?);
    }
    Ok(TextProbe {
        id: number(id)?,
        image: (*image).to_owned(),
        rva: number(rva)?,
        bytes,
        timing,
        spans: parsed,
    })
}

fn number(text: &str) -> Result<u32, String> {
    let parsed = match text.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => text.parse(),
    };
    parsed.map_err(|_| format!("{text:?} is not a number"))
}

fn hex(text: &str) -> Result<Vec<u8>, String> {
    if !text.len().is_multiple_of(2)
        || text.is_empty()
        || !text.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(format!("{text:?} is not hex bytes"));
    }
    (0..text.len())
        .step_by(2)
        .map(|at| {
            u8::from_str_radix(&text[at..at + 2], 16)
                .map_err(|_| format!("{text:?} is not hex bytes"))
        })
        .collect()
}

fn span(text: &str, instruction: &[u8]) -> Result<Span, String> {
    let (address, length) = text
        .rsplit_once(':')
        .ok_or_else(|| format!("span {text:?} is not ADDRESS:LENGTH"))?;
    let operand = address == "operand";
    let address = if operand {
        operand_address(instruction, 0).ok_or("the instruction has no memory operand")?
    } else {
        memory(address)?
    };
    let length = if let Some(unit) = length.strip_prefix('z') {
        Length::Terminated {
            unit: unit.parse().map_err(|_| format!("unit {unit:?}"))?,
        }
    } else if let Some((reg, unit)) = length.split_once('*') {
        let unit = unit.parse().map_err(|_| format!("unit {unit:?}"))?;
        Length::Register {
            reg: register(reg)?,
            unit,
        }
    } else {
        Length::Bytes(length.parse().map_err(|_| format!("length {length:?}"))?)
    };
    Ok(Span {
        address,
        operand,
        length,
    })
}

/// `[base+index*scale+disp]`, each part optional.
fn memory(text: &str) -> Result<Address, String> {
    let inner = text
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .ok_or_else(|| format!("address {text:?} is not [..] or operand"))?;
    let mut address = Address {
        base: None,
        index: None,
        scale: 1,
        displacement: 0,
        word: false,
        fs: false,
    };
    let scaled = |term: &str| term.contains('*') || register(term).is_ok();
    // A scaled register is the index; a lone one is the base, or the index
    // once the base is taken.
    for (negative, term) in terms(inner) {
        if negative && scaled(term) {
            return Err(format!("{text:?} subtracts a register"));
        }
        if let Some((reg, scale)) = term.split_once('*') {
            if address.index.is_some() {
                return Err(format!("{text:?} has two index registers"));
            }
            address.index = Some(register(reg)?);
            address.scale = scale.parse().map_err(|_| format!("scale {scale:?}"))?;
        } else if let Ok(reg) = register(term) {
            if address.base.is_none() {
                address.base = Some(reg);
            } else if address.index.is_none() {
                address.index = Some(reg);
            } else {
                return Err(format!("{text:?} has more than two registers"));
            }
        } else {
            let value = number(term)?;
            let value = if negative {
                value.wrapping_neg()
            } else {
                value
            };
            address.displacement = address.displacement.wrapping_add(value);
        }
    }
    if !matches!(address.scale, 1 | 2 | 4 | 8) {
        return Err(format!("scale {} in {text:?}", address.scale));
    }
    Ok(address)
}

/// The `+` and `-` separated terms of `text`, each with whether it is negated.
fn terms(text: &str) -> Vec<(bool, &str)> {
    let mut terms = Vec::new();
    let (mut start, mut negative) = (0, false);
    for (at, c) in text.char_indices() {
        if matches!(c, '+' | '-') {
            terms.push((negative, text[start..at].trim()));
            (start, negative) = (at + 1, c == '-');
        }
    }
    terms.push((negative, text[start..].trim()));
    terms.retain(|(_, term)| !term.is_empty());
    terms
}

fn register(name: &str) -> Result<Reg, String> {
    const NAMES: [[&str; 8]; 3] = [
        ["eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi"],
        ["ax", "cx", "dx", "bx", "sp", "bp", "si", "di"],
        ["al", "cl", "dl", "bl", "ah", "ch", "dh", "bh"],
    ];
    let (width, index) = NAMES
        .iter()
        .zip([4, 2, 1])
        .find_map(|(names, width)| Some((width, names.iter().position(|n| *n == name)?)))
        .ok_or_else(|| format!("{name:?} is not a register"))?;
    let (index, shift) = if width == 1 && index >= 4 {
        (index - 4, 8)
    } else {
        (index, 0)
    };
    Ok(Reg {
        index: index as u8,
        shift,
        width,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_name_probes_and_their_spans() {
        let probes = parse(
            "# comment\n\n\
             1 Game.exe 0x1234 8b4604 inputs [esi+edi*2-0x10]:z2 operand:cx*2 # trailing\n\
             2 a.dll 16 c3 outputs\n",
        )
        .unwrap();
        assert_eq!(probes.len(), 2);
        let first = &probes[0];
        assert_eq!(
            (first.id, first.image.as_str(), first.rva),
            (1, "Game.exe", 0x1234)
        );
        assert_eq!(
            (first.bytes.as_slice(), first.timing),
            (&[0x8b, 0x46, 0x04][..], Timing::Inputs)
        );
        let [Some(text), Some(operand)] = first.spans else {
            panic!("{:?}", first.spans);
        };
        let esi = register("esi").unwrap();
        assert_eq!(text.address.base, Some(esi));
        assert_eq!(
            (text.address.index, text.address.scale),
            (register("edi").ok(), 2)
        );
        assert_eq!(text.address.displacement, 0x10u32.wrapping_neg());
        assert_eq!(text.length, Length::Terminated { unit: 2 });
        assert_eq!(
            (operand.address.base, operand.address.displacement),
            (Some(esi), 4)
        );
        assert!(operand.operand && !text.operand);
        let cx = register("cx").unwrap();
        assert_eq!(operand.length, Length::Register { reg: cx, unit: 2 });
        assert_eq!(
            (probes[1].timing, probes[1].spans),
            (Timing::Outputs, [None, None])
        );
        assert_eq!(
            register("bh").unwrap(),
            Reg {
                index: 3,
                shift: 8,
                width: 1
            }
        );
    }

    #[test]
    fn malformed_lines_say_where() {
        for (text, error) in [
            ("1 a.exe 0 8b06", "line 1: expected"),
            ("\n1 a.exe 0 8b0 inputs", "line 2: \"8b0\" is not hex"),
            ("1 a.exe 0 90 inputs operand:4", "no memory operand"),
            ("1 a.exe 0 8b06 later", "timing"),
            ("1 a.exe 0 8b06 inputs [esi*3]:4", "scale 3"),
            ("1 a.exe 0 8b06 inputs [ebx-esi]:4", "subtracts a register"),
            (
                "1 a.exe 0 8b06 inputs [ebx+esi+edi]:4",
                "more than two registers",
            ),
            (
                "1 a.exe 0 8b06 inputs [ebx*2+esi*4]:4",
                "two index registers",
            ),
            ("1 a.exe 0 8é6 inputs", "is not hex"),
        ] {
            let message = parse(text).unwrap_err();
            assert!(message.contains(error), "{text:?}: {message}");
        }
    }
}
