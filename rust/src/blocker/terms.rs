//! Derive blocking terms from property values, alike for indexed entities
//! and for the queries run against them.
use any_ascii::any_ascii;
use std::collections::BTreeSet;
use xxhash_rust::xxh3::xxh3_64;

/// How a property value is read. Terms of one kind are also scored as one
/// category of evidence, so the kind travels in the top bits of each term.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Kind {
    Name = 0,
    /// Any value compared as a code: identifiers, phone numbers, email
    /// addresses, URLs and IP addresses.
    Identifier = 1,
    Date = 2,
    Address = 3,
}

impl Kind {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "name" => Some(Self::Name),
            "identifier" => Some(Self::Identifier),
            "date" => Some(Self::Date),
            "address" => Some(Self::Address),
            _ => None,
        }
    }
}

/// Keeps equal texts with different meanings apart, such as a name token
/// and an address word.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[repr(u8)]
enum Namespace {
    Token,
    Fingerprint,
    Skeleton,
    SkeletonPair,
    Identifier,
    Date,
    Address,
}

impl Namespace {
    fn kind(self) -> Kind {
        match self {
            Self::Identifier => Kind::Identifier,
            Self::Date => Kind::Date,
            Self::Address => Kind::Address,
            _ => Kind::Name,
        }
    }
}

pub(super) const KIND_SHIFT: u32 = 62;
const LONGEST_TOKEN: usize = 64;
const FINGERPRINT: std::ops::Range<usize> = 4..300;
const PAIRED_SKELETONS: std::ops::RangeInclusive<usize> = 2..=8;

/// Append the terms of one property value. The caller removes duplicates
/// across the values of an entity.
pub fn terms(kind: Kind, value: &str, out: &mut Vec<u64>) {
    texts(kind, value, &mut |namespace, text| {
        out.push(term(namespace, text));
    });
}

// The namespace is hashed with the text. As a hash seed it made short
// terms of neighbouring namespaces collide.
fn term(namespace: Namespace, text: &str) -> u64 {
    let bytes = text.as_bytes();
    let mut buf = [0u8; 128];
    let hash = if bytes.len() < buf.len() {
        buf[0] = namespace as u8;
        buf[1..=bytes.len()].copy_from_slice(bytes);
        xxh3_64(&buf[..=bytes.len()])
    } else {
        let mut long = Vec::with_capacity(bytes.len() + 1);
        long.push(namespace as u8);
        long.extend_from_slice(bytes);
        xxh3_64(&long)
    };
    (hash & (u64::MAX >> 2)) | ((namespace.kind() as u64) << KIND_SHIFT)
}

fn texts(kind: Kind, value: &str, emit: &mut impl FnMut(Namespace, &str)) {
    match kind {
        Kind::Name => name(value, emit),
        Kind::Identifier => {
            let code = identifier(value);
            if code.len() >= 3 {
                emit(Namespace::Identifier, &code);
            }
        }
        Kind::Date => {
            if value.len() >= 10 && value.is_char_boundary(10) {
                emit(Namespace::Date, &value[..10]);
            }
        }
        Kind::Address => {
            let mut words = Vec::new();
            ascii_tokens(&any_ascii(value), &mut words);
            for word in words.iter().filter(|w| w.len() >= 3) {
                emit(Namespace::Address, word);
            }
        }
    }
}

