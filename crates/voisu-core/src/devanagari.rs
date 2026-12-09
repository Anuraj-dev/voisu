//! Devanagari → romanized Hinglish, the way people type it in Latin script
//! ("चला दो पूरे workspace पे।" → "chala do poore workspace pe.").
//!
//! Transliteration, not translation: every Devanagari word becomes one Latin
//! word and everything outside the Devanagari block (Latin, digits, other
//! scripts such as Urdu) passes through byte for byte. Rule-based and
//! allocation-only; the only dictionaries are [`EXCEPTIONS`] and the English
//! loanwords in [`loanwords`].
//!
//! # Conventions
//!
//! - Schwa deletion: a word-final inherent `a` is dropped (करना → karna) and
//!   a medial one between a vowel-carrying consonant and a following
//!   consonant + vowel is dropped, scanning right to left (समझना → samajhna).
//! - `ा` is `aa` in a closed syllable (बात → baat) and `a` otherwise
//!   (दिखाओ → dikhao); `ी`/`ू` are `ee`/`oo` except word-final (पूरे → poore,
//!   भी → bhi).
//! - The first syllable's `a` before a vowelless `ह` is `e` (पहले → pehle,
//!   यह → yeh).
//! - A nasal is `n`, or `m` before a labial; a word-final `े` + nasal is
//!   `ein` (में → mein, जिसमें → jismein).
//! - A word holding `ॉ` or `ॅ` is an English loan: there `ै` is `a` and `फ`
//!   is `f` (लैपटॉप → laptop).
//! - A word spelled wholly as two or more English letter names is an
//!   acronym (एमबी → MB).
//! - `।`/`॥` → `.`, Devanagari digits → ASCII digits.

/// Very frequent words the rules get wrong, or where Hinglish typing has a
/// settled spelling the rules cannot reach. Keys use the anusvara (`ं`) for
/// any nasal and the combining nukta, which is what [`romanize_word`]
/// normalizes to before the lookup. Keep this list short: each entry earns
/// its place by frequency in dictation, not by completeness.
const EXCEPTIONS: &[(&str, &str)] = &[
    // Rules give `hun`, `nahin`.
    ("हूं", "hoon"),
    ("नहीं", "nahi"),
    ("नही", "nahi"),
    // `व` is `v` by rule; these function words are typed with `w`.
    ("वो", "wo"),
    ("वह", "woh"),
    ("वाला", "wala"),
    ("वाली", "wali"),
    ("वाले", "wale"),
    ("वहां", "wahan"),
    // Rules give the closed-syllable `aa` (`yahaan`).
    ("यहां", "yahan"),
    ("कहां", "kahan"),
    // Settled spellings: rules give `kyon`, `ham`, `kuchh`.
    ("क्यों", "kyun"),
    ("हम", "hum"),
    ("कुछ", "kuch"),
    // Hindi words that would otherwise read as acronyms (B V, B B, C T).
    ("बीवी", "biwi"),
    ("बीबी", "bibi"),
    ("सीटी", "seeti"),
    // Imperatives `piyo` (drink), `jiyo` (live): P O, G O.
    ("पीओ", "piyo"),
    ("जीओ", "jiyo"),
    // An English loan seen in real dictation whose spelling no rule recovers.
    ("चेंज", "change"),
];

/// English letter names as Devanagari spells them, for acronyms.
const LETTER_NAMES: &[(&str, char)] = &[
    ("ए", 'A'),
    ("बी", 'B'),
    ("सी", 'C'),
    ("डी", 'D'),
    ("ई", 'E'),
    ("एफ", 'F'),
    ("जी", 'G'),
    ("एच", 'H'),
    ("आई", 'I'),
    ("जे", 'J'),
    ("के", 'K'),
    ("एल", 'L'),
    ("एम", 'M'),
    ("एन", 'N'),
    ("ओ", 'O'),
    ("पी", 'P'),
    ("क्यू", 'Q'),
    ("आर", 'R'),
    ("एस", 'S'),
    ("टी", 'T'),
    ("यू", 'U'),
    ("वी", 'V'),
    ("डब्ल्यू", 'W'),
    ("एक्स", 'X'),
    ("वाई", 'Y'),
    ("ज़ेड", 'Z'),
    ("जेड", 'Z'),
];

