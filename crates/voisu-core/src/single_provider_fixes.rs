//! Deterministic fixes for a provider that transcribes alone (Nari Labs, the
//! Instant Cloud model), applied to its validated Transcript before local formatting.
//! Groq and Deepgram output never passes through here.
//!
//! Order: romanize Devanagari first, then spelled digits, then (in the
//! caller) the shared local formatting. Romanizing first turns `।` into `.`
//! and Devanagari digits into ASCII, so the digit pass and the formatter's
//! sentence casing and punctuation see one script. Spelled digits run before
//! the formatter's number grammar, which would otherwise take the first
//! `point` of a version (`zero point six three point zero` → `0.63 point
//! zero`).

use crate::devanagari::romanize_devanagari;
use crate::dictation_grammar::apply_spelled_digit_runs;

/// Romanize Devanagari Hinglish and turn spelled digit strings into digits.
/// Pure and allocation-only; Latin text without spelled digit runs comes back
/// unchanged.
#[must_use]
pub fn apply_single_provider_fixes(text: &str) -> String {
    apply_spelled_digit_runs(&romanize_devanagari(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn romanizes_then_converts_digits() {
        assert_eq!(
            apply_single_provider_fixes("version zero point six three point zero चला दो।"),
            "version 0.63.0 chala do."
        );
        assert_eq!(
            apply_single_provider_fixes("लैपटॉप में one eight zero four एमबी है"),
            "laptop mein 1804 MB hai"
        );
    }

    #[test]
    fn plain_english_is_unchanged() {
        let text = "Ship the release on Friday, one or two people.";
        assert_eq!(apply_single_provider_fixes(text), text);
    }
}
