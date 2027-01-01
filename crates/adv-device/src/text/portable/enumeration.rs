//! Charset discovery follows the font's OS/2 code page flags, not its name.
use super::*;

/// OpenType OS/2 ulCodePageRange1 bits in the order Windows enumerates a
/// face's charsets after the ANSI code page's own. Windows never enumerates
/// the Macintosh or OEM bits. Script names are neutral English labels;
/// unlike native Windows this backend does not localize them to the host UI.
const REPERTOIRES: [(u32, Encoding, &str); 16] = [
    (0, Encoding::Latin, "Western"),
    (17, Encoding::Japanese, "Japanese"),
    (19, Encoding::Korean, "Korean"),
    (21, Encoding::Johab, "Korean Johab"),
    (18, Encoding::SimplifiedChinese, "Chinese GB2312"),
    (20, Encoding::TraditionalChinese, "Chinese Big5"),
    (5, Encoding::Hebrew, "Hebrew"),
    (6, Encoding::Arabic, "Arabic"),
    (3, Encoding::Greek, "Greek"),
    (4, Encoding::Turkish, "Turkish"),
    (7, Encoding::Baltic, "Baltic"),
    (1, Encoding::EasternEuropean, "Central European"),
    (2, Encoding::Cyrillic, "Cyrillic"),
    (16, Encoding::Thai, "Thai"),
    (8, Encoding::Vietnamese, "Vietnamese"),
    (31, Encoding::Symbol, "Symbol"),
];

impl Encoding {
    /// Index in the first OS/2 code page range word.
    pub fn codepage_bit(self) -> Option<u32> {
        REPERTOIRES
            .iter()
            .find_map(|&(bit, known, _)| (known == self).then_some(bit))
    }
}

/// Whether a face's OS/2 code page flags declare `encoding`.
pub(super) fn declares(codepages: u32, encoding: Encoding) -> bool {
    encoding
        .codepage_bit()
        .is_some_and(|bit| codepages & (1 << bit) != 0)
}

/// Declared repertoires in callback order, with the guest ANSI charset first.
pub(super) fn declared(
    codepages: u32,
    ansi: Encoding,
) -> impl Iterator<Item = (u32, Encoding, &'static str)> {
    REPERTOIRES
        .iter()
        .filter(move |&&(_, encoding, _)| encoding == ansi)
        .chain(
            REPERTOIRES
                .iter()
                .filter(move |&&(_, encoding, _)| encoding != ansi),
        )
        .copied()
        .filter(move |&(bit, _, _)| codepages & (1 << bit) != 0)
}

/// The charsets a face enumerates for `query`; DEFAULT_CHARSET lists the
/// ANSI code page's charset first, as Windows does. When `fallback` is true
/// (a substitute for a missing family), an explicit query whose OS/2 code page
/// bit is absent still reports that repertoire so enumeration agrees with drawing.
pub(super) fn repertoires(
    font: EnumeratedFont,
    query: Encoding,
    ansi: Encoding,
    fallback: bool,
) -> Vec<EnumeratedFont> {
    let signature = font.signature.unwrap_or_default();
    let mut output = Vec::new();
    for (_, encoding, script) in declared(signature.codepages[0], ansi) {
        if query != Encoding::Automatic && query != encoding {
            continue;
        }
        let mut entry = font.clone();
        entry.font.encoding = encoding;
        entry.metrics.encoding = encoding;
        entry.script = script.into();
        output.push(entry);
    }
    // Old OS/2 tables have no code page declaration. Default discovery can
    // still expose the actual Unicode font, without claiming a specific DBCS
    // repertoire which has not been declared by its author.
    if output.is_empty() && query == Encoding::Automatic && signature.codepages[0] == 0 {
        output.push(font);
    } else if output.is_empty() && fallback {
        let mut entry = font;
        if query != Encoding::Automatic {
            entry.font.encoding = query;
            entry.metrics.encoding = query;
            if let Some(&(_, _, script)) = REPERTOIRES.iter().find(|&&(_, enc, _)| enc == query) {
                entry.script = script.into();
            }
        }
        output.push(entry);
    }
    output
}