mod loanwords;

const VIRAMA: char = '\u{094D}';
const NUKTA: char = '\u{093C}';

/// Romanize every Devanagari word in `text`. Text without Devanagari is
/// returned unchanged.
pub(crate) fn romanize_devanagari(text: &str) -> String {
    if !text.chars().any(is_devanagari) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if is_word_char(ch) || (is_joiner(ch) && !word.is_empty()) {
            word.push(ch);
            continue;
        }
        flush_word(&mut word, &mut out);
        match ch {
            '\u{0964}' | '\u{0965}' | '\u{0970}' => {
                // Hindi typing often spaces the danda off its word.
                while out.ends_with(' ') {
                    out.pop();
                }
                out.push('.');
                if chars
                    .peek()
                    .is_some_and(|next| next.is_alphanumeric() || is_word_char(*next))
                {
                    out.push(' ');
                }
            }
            '\u{0966}'..='\u{096F}' => {
                out.push(char::from(b'0' + (u32::from(ch) - 0x0966) as u8));
            }
            _ => out.push(ch),
        }
    }
    flush_word(&mut word, &mut out);
    out
}

fn is_devanagari(ch: char) -> bool {
    ('\u{0900}'..='\u{097F}').contains(&ch)
}

/// Letters and marks that make up a Devanagari word (not the danda, the
/// abbreviation sign, or digits).
fn is_word_char(ch: char) -> bool {
    is_devanagari(ch) && !matches!(ch, '\u{0964}'..='\u{096F}' | '\u{0970}')
}

fn is_joiner(ch: char) -> bool {
    matches!(ch, '\u{200C}' | '\u{200D}')
}

fn flush_word(word: &mut String, out: &mut String) {
    if !word.is_empty() {
        out.push_str(&romanize_word(word));
        word.clear();
    }
}

/// Anusvara for every nasal, combining nukta for every nukta letter, no
/// joiners: the form [`EXCEPTIONS`] and [`LETTER_NAMES`] are written in.
fn normalize(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    for ch in word.chars() {
        match ch {
            '\u{0900}' | '\u{0901}' => out.push('\u{0902}'),
            '\u{200C}' | '\u{200D}' => {}
            _ => match nukta_base(ch) {
                Some(base) => {
                    out.push(base);
                    out.push(NUKTA);
                }
                None => out.push(ch),
            },
        }
    }
    out
}

/// The base consonant of a precomposed nukta letter.
fn nukta_base(ch: char) -> Option<char> {
    Some(match ch {
        '\u{0958}' => 'क',
        '\u{0959}' => 'ख',
        '\u{095A}' => 'ग',
        '\u{095B}' => 'ज',
        '\u{095C}' => 'ड',
        '\u{095D}' => 'ढ',
        '\u{095E}' => 'फ',
        '\u{095F}' => 'य',
        '\u{0929}' => 'न',
        '\u{0931}' => 'र',
        '\u{0934}' => 'ळ',
        _ => return None,
    })
}

fn romanize_word(word: &str) -> String {
    let word = normalize(word);
    if let Some((_, latin)) = EXCEPTIONS.iter().find(|(key, _)| *key == word) {
        return (*latin).to_owned();
    }
    if let Some(latin) = loanwords::loanword(&word) {
        return latin;
    }
    if let Some(acronym) = letter_name_acronym(&word) {
        return acronym;
    }
    let mut units = parse(&word);
    delete_schwas(&mut units);
    render(&units)
}

/// `एमबी` → `MB`: the whole word splits into two or more letter names.
/// Iterative, so a long word cannot exhaust the stack: `next[pos]` is the
/// first letter name (in [`LETTER_NAMES`] order) that starts at `pos` and
/// leaves a remainder that also splits, which is the split a depth-first
/// search in that order would find.
fn letter_name_acronym(word: &str) -> Option<String> {
    let len = word.len();
    let mut next: Vec<Option<(usize, char)>> = vec![None; len + 1];
    let mut splits = vec![false; len + 1];
    splits[len] = true;
    for pos in (0..len).rev().filter(|&p| word.is_char_boundary(p)) {
        next[pos] = LETTER_NAMES.iter().find_map(|(name, letter)| {
            let end = pos + name.len();
            (word[pos..].starts_with(name) && splits[end]).then_some((end, *letter))
        });
        splits[pos] = next[pos].is_some();
    }
    let mut out = String::new();
    let mut pos = 0;
    while pos < len {
        let (end, letter) = next[pos]?;
        out.push(letter);
        pos = end;
    }
    (out.chars().count() >= 2).then_some(out)
}

