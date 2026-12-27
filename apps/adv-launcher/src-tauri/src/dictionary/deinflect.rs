//! Dictionary forms an inflected Japanese word may come from. The rules only
//! propose candidates: the word class each one implies must match the
//! dictionary entry, so an impossible form finds nothing.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::LazyLock;

pub(super) const V1: u8 = 1;
pub(super) const V5: u8 = 2;
pub(super) const VS: u8 = 4;
pub(super) const VK: u8 = 8;
pub(super) const VZ: u8 = 16;
pub(super) const ADJ: u8 = 32;
/// A て form, which only a further rule turns into a word.
const TE: u8 = 64;
/// The form takes no further endings, so it can only end the text.
const LAST: u8 = 0;

/// The classes a dictionary lists for an entry.
pub(super) fn classes(rules: &str) -> u8 {
    rules
        .split_whitespace()
        .map(|rule| match rule {
            "adj-i" => ADJ,
            _ if rule.starts_with("v1") => V1,
            _ if rule.starts_with("v5") => V5,
            _ if rule.starts_with("vs") => VS,
            "vk" => VK,
            "vz" => VZ,
            _ => 0,
        })
        .fold(0, |all, class| all | class)
}

struct Rule {
    ending: String,
    base: String,
    /// The class of the inflected form, or [`LAST`].
    form: u8,
    /// The class of the form it comes from.
    class: u8,
    cost: u8,
}

const NEGATIVE: &[(&str, u8)] = &[
    ("ない", ADJ),
    ("なきゃ", LAST),
    ("ず", LAST),
    ("ずに", LAST),
    ("ぬ", LAST),
    ("ん", LAST),
    ("ねば", LAST),
    ("ざる", LAST),
];
const STEM: &[(&str, u8)] = &[
    ("ます", LAST),
    ("ました", LAST),
    ("ましたら", LAST),
    ("まして", LAST),
    ("ません", LAST),
    ("ませんでした", LAST),
    ("ましょう", LAST),
    ("ませ", LAST),
    ("たい", ADJ),
    ("たがる", V5),
    ("そう", LAST),
    ("ながら", LAST),
    ("つつ", LAST),
    ("なさい", LAST),
    ("すぎる", V1),
    ("過ぎる", V1),
    ("やすい", ADJ),
    ("にくい", ADJ),
    ("づらい", ADJ),
];
/// What follows a て form. The で forms are the same with voiced sounds.
const AFTER_TE: &[(&str, u8)] = &[
    ("ている", V1),
    ("てる", V1),
    ("ておる", V5),
    ("てある", V5),
    ("ておく", V5),
    ("とく", V5),
    ("てしまう", V5),
    ("ちゃう", V5),
    ("ちまう", V5),
    ("ていく", V5),
    ("てく", V5),
    ("てくる", VK),
    ("てみる", V1),
    ("てくれる", V1),
    ("てもらう", V5),
    ("てあげる", V1),
    ("てやる", V5),
    ("てほしい", ADJ),
    ("てください", LAST),
    ("ても", LAST),
    ("ては", LAST),
    ("ちゃ", LAST),
    ("てから", LAST),
];
const ADJECTIVE: &[(&str, u8)] = &[
    ("かった", LAST),
    ("かったら", LAST),
    ("かったり", LAST),
    ("くない", ADJ),
    ("くて", TE),
    ("く", LAST),
    ("くなる", V5),
    ("ければ", LAST),
    ("けりゃ", LAST),
    ("くありません", LAST),
    ("さ", LAST),
    ("そう", LAST),
    ("さそう", LAST),
    ("すぎる", V1),
    ("がる", V5),
    ("かろう", LAST),
    ("き", LAST),
];

#[derive(Default)]
struct Rules(HashMap<char, Vec<Rule>>);

impl Rules {
    fn add(&mut self, ending: String, form: u8, base: &str, class: u8) {
        let last = ending.chars().next_back().unwrap();
        self.0.entry(last).or_default().push(Rule {
            ending,
            base: base.into(),
            form,
            class,
            cost: 2,
        });
    }