fn name(value: &str, emit: &mut impl FnMut(Namespace, &str)) {
    let lower: String = value
        .to_lowercase()
        .chars()
        .filter(|c| !is_apostrophe(*c))
        .collect();
    // ASCII forms of all tokens: the base of every term that spans scripts.
    let mut ascii: Vec<String> = Vec::new();
    for raw in lower.split(is_sep).filter(|raw| !raw.is_empty()) {
        if raw.is_ascii() {
            if raw.len() > LONGEST_TOKEN {
                continue;
            }
            if raw.len() >= 3 {
                emit(Namespace::Token, raw);
            }
            ascii.push(raw.to_owned());
            continue;
        }
        let literal: String = raw.chars().filter(|c| c.is_alphanumeric()).collect();
        let chars = literal.chars().count();
        if chars == 0 || chars > LONGEST_TOKEN {
            continue;
        }
        // Two characters are a whole word in scripts such as Han.
        if chars >= 2 {
            emit(Namespace::Token, &literal);
        }
        let start = ascii.len();
        ascii_tokens(&any_ascii(raw), &mut ascii);
        for token in ascii[start..].iter().filter(|t| t.len() >= 3) {
            emit(Namespace::Token, token);
        }
    }
    let unique: BTreeSet<&str> = ascii.iter().map(String::as_str).collect();
    let fingerprint = join(unique.iter().copied());
    if FINGERPRINT.contains(&fingerprint.len()) {
        emit(Namespace::Fingerprint, &fingerprint);
    }
    let mut skeletons = BTreeSet::new();
    for token in unique {
        if token.len() >= 3 && token.bytes().all(|b| b.is_ascii_alphabetic()) {
            let skeleton = skeleton(token);
            if skeleton.len() >= 2 {
                emit(Namespace::Skeleton, &skeleton);
                skeletons.insert(skeleton);
            }
        }
    }
    if PAIRED_SKELETONS.contains(&skeletons.len()) {
        for (i, a) in skeletons.iter().enumerate() {
            for b in skeletons.iter().skip(i + 1) {
                emit(Namespace::SkeletonPair, &join([a.as_str(), b.as_str()]));
            }
        }
    }
}

fn identifier(value: &str) -> String {
    let rest = value.split_once("://").map_or(value, |(_, rest)| rest);
    let rest = match rest.get(..4) {
        Some(prefix) if prefix.eq_ignore_ascii_case("www.") => &rest[4..],
        _ => rest,
    };
    rest.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

fn is_sep(c: char) -> bool {
    if c.is_alphanumeric() {
        return false;
    }
    // Vowel signs, viramas and combining accents are not alphanumeric but
    // belong to the word, so only whitespace and punctuation split a name.
    let u = c as u32;
    c.is_whitespace()
        || u < 0x300
        || (0x2000..=0x206F).contains(&u)
        || (0x3000..=0x303F).contains(&u)
        || (0xFF00..=0xFF0F).contains(&u)
        || (0xFE30..=0xFE6F).contains(&u)
        || matches!(
            u,
            0x55A..=0x55F
                | 0x589
                | 0x58A
                | 0x5BE
                | 0x5C0
                | 0x5C3
                | 0x5F3
                | 0x5F4
                | 0x60C
                | 0x61B
                | 0x61F
                | 0x66A..=0x66D
                | 0x6D4
                | 0x964
                | 0x965
                | 0x30FB
                | 0x30A0
                | 0xFF1A..=0xFF20
                | 0xFF3B..=0xFF40
                | 0xFF5B..=0xFF65
        )
}

/// Apostrophes and transliterated soft signs join a word rather than split it.
fn is_apostrophe(c: char) -> bool {
    matches!(
        c,
        '\'' | '`' | '\u{2018}' | '\u{2019}' | '\u{02B9}'..='\u{02BC}' | '\u{02BF}'
    )
}

// Transliteration writes soft and hard signs as quotes; those are dropped
// from the word instead of splitting it.
fn ascii_tokens(text: &str, out: &mut Vec<String>) {
    for part in text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '\'' | '"' | '`')))
    {
        let token: String = part
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if !token.is_empty() {
            out.push(token);
        }
    }
}

/// The consonants of a token, so that spellings which differ in vowels or
/// doubled letters agree.
fn skeleton(token: &str) -> String {
    let mut out = String::with_capacity(token.len());
    let mut last = '\0';
    for c in token.chars() {
        if matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'y' | 'w') || c == last {
            continue;
        }
        out.push(c);
        last = c;
    }
    out
}