// ─── Parsing ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Vowel {
    A,
    Aa,
    I,
    Ii,
    U,
    Uu,
    Ri,
    E,
    Ai,
    O,
    Au,
    /// `ॅ`/`ऍ`: only in English loans.
    CandraE,
    /// `ॉ`/`ऑ`: only in English loans.
    CandraO,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Slot {
    /// The inherent `a`, not yet decided.
    Schwa,
    /// The inherent `a`, dropped by schwa deletion.
    Deleted,
    /// An explicit virama: the consonant joins the next one.
    Virama,
    Matra(Vowel),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Consonant { base: char, nukta: bool, slot: Slot },
    Vowel(Vowel),
    Visarga,
    Om,
}

#[derive(Clone, Copy, Debug)]
struct Unit {
    kind: Kind,
    nasal: bool,
}

impl Unit {
    fn has_vowel(&self) -> bool {
        match self.kind {
            Kind::Consonant { slot, .. } => matches!(slot, Slot::Schwa | Slot::Matra(_)),
            Kind::Vowel(_) | Kind::Om => true,
            Kind::Visarga => false,
        }
    }

    fn consonant(&self) -> Option<(char, Slot)> {
        match self.kind {
            Kind::Consonant { base, slot, .. } => Some((base, slot)),
            _ => None,
        }
    }

    /// The vowel this unit ends in, if any.
    fn vowel(&self) -> Option<Vowel> {
        match self.kind {
            Kind::Consonant {
                slot: Slot::Schwa, ..
            } => Some(Vowel::A),
            Kind::Consonant {
                slot: Slot::Matra(v),
                ..
            }
            | Kind::Vowel(v) => Some(v),
            _ => None,
        }
    }
}

fn independent_vowel(ch: char) -> Option<Vowel> {
    Some(match ch {
        'ऄ' | 'अ' | '\u{0972}' => Vowel::A,
        'आ' => Vowel::Aa,
        'इ' => Vowel::I,
        'ई' => Vowel::Ii,
        'उ' => Vowel::U,
        'ऊ' => Vowel::Uu,
        'ऋ' | 'ॠ' | 'ऌ' | 'ॡ' => Vowel::Ri,
        'ऎ' | 'ए' => Vowel::E,
        'ऐ' => Vowel::Ai,
        'ऒ' | 'ओ' => Vowel::O,
        'औ' => Vowel::Au,
        'ऍ' => Vowel::CandraE,
        'ऑ' => Vowel::CandraO,
        _ => return None,
    })
}

fn matra(ch: char) -> Option<Vowel> {
    Some(match ch {
        'ा' => Vowel::Aa,
        'ि' => Vowel::I,
        'ी' => Vowel::Ii,
        'ु' => Vowel::U,
        'ू' => Vowel::Uu,
        'ृ' | 'ॄ' | '\u{0962}' | '\u{0963}' => Vowel::Ri,
        'ॆ' | 'े' => Vowel::E,
        'ै' => Vowel::Ai,
        'ॊ' | 'ो' => Vowel::O,
        'ौ' => Vowel::Au,
        'ॅ' => Vowel::CandraE,
        'ॉ' => Vowel::CandraO,
        _ => return None,
    })
}

fn is_consonant(ch: char) -> bool {
    ('\u{0915}'..='\u{0939}').contains(&ch)
}