    fn all(&mut self, stem: &str, endings: &[(&str, u8)], base: &str, class: u8) {
        for (ending, form) in endings {
            self.add(format!("{stem}{ending}"), *form, base, class);
        }
    }

    fn te(&mut self, te: &str, base: &str, class: u8) {
        self.add(te.into(), TE, base, class);
        let past = match te.strip_suffix('て') {
            Some(stem) => format!("{stem}た"),
            None => format!("{}だ", te.strip_suffix('で').unwrap()),
        };
        for more in ["", "ら", "り", "って"] {
            self.add(format!("{past}{more}"), LAST, base, class);
        }
    }

    fn new() -> Self {
        let mut rules = Self::default();
        for go in ["行", "い", "逝"] {
            rules.te(&format!("{go}って"), &format!("{go}く"), V5);
        }
        // The likelier reading of 行って, which 行う shares.
        for rule in rules.0.values_mut().flatten() {
            rule.cost = 1;
        }
        for (base, a, i, e, o, te) in [
            ("う", "わ", "い", "え", "お", "って"),
            ("く", "か", "き", "け", "こ", "いて"),
            ("ぐ", "が", "ぎ", "げ", "ご", "いで"),
            ("す", "さ", "し", "せ", "そ", "して"),
            ("つ", "た", "ち", "て", "と", "って"),
            ("ぬ", "な", "に", "ね", "の", "んで"),
            ("ぶ", "ば", "び", "べ", "ぼ", "んで"),
            ("む", "ま", "み", "め", "も", "んで"),
            ("る", "ら", "り", "れ", "ろ", "って"),
        ] {
            rules.all(a, NEGATIVE, base, V5);
            rules.all(a, &[("れる", V1), ("せる", V1), ("す", V5)], base, V5);
            rules.all(i, STEM, base, V5);
            rules.add(i.into(), LAST, base, V5);
            rules.all(e, &[("る", V1), ("ば", LAST)], base, V5);
            rules.add(e.into(), LAST, base, V5);
            rules.add(format!("{o}う"), LAST, base, V5);
            rules.te(te, base, V5);
        }
        for polite in ["くださ", "なさ", "いらっしゃ", "おっしゃ", "ござ"] {
            let base = format!("{polite}る");
            rules.add(format!("{polite}い"), LAST, &base, V5);
            rules.all(&format!("{polite}い"), &STEM[..8], &base, V5);
        }
        // The verb's stem, what its negative and conditional use instead of
        // it, and the imperatives.
        for (base, class, stem, negative, conditional, imperative) in [
            ("る", V1, "", "", "れば", &["ろ", "よ"][..]),
            ("来る", VK, "来", "来", "来れば", &["来い"]),
            ("くる", VK, "き", "こ", "くれば", &["こい"]),
            ("ずる", VZ, "じ", "じ", "ずれば", &["じろ", "ぜよ"]),
        ] {
            rules.all(negative, NEGATIVE, base, class);
            rules.all(
                negative,
                &[
                    ("られる", V1),
                    ("れる", V1),
                    ("させる", V1),
                    ("さす", V5),
                    ("よう", LAST),
                    ("まい", LAST),
                ],
                base,
                class,
            );
            rules.all(stem, STEM, base, class);
            rules.add(conditional.into(), LAST, base, class);
            for form in imperative {
                rules.add((*form).into(), LAST, base, class);
            }
            rules.te(&format!("{stem}て"), base, class);
        }
        rules.all("し", &NEGATIVE[..2], "する", VS);
        rules.all("せ", &NEGATIVE[2..], "する", VS);
        rules.all("し", STEM, "する", VS);
        rules.te("して", "する", VS);
        for (ending, form) in [
            ("し", LAST),
            ("すれば", LAST),
            ("しろ", LAST),
            ("せよ", LAST),
            ("しよう", LAST),
            ("される", V1),
            ("させる", V1),
            ("さす", V5),
        ] {
            rules.add(ending.into(), form, "する", VS);
        }
        rules.all("", ADJECTIVE, "い", ADJ);
        rules.all("", &[("ねえ", ADJ), ("ねぇ", ADJ)], "ない", ADJ);
        rules.all("", &[("ないで", LAST)], "ない", ADJ);
        rules.all("", AFTER_TE, "て", TE);
        for (ending, form) in AFTER_TE {
            let mut chars = ending.chars();
            let first = match chars.next().unwrap() {
                'て' => 'で',
                'と' => 'ど',
                _ => 'じ',
            };
            rules.add(format!("{first}{}", chars.as_str()), *form, "で", TE);
        }
        rules
    }
}

