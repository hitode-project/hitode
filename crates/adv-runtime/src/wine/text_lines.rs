//! Assemble text submissions using the characters delivered to the renderer.

const ANCHOR: char = '\u{fff9}';
const SEPARATOR: char = '\u{fffa}';
const TERMINATOR: char = '\u{fffb}';

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ruby {
    /// Scalar offsets in the delivered sentence.
    pub start: usize,
    pub end: usize,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sentence {
    pub text: String,
    pub ruby: Vec<Ruby>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Role {
    Dialogue,
    Name,
    Choice,
    Dictionary,
    Aside,
    Hint,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Signals {
    pub page: bool,
    pub voice: bool,
    pub recall: bool,
    pub group: usize,
    pub beside_dialogue: bool,
    pub above_dialogue: bool,
    pub near_pointer: bool,
    pub length: usize,
}

pub fn role(signals: Signals) -> Role {
    if signals.group > 1 {
        Role::Choice
    } else if signals.page || signals.voice || signals.recall {
        Role::Dialogue
    } else if signals.beside_dialogue && signals.length <= 16 {
        Role::Name
    } else if signals.near_pointer && signals.length <= 24 {
        Role::Hint
    } else if signals.near_pointer {
        Role::Dictionary
    } else if signals.above_dialogue {
        Role::Aside
    } else {
        Role::Unknown
    }
}

#[derive(Default)]
pub(super) struct Assembly {
    controls: Vec<Control>,
    last: Option<(u64, Sentence)>,
}

#[derive(PartialEq, Eq)]
enum Control {
    Delimited { prefix: String, end: char },
    Literal(String),
}

impl Control {
    fn from_gap(gap: &str) -> Option<Self> {
        let gap = gap.trim_matches(|ch: char| {
            ch.is_whitespace() || matches!(ch, ANCHOR | SEPARATOR | TERMINATOR)
        });
        let first = gap.chars().next()?;
        let last = gap.chars().next_back()?;
        if matches!((first, last), ('<', '>') | ('[', ']') | ('{', '}')) {
            if let Some((prefix, _)) = gap.split_once('=')
                && prefix[1..].chars().all(|c| c.is_ascii_alphabetic())
            {
                return Some(Self::Delimited {
                    prefix: format!("{prefix}="),
                    end: last,
                });
            }
            return Some(Self::Literal(gap.to_owned()));
        }
        (first.is_control() && !first.is_whitespace()).then(|| Self::Literal(gap.to_owned()))
    }

    fn skip(&self, text: &str) -> Option<usize> {
        match self {
            Self::Literal(token) => text.starts_with(token).then_some(token.len()),
            Self::Delimited { prefix, end } => {
                let suffix = text.strip_prefix(prefix)?;
                let at = suffix.find(*end)?;
                Some(prefix.len() + at + end.len_utf8())
            }
        }
    }
}

impl Assembly {
    pub fn submit(&mut self, raw: &str, visible: Option<&str>, page: u64) -> Option<Sentence> {
        if let Some(visible) = visible {
            self.align(raw, visible);
        }
        let mut unwrapped = String::new();
        let mut rest = raw;
        while !rest.is_empty() {
            if let Some(len) = self.controls.iter().find_map(|control| control.skip(rest)) {
                rest = &rest[len..];
            } else {
                let ch = rest.chars().next().unwrap();
                unwrapped.push(ch);
                rest = &rest[ch.len_utf8()..];
            }
        }
        let sentence = annotation(&unwrapped);
        if sentence.text.is_empty()
            || self
                .last
                .as_ref()
                .is_some_and(|(old_page, old)| *old_page == page && old == &sentence)
        {
            return None;
        }
        self.last = Some((page, sentence.clone()));
        Some(sentence)
    }

    fn align(&mut self, raw: &str, visible: &str) {
        let mut remaining = raw;
        let mut learned = Vec::new();
        for ch in visible.chars().filter(|ch| !matches!(ch, '\r' | '\n')) {
            let Some(at) = remaining.find(ch) else { return };
            if let Some(control) = Control::from_gap(&remaining[..at]) {
                learned.push(control);
            }
            remaining = &remaining[at + ch.len_utf8()..];
        }
        for control in learned {
            if self.controls.len() < 16 && !self.controls.contains(&control) {
                self.controls.push(control);
            }
        }
    }
}

fn shown(ch: char) -> Option<char> {
    if matches!(u32::from(ch), 0xe000..=0xf8ff | 0xf0000..=0xffffd | 0x100000..=0x10fffd) {
        return Some('\u{fffd}');
    }
    (!matches!(ch, ANCHOR | SEPARATOR | TERMINATOR) && (!ch.is_control() || ch == '\n'))
        .then_some(ch)
}

fn annotation(raw: &str) -> Sentence {
    let mut sentence = Sentence::default();
    let mut remaining = raw;
    while let Some((before, after)) = remaining.split_once(ANCHOR) {
        sentence.text.extend(before.chars().filter_map(shown));
        if let Some((span, rest)) = after.split_once(TERMINATOR)
            && let Some((base, ruby)) = span.split_once(SEPARATOR)
        {
            let start = sentence.text.chars().count();
            sentence.text.extend(base.chars().filter_map(shown));
            let end = sentence.text.chars().count();
            if start != end {
                sentence.ruby.push(Ruby {
                    start,
                    end,
                    text: ruby.chars().filter_map(shown).collect(),
                });
            }
            remaining = rest;
        } else {
            remaining = after;
        }
    }
    sentence.text.extend(remaining.chars().filter_map(shown));
    sentence
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-UNIX-15
    #[test]
    fn a_sentence_uses_submission_order_and_learns_the_hidden_tag() {
        let mut assembly = Assembly::default();
        let raw = "あ<c=red>\u{fff9}本\u{fffa}ほん\u{fffb}。\u{e000}";
        let sentence = assembly.submit(raw, Some("あ\n本。"), 1).unwrap();
        assert_eq!(
            sentence,
            Sentence {
                text: "あ本。�".into(),
                ruby: vec![Ruby {
                    start: 1,
                    end: 2,
                    text: "ほん".into()
                }],
            }
        );
        assert!(assembly.submit(raw, None, 1).is_none());
        assert_eq!(
            assembly.submit("あ<c=blue>い。", None, 1).unwrap().text,
            "あい。"
        );
        assert!(assembly.submit("あ<c=blue>い。", None, 2).is_some());
        assert_eq!(
            role(Signals {
                recall: true,
                ..Default::default()
            }),
            Role::Dialogue
        );
        assert_eq!(
            role(Signals {
                beside_dialogue: true,
                length: 3,
                ..Default::default()
            }),
            Role::Name
        );
    }
}