/// Parse a normalized word into syllable units. Marks with nothing to attach
/// to (a stray matra or virama) are dropped rather than invented around.
fn parse(word: &str) -> Vec<Unit> {
    let mut units: Vec<Unit> = Vec::with_capacity(word.len() / 3);
    for ch in word.chars() {
        if is_consonant(ch) {
            units.push(Unit {
                kind: Kind::Consonant {
                    base: ch,
                    nukta: false,
                    slot: Slot::Schwa,
                },
                nasal: false,
            });
        } else if let Some(v) = independent_vowel(ch) {
            units.push(Unit {
                kind: Kind::Vowel(v),
                nasal: false,
            });
        } else if ch == 'ः' {
            units.push(Unit {
                kind: Kind::Visarga,
                nasal: false,
            });
        } else if ch == 'ॐ' {
            units.push(Unit {
                kind: Kind::Om,
                nasal: false,
            });
        } else if ch == 'ं' {
            if let Some(last) = units.last_mut() {
                last.nasal = true;
            }
        } else if let Some(Unit {
            kind: Kind::Consonant { nukta, slot, .. },
            ..
        }) = units.last_mut()
            && *slot == Slot::Schwa
        {
            if ch == NUKTA {
                *nukta = true;
            } else if ch == VIRAMA {
                *slot = Slot::Virama;
            } else if let Some(v) = matra(ch) {
                *slot = Slot::Matra(v);
            }
        }
    }
    units
}

// ─── Schwa deletion ──────────────────────────────────────────────────────────

/// Drop the inherent `a` Hindi does not pronounce. The final one goes unless
/// it is the word's only vowel or ends a cluster on `र`/`य`/`व` (मित्र →
/// mitra); a medial one goes in the context vowel · C · _ · C + vowel,
/// right to left so each decision sees the ones after it (समझना → samajhna,
/// not samjhana). A nasalized schwa is a real vowel and stays.
fn delete_schwas(units: &mut [Unit]) {
    let n = units.len();
    if n == 0 {
        return;
    }
    let others_have_vowel = units[..n - 1].iter().any(Unit::has_vowel);
    let ends_soft_cluster = n >= 2
        && matches!(units[n - 2].consonant(), Some((_, Slot::Virama)))
        && matches!(units[n - 1].consonant(), Some(('र' | 'य' | 'व', _)));
    if let Unit {
        kind: Kind::Consonant { slot, .. },
        nasal: false,
    } = &mut units[n - 1]
        && *slot == Slot::Schwa
        && others_have_vowel
        && !ends_soft_cluster
    {
        *slot = Slot::Deleted;
    }
    for k in (1..n.saturating_sub(1)).rev() {
        let deletable = units[k - 1].has_vowel()
            && units[k + 1].consonant().is_some()
            && units[k + 1].has_vowel();
        if let Unit {
            kind: Kind::Consonant { slot, .. },
            nasal: false,
        } = &mut units[k]
            && *slot == Slot::Schwa
            && deletable
        {
            *slot = Slot::Deleted;
        }
    }
}

// ─── Rendering ───────────────────────────────────────────────────────────────

fn consonant_latin(base: char, nukta: bool, loan: bool) -> &'static str {
    if nukta {
        match base {
            'ज' => return "z",
            'फ' => return "f",
            'ग' => return "gh",
            _ => {}
        }
    }
    match base {
        'क' => "k",
        'ख' => "kh",
        'ग' => "g",
        'घ' => "gh",
        'ङ' | 'ञ' | 'ण' | 'न' => "n",
        'च' => "ch",
        'छ' => "chh",
        'ज' => "j",
        'झ' => "jh",
        'ट' | 'त' => "t",
        'ठ' | 'थ' => "th",
        'ड' | 'द' => "d",
        'ढ' | 'ध' => "dh",
        'प' => "p",
        'फ' if loan => "f",
        'फ' => "ph",
        'ब' => "b",
        'भ' => "bh",
        'म' => "m",
        'य' => "y",
        'र' => "r",
        'ल' | 'ळ' => "l",
        'व' => "v",
        'श' | 'ष' => "sh",
        'स' => "s",
        'ह' => "h",
        _ => "",
    }
}