/// A form `text` may come from, and the classes its entry must have one of.
/// The text itself needs none.
pub(super) struct Candidate {
    pub text: String,
    pub class: u8,
    /// How far the form is from the text.
    pub distance: u8,
}

pub(super) fn candidates(text: &str) -> Vec<Candidate> {
    static RULES: LazyLock<Rules> = LazyLock::new(Rules::new);
    const FARTHEST: u8 = 16;
    let mut seen = HashSet::new();
    let mut queue = VecDeque::from([(text.to_owned(), 0, 0)]);
    // The stem of an ichidan verb has no ending of its own.
    queue.push_back((format!("{text}る"), V1, 2));
    let mut found = Vec::new();
    while let Some((text, class, distance)) = queue.pop_front() {
        if !seen.insert((text.clone(), class)) {
            continue;
        }
        if distance < FARTHEST
            && let Some(rules) = text.chars().next_back().and_then(|last| RULES.0.get(&last))
        {
            for rule in rules {
                if (class == 0 || class & rule.form != 0)
                    && let Some(stem) = text.strip_suffix(rule.ending.as_str())
                {
                    queue.push_back((
                        format!("{stem}{}", rule.base),
                        rule.class,
                        distance + rule.cost,
                    ));
                }
            }
        }
        if class != TE {
            found.push(Candidate {
                text,
                class,
                distance,
            });
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-OVL-12
    #[test]
    fn inflected_forms_reach_their_dictionary_form() {
        for (text, base, class) in [
            ("食べられなかった", "食べる", V1),
            ("食べさせられました", "食べる", V1),
            ("食べ", "食べる", V1),
            ("見ろ", "見る", V1),
            ("飲まされた", "飲む", V5),
            ("読んでいる", "読む", V5),
            ("読んじゃった", "読む", V5),
            ("書いとく", "書く", V5),
            ("泳げない", "泳ぐ", V5),
            ("話そう", "話す", V5),
            ("行ってきた", "行く", V5),
            ("待ってくれ", "待つ", V5),
            ("知らねえ", "知る", V5),
            ("わからん", "わかる", V5),
            ("いらっしゃいませ", "いらっしゃる", V5),
            ("愛していました", "愛する", VS),
            ("せずに", "する", VS),
            ("来なければ", "来る", VK),
            ("こられない", "くる", VK),
            ("論じた", "論ずる", VZ),
            ("美しくなかった", "美しい", ADJ),
            ("寂しがって", "寂しい", ADJ),
            ("行きたくない", "行く", V5),
        ] {
            assert!(
                candidates(text)
                    .iter()
                    .any(|c| c.text == base && c.class & class != 0),
                "{text}"
            );
        }
    }

    // spec: HOST-OVL-12
    #[test]
    fn a_form_that_takes_no_endings_only_ends_the_text() {
        let bases = |text| -> Vec<_> {
            candidates(text)
                .into_iter()
                .filter(|c| c.distance > 0)
                .map(|c| c.text)
                .collect()
        };
        // 飲んだ cannot take the negative of an adjective.
        assert!(!bases("飲んだくない").iter().any(|b| b == "飲む"));
        // A て form is no word of its own.
        assert!(!bases("読んでる").iter().any(|b| b == "読んで"));
        assert!(candidates("読んでる").len() < 40);
        let distance = |base| {
            candidates("行って")
                .iter()
                .find(|c| c.text == base)
                .unwrap()
                .distance
        };
        assert!(distance("行く") < distance("行う"));
        assert_eq!(classes("v5 adj-i"), V5 | ADJ);
        assert_eq!(classes("v5k-s vs-i"), V5 | VS);
        assert_eq!(classes("n"), 0);
    }
}