fn join<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for (i, part) in parts.into_iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn derived(kind: Kind, value: &str, wanted: Namespace) -> Vec<String> {
        let mut out = Vec::new();
        texts(kind, value, &mut |namespace, text| {
            if namespace == wanted {
                out.push(text.to_owned());
            }
        });
        out.sort();
        out.dedup();
        out
    }

    const NINE: &str = "alpha bravo charlie delta echo foxtrot golf hotel india";

    #[test]
    fn name_yields_its_words_and_their_ascii_forms() {
        let cases: &[(&str, &[&str])] = &[
            ("John Smith", &["john", "smith"]),
            ("Madonna", &["madonna"]),
            ("Li Wu", &[]),
            ("O'Brien d’Arcy", &["darcy", "obrien"]),
            (
                "Müller-Lüdenscheidt, Dr.",
                &["ludenscheidt", "lüdenscheidt", "muller", "müller"],
            ),
            ("A.B. Holdings 3000 (UK) Ltd.", &["3000", "holdings", "ltd"]),
            (
                "Владимир Путин",
                &["putin", "vladimir", "владимир", "путин"],
            ),
            ("Ольга", &["olga", "ольга"]),
            ("محمد علي", &["mhmd", "علي", "محمد"]),
            ("习近平", &["xijinping", "习近平"]),
            ("東京・大阪", &["daban", "dongjing", "大阪", "東京"]),
            ("नरेन्द्र मोदी", &["modi", "nrendr", "नरेनदर", "मोदी"]),
            ("Jose\u{301}", &["jose"]),
            (
                NINE,
                &[
                    "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel",
                    "india",
                ],
            ),
            (&"x".repeat(65), &[]),
        ];
        for (name, expected) in cases {
            assert_eq!(
                derived(Kind::Name, name, Namespace::Token),
                *expected,
                "{name}"
            );
        }
    }

    #[test]
    fn name_yields_one_fingerprint_of_its_sorted_ascii_words() {
        let long: Vec<String> = (0..50).map(|i| format!("word{i:02}")).collect();
        let long = long.join(" ");
        let cases: &[(&str, &[&str])] = &[
            ("John Smith", &["john smith"]),
            ("SMITH, John", &["john smith"]),
            ("John John Smith", &["john smith"]),
            ("Li Wu", &["li wu"]),
            ("Li", &[]),
            ("Müller-Lüdenscheidt, Dr.", &["dr ludenscheidt muller"]),
            (
                "A.B. Holdings 3000 (UK) Ltd.",
                &["3000 a b holdings ltd uk"],
            ),
            ("Путин Владимир", &["putin vladimir"]),
            ("محمد علي", &["ly mhmd"]),
            ("习近平", &["xijinping"]),
            ("नरेन्द्र मोदी", &["modi nrendr"]),
            (NINE, &[NINE]),
            (&long, &[]),
        ];
        for (name, expected) in cases {
            assert_eq!(
                derived(Kind::Name, name, Namespace::Fingerprint),
                *expected,
                "{name}"
            );
        }
    }

    #[test]
    fn name_yields_the_consonant_skeleton_of_each_alphabetic_word() {
        let cases: &[(&str, &[&str])] = &[
            ("John Smith", &["jhn", "smth"]),
            ("Jon Smyth", &["jn", "smth"]),
            ("Madonna", &["mdn"]),
            ("Li Wu", &[]),
            ("Aya Iowa", &[]),
            ("O'Brien d’Arcy", &["brn", "drc"]),
            ("Müller-Lüdenscheidt, Dr.", &["ldnschdt", "mlr"]),
            ("A.B. Holdings 3000 (UK) Ltd.", &["hldngs", "ltd"]),
            ("Владимир Путин", &["ptn", "vldmr"]),
            ("محمد علي", &["mhmd"]),
            ("习近平", &["xjnpng"]),
            ("नरेन्द्र मोदी", &["md", "nrndr"]),
        ];
        for (name, expected) in cases {
            assert_eq!(
                derived(Kind::Name, name, Namespace::Skeleton),
                *expected,
                "{name}"
            );
        }
    }

    #[test]
    fn name_of_two_to_eight_skeletons_yields_their_sorted_pairs() {
        let eight = NINE.strip_suffix(" india").unwrap();
        let cases: &[(&str, usize, &[&str])] = &[
            ("Madonna", 0, &[]),
            ("Smith, John", 1, &["jhn smth"]),
            ("محمد علي", 0, &[]),
            (
                "Vladimir Vladimirovich Putin",
                3,
                &["ptn vldmr", "ptn vldmrvch"],
            ),
            (eight, 28, &["brv ch", "htl lph"]),
            (NINE, 0, &[]),
        ];
        for (name, count, some) in cases {
            let pairs = derived(Kind::Name, name, Namespace::SkeletonPair);
            assert_eq!(pairs.len(), *count, "{name}");
            for pair in *some {
                assert!(pairs.iter().any(|p| p == pair), "{name}: {pair}");
            }
        }
    }

    #[test]
    fn identifier_is_its_letters_and_digits_in_uppercase() {
        let cases: &[(&str, &[&str])] = &[
            ("pl-000098/23", &["PL00009823"]),
            ("PL 000098 23", &["PL00009823"]),
            ("ab", &[]),
            ("--", &[]),
            ("ИНН 7707083893", &["7707083893"]),
            ("+49 (30) 123-456", &["4930123456"]),
            ("Jane.Doe@Example.com", &["JANEDOEEXAMPLECOM"]),
            ("https://www.Example.com/about/", &["EXAMPLECOMABOUT"]),
            ("http://example.com/about", &["EXAMPLECOMABOUT"]),
            ("WWW.example.com", &["EXAMPLECOM"]),
            ("192.168.0.1", &["19216801"]),
        ];
        for (value, expected) in cases {
            assert_eq!(
                derived(Kind::Identifier, value, Namespace::Identifier),
                *expected,
                "{value}"
            );
        }
    }

    #[test]
    fn date_yields_its_full_day() {
        let cases: &[(&str, &[&str])] = &[
            ("2001-02-01", &["2001-02-01"]),
            ("2001-02-01T12:30:00", &["2001-02-01"]),
            ("2001-02", &[]),
            ("2001", &[]),
            ("", &[]),
        ];
        for (value, expected) in cases {
            assert_eq!(
                derived(Kind::Date, value, Namespace::Date),
                *expected,
                "{value}"
            );
        }
    }

    #[test]
    fn address_yields_its_ascii_words_of_three_or_more_characters() {
        let cases: &[(&str, &[&str])] = &[
            ("12 Main St., Springfield", &["main", "springfield"]),
            ("ул. Тверская, д. 7, Москва", &["moskva", "tverskaya"]),
            (
                "Hauptstraße 5, 10115 Berlin",
                &["10115", "berlin", "hauptstrasse"],
            ),
            ("7", &[]),
        ];
        for (value, expected) in cases {
            assert_eq!(
                derived(Kind::Address, value, Namespace::Address),
                *expected,
                "{value}"
            );
        }
    }

    #[test]
    fn term_differs_by_namespace_and_carries_its_kind_in_the_top_bits() {
        let all = [
            Namespace::Token,
            Namespace::Fingerprint,
            Namespace::Skeleton,
            Namespace::SkeletonPair,
            Namespace::Identifier,
            Namespace::Date,
            Namespace::Address,
        ];
        let mut seen = BTreeSet::new();
        for namespace in all {
            for text in ["ab", "berlin", &"long".repeat(40)] {
                let hash = term(namespace, text);
                assert_eq!((hash >> KIND_SHIFT) as u8, namespace.kind() as u8);
                assert_eq!(hash, term(namespace, text));
                assert!(seen.insert(hash), "{namespace:?} {text}");
            }
        }
    }

    #[test]
    fn terms_of_one_value_carry_the_kind_it_was_read_as() {
        for (kind, value) in [
            (Kind::Name, "John Smith"),
            (Kind::Identifier, "pl-000098/23"),
            (Kind::Date, "2001-02-01"),
            (Kind::Address, "12 Main St., Springfield"),
        ] {
            let mut out = Vec::new();
            terms(kind, value, &mut out);
            assert!(!out.is_empty());
            assert!(out.iter().all(|t| (t >> KIND_SHIFT) as u8 == kind as u8));
        }
    }
}