fn render(units: &[Unit]) -> String {
    let loan = units
        .iter()
        .any(|u| matches!(u.vowel(), Some(Vowel::CandraE | Vowel::CandraO)));
    let mut out = String::with_capacity(units.len() * 3);
    for (k, unit) in units.iter().enumerate() {
        let prev = k.checked_sub(1).map(|p| units[p]);
        let next = units.get(k + 1);
        match unit.kind {
            Kind::Consonant { base, nukta, slot } => {
                let prev_virama = prev
                    .and_then(|p| p.consonant())
                    .filter(|(_, s)| *s == Slot::Virama);
                let next_base = next.and_then(Unit::consonant).map(|(b, _)| b);
                let latin = match (base, slot, next_base, prev_virama) {
                    // अच्छा → accha, बच्चा → baccha.
                    ('च', Slot::Virama, Some('च' | 'छ'), _) => "c",
                    ('छ', _, _, Some(('च', _))) => "ch",
                    // ज्ञ → gy (ज्ञान → gyan).
                    ('ज', Slot::Virama, Some('ञ'), _) => "g",
                    ('ञ', _, _, Some(('ज', _))) => "y",
                    _ => consonant_latin(base, nukta, loan),
                };
                out.push_str(latin);
                match slot {
                    Slot::Schwa => out.push_str(if eh_before(units, k) { "e" } else { "a" }),
                    Slot::Matra(v) => push_vowel(&mut out, v, units, k, loan),
                    Slot::Deleted | Slot::Virama => {}
                }
            }
            Kind::Vowel(Vowel::A) => out.push_str(if eh_before(units, k) { "e" } else { "a" }),
            Kind::Vowel(Vowel::Aa) => out.push_str("aa"),
            // गए → gaye, लिए → liye, जाएगा → jayega; हुए stays hue.
            Kind::Vowel(Vowel::E)
                if prev
                    .and_then(|p| p.vowel())
                    .is_some_and(|v| matches!(v, Vowel::A | Vowel::Aa | Vowel::I | Vowel::Ii)) =>
            {
                out.push('y');
                push_vowel(&mut out, Vowel::E, units, k, loan);
            }
            Kind::Vowel(v) => push_vowel(&mut out, v, units, k, loan),
            Kind::Visarga => out.push('h'),
            Kind::Om => out.push_str("om"),
        }
        if unit.nasal {
            let labial = next
                .and_then(Unit::consonant)
                .is_some_and(|(b, _)| matches!(b, 'प' | 'फ' | 'ब' | 'भ' | 'म'));
            out.push(if labial { 'm' } else { 'n' });
        }
    }
    out
}

/// First-syllable `a` before a vowelless `ह` is typed `e`: पहले → pehle,
/// कहना → kehna, यह → yeh. Later syllables keep `a` (सुबह → subah).
fn eh_before(units: &[Unit], k: usize) -> bool {
    k == 0
        && units
            .get(1)
            .and_then(Unit::consonant)
            .is_some_and(|(b, s)| b == 'ह' && matches!(s, Slot::Deleted | Slot::Virama))
}

fn push_vowel(out: &mut String, v: Vowel, units: &[Unit], k: usize, loan: bool) {
    let last = k + 1 == units.len();
    let nasal = units[k].nasal;
    let text = match v {
        Vowel::A => "a",
        Vowel::Aa => {
            // Closed syllable (बात, बाज़ार, हां) → aa; open (करना, दिखाओ) → a.
            let closed = nasal
                || units.get(k + 1).is_some_and(|u| {
                    matches!(u.consonant(), Some((_, Slot::Deleted | Slot::Virama)))
                });
            if closed { "aa" } else { "a" }
        }
        Vowel::I => "i",
        Vowel::Ii if last => "i",
        Vowel::Ii => "ee",
        Vowel::U => "u",
        Vowel::Uu if last => "u",
        Vowel::Uu => "oo",
        Vowel::Ri => "ri",
        // में → mein, करें → karein.
        Vowel::E if nasal && last => "ei",
        Vowel::E | Vowel::CandraE => "e",
        Vowel::Ai if loan => "a",
        Vowel::Ai => "ai",
        Vowel::O | Vowel::CandraO => "o",
        Vowel::Au => "au",
    };
    out.push_str(text);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(text: &str) -> String {
        romanize_devanagari(text)
    }

    #[test]
    fn real_host_examples_romanize() {
        assert_eq!(
            r("अभी पूछ मत करना पहले डीप दिखाओ"),
            "abhi poochh mat karna pehle deep dikhao"
        );
        assert_eq!(r("restart कर दो।"), "restart kar do.");
        assert_eq!(
            r("Cargo test चला दो पूरे workspace पे।"),
            "Cargo test chala do poore workspace pe."
        );
        assert_eq!(
            r("दैनियन को बोल लोगे ग्रॉक का एंड पॉइंट चेंज हो गया है"),
            "dainiyan ko bol loge grok ka end point change ho gaya hai"
        );
        assert_eq!(
            r("लैपटॉप में 16 जीबी है, जिसमें 8151 एमबी"),
            "laptop mein 16 GB hai, jismein 8151 MB"
        );
    }

    #[test]
    fn latin_and_other_scripts_pass_through_untouched() {
        for text in [
            "",
            "Ship the release on Friday.",
            "naïve café — 3.14",
            "یہ اردو ہے",
            "  spaced   out  ",
        ] {
            assert_eq!(r(text), text);
        }
    }

    #[test]
    fn schwa_deletion() {
        assert_eq!(r("करना"), "karna");
        assert_eq!(r("कर"), "kar");
        assert_eq!(r("समझना"), "samajhna");
        assert_eq!(r("समझ"), "samajh");
        assert_eq!(r("बदलना"), "badalna");
        assert_eq!(r("निकलना"), "nikalna");
        assert_eq!(r("अपना"), "apna");
        assert_eq!(r("समय"), "samay");
        assert_eq!(r("कमल"), "kamal");
        assert_eq!(r("जिसमें"), "jismein");
        // A one-consonant word keeps its only vowel.
        assert_eq!(r("न"), "na");
        // A cluster ending on र keeps the final a; others drop it.
        assert_eq!(r("मित्र"), "mitra");
        assert_eq!(r("टेस्ट"), "test");
    }

    #[test]
    fn long_vowels_follow_syllable_shape() {
        assert_eq!(r("बात"), "baat");
        assert_eq!(r("काम"), "kaam");
        assert_eq!(r("आज"), "aaj");
        assert_eq!(r("आदमी"), "aadmi");
        assert_eq!(r("बाज़ार"), "bazaar");
        assert_eq!(r("जाना"), "jana");
        assert_eq!(r("दिखाओ"), "dikhao");
        assert_eq!(r("ठीक"), "theek");
        assert_eq!(r("भी"), "bhi");
        assert_eq!(r("पूरे"), "poore");
        assert_eq!(r("आलू"), "aalu");
    }

    #[test]
    fn first_syllable_a_before_vowelless_h_is_e() {
        assert_eq!(r("पहले"), "pehle");
        assert_eq!(r("कहना"), "kehna");
        assert_eq!(r("रहना"), "rehna");
        assert_eq!(r("यह"), "yeh");
        assert_eq!(r("मेहनत"), "mehnat");
        assert_eq!(r("महनत"), "mehnat");
        assert_eq!(r("बहुत"), "bahut");
        assert_eq!(r("सुबह"), "subah");
        assert_eq!(r("तरह"), "tarah");
    }

    #[test]
    fn nasals() {
        assert_eq!(r("में"), "mein");
        assert_eq!(r("हैं"), "hain");
        assert_eq!(r("मैं"), "main");
        assert_eq!(r("हाँ"), "haan");
        assert_eq!(r("हां"), "haan");
        assert_eq!(r("करें"), "karein");
        assert_eq!(r("संबंध"), "sambandh");
        assert_eq!(r("हिंदी"), "hindi");
        assert_eq!(r("क्योंकि"), "kyonki");
    }

    #[test]
    fn nukta_conjuncts_and_vowel_glides() {
        assert_eq!(r("ज़रा"), "zara");
        assert_eq!(r("\u{095B}रा"), "zara");
        assert_eq!(r("फ़र्क"), "fark");
        assert_eq!(r("लड़का"), "ladka");
        assert_eq!(r("ग़लत"), "ghalat");
        assert_eq!(r("क्या"), "kya");
        assert_eq!(r("ज़्यादा"), "zyada");
        assert_eq!(r("अच्छा"), "accha");
        assert_eq!(r("बच्चा"), "baccha");
        assert_eq!(r("ज्ञान"), "gyaan");
        assert_eq!(r("कृपया"), "kripya");
        assert_eq!(r("चाहिए"), "chahiye");
        assert_eq!(r("इसलिए"), "isliye");
        assert_eq!(r("गए"), "gaye");
        assert_eq!(r("जाएगा"), "jayega");
        assert_eq!(r("हुए"), "hue");
        assert_eq!(r("भाई"), "bhai");
        assert_eq!(r("और"), "aur");
    }

    #[test]
    fn english_loans_and_acronyms() {
        assert_eq!(r("लैपटॉप"), "laptop");
        assert_eq!(r("ऑफ"), "of");
        assert_eq!(r("एमबी"), "MB");
        assert_eq!(r("जीएसटी"), "GST");
        assert_eq!(r("एपीआई"), "API");
        assert_eq!(r("टीवी"), "TV");
        // One letter name alone is a word.
        assert_eq!(r("के"), "ke");
        assert_eq!(r("जी"), "ji");
        // Hindi words spelled like letter names are not acronyms.
        assert_eq!(r("बीवी"), "biwi");
        assert_eq!(r("सीटी"), "seeti");
        assert_eq!(r("पानी पीओ"), "pani piyo");
        assert_eq!(r("जीओ"), "jiyo");
        // A long run of letter names splits without recursion.
        assert_eq!(r(&"एमबी".repeat(5_000)), "MB".repeat(5_000));
    }

    #[test]
    fn english_loanwords_keep_their_english_spelling() {
        assert_eq!(r("फ़ाइल"), "file");
        assert_eq!(r("फाइल"), "file");
        assert_eq!(r("सर्वर"), "server");
        assert_eq!(r("रीस्टार्ट"), "restart");
        assert_eq!(r("कोड"), "code");
        assert_eq!(r("मैसेज"), "message");
        assert_eq!(r("मॉडल"), "model");
        assert_eq!(r("मोडल"), "model");
        assert_eq!(r("रिलीज"), "release");
        // A `्स` plural adds `s` to the stem.
        assert_eq!(r("क्लिप्स"), "clips");
        assert_eq!(r("नोट्स"), "notes");
        assert_eq!(r("सेटिंग्स"), "settings");
        // A Hindi word that differs only by a nukta letter stays Hindi.
        assert_eq!(r("मोड़"), "mod");
        // In a sentence, around Hindi and Latin words.
        assert_eq!(
            r("सर्वर रीस्टार्ट कर दो, फिर logs चेक करना।"),
            "server restart kar do, phir logs check karna."
        );
    }

    #[test]
    fn exceptions_cover_frequent_misses() {
        assert_eq!(r("हूँ"), "hoon");
        assert_eq!(r("हूं"), "hoon");
        assert_eq!(r("नहीं"), "nahi");
        assert_eq!(r("वो"), "wo");
        assert_eq!(r("यहाँ"), "yahan");
        assert_eq!(r("क्यों"), "kyun");
        assert_eq!(r("हम"), "hum");
        // Frequent words the rules already get right stay out of the table.
        assert_eq!(r("है"), "hai");
        assert_eq!(r("ये"), "ye");
        assert_eq!(r("पे"), "pe");
        assert_eq!(r("को"), "ko");
    }

    #[test]
    fn exception_and_letter_keys_are_normalized() {
        for (key, _) in EXCEPTIONS {
            assert_eq!(normalize(key), *key, "{key}");
        }
        for (key, _) in LETTER_NAMES {
            assert_eq!(normalize(key), *key, "{key}");
        }
    }

    #[test]
    fn danda_digits_and_spacing() {
        assert_eq!(r("कर दो ।"), "kar do.");
        assert_eq!(r("हो गया।अब चलो"), "ho gaya. ab chalo");
        assert_eq!(r("काम हो गया॥"), "kaam ho gaya.");
        assert_eq!(r("१८०४ रुपये"), "1804 rupye");
        assert_eq!(r("ठीक है, ok?"), "theek hai, ok?");
    }

    #[test]
    fn odd_input_never_panics() {
        for text in ["ा", "्", "ंं", "क्", "\u{200D}क", "ॐ", "दुःख", "ॠ"]
        {
            let _ = r(text);
        }
        assert_eq!(r("दुःख"), "duhkh");
        assert_eq!(r("ॐ"), "om");
    }
}
