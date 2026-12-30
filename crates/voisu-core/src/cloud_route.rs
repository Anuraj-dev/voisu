//! Which services transcribe a Cloud Recording, and the Nari Labs failure
//! categories. Shared by the Linux daemon, CLI and TUI and the desktop app so
//! every surface routes the same way and shows the same copy.

use serde::{Deserialize, Serialize};

use crate::{Provider, ProviderKeyStatus};

/// Who transcribes a Cloud Recording. The saved keys decide it; there is no
/// setting.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CloudRoute {
    /// No Nari Labs key: Groq and Deepgram, as before Nari Labs.
    #[default]
    GroqDeepgram,
    /// Nari Labs and Deepgram. Groq only settles their disagreements.
    NariDeepgram,
    /// A Nari Labs key and no usable Deepgram: Nari Labs alone, so people who
    /// only ever added that key keep dictating.
    NariAlone,
}

impl CloudRoute {
    /// `deepgram` is whether Deepgram has a key and is turned on.
    pub fn from_keys(narilabs: bool, deepgram: bool) -> Self {
        match (narilabs, deepgram) {
            (false, _) => Self::GroqDeepgram,
            (true, true) => Self::NariDeepgram,
            (true, false) => Self::NariAlone,
        }
    }

    /// The Provider beside Deepgram.
    pub fn partner(self) -> Provider {
        match self {
            Self::GroqDeepgram => Provider::Groq,
            Self::NariDeepgram | Self::NariAlone => Provider::Narilabs,
        }
    }

    /// Nari Labs transcribes with no second opinion.
    pub fn is_single(self) -> bool {
        self == Self::NariAlone
    }

    /// "Nari Labs + Deepgram", for status and doctor lines.
    pub fn label(self) -> &'static str {
        match self {
            Self::GroqDeepgram => "Groq + Deepgram",
            Self::NariDeepgram => "Nari Labs + Deepgram",
            Self::NariAlone => "Nari Labs",
        }
    }
}

/// Where a Nari Labs key comes from, shown while one is being asked for.
pub const NARILABS_KEY_PROMPT: &str = "Get a Nari Labs key at app.narilabs.com/keys";

/// The one-time Home notice to people whose Cloud still runs without it.
pub const NARILABS_OFFER: &str = "Cloud now makes fewer mistakes with a Nari Labs key.";

/// What the key buys, shown beside it wherever it is asked for.
pub const NARILABS_KEY_BENEFIT: &str =
    "Add it and Cloud switches to Nari Labs + Deepgram. $0.06 per audio hour.";

/// Why a Nari Labs key check or stream failed. Each category has one key-check
/// message and one runtime message; the runtime message is the public error of
/// a Recording Nari Labs lost alone, so a surface that only sees that text
/// (history, overlay, status) recovers the category with
/// [`NarilabsFailure::from_runtime_message`]. Beside Deepgram the Recording
/// still delivers Deepgram's text, and [`NarilabsFailure::fallback_message`]
/// says so.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NarilabsFailure {
    /// The key was refused (HTTP 401/403, `INVALID_API_KEY`).
    Rejected,
    /// The account is out of credits or quota (HTTP 402,
    /// `INSUFFICIENT_CREDITS`).
    NoCredits,
    /// Nari Labs could not be reached, timed out, throttled the session, or
    /// failed in some other way that retrying may fix.
    Unreachable,
}

impl NarilabsFailure {
    pub const ALL: [Self; 3] = [Self::Rejected, Self::NoCredits, Self::Unreachable];

    /// The answer to a live key check (`voisu key check narilabs`, the key
    /// prompts).
    pub fn key_check_message(self) -> &'static str {
        match self {
            Self::Rejected => "Nari Labs refused this key.",
            Self::NoCredits => "This key has no credits left.",
            Self::Unreachable => "Couldn't reach Nari Labs. Try again.",
        }
    }

    /// The public error of a Recording that failed this way.
    pub fn runtime_message(self) -> &'static str {
        match self {
            Self::Rejected => "Nari Labs refused your key. Replace it in Settings.",
            Self::NoCredits => "Nari Labs credits ran out. Top up at app.narilabs.com.",
            Self::Unreachable => "Couldn't reach Nari Labs. Try again.",
        }
    }

    /// Shown after a Recording that delivered Deepgram's text because Nari
    /// Labs failed this way.
    pub fn fallback_message(self) -> &'static str {
        match self {
            Self::Rejected => "Nari Labs refused your key, so Voisu used Deepgram alone.",
            Self::NoCredits => "Nari Labs credits ran out, so Voisu used Deepgram alone.",
            Self::Unreachable => "Couldn't reach Nari Labs, so Voisu used Deepgram alone.",
        }
    }

    /// The category of a failed Recording's public error, if it is one.
    pub fn from_runtime_message(message: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|failure| failure.runtime_message() == message)
    }

    /// The category of a key-check result; `None` for a valid key.
    pub fn from_key_status(status: ProviderKeyStatus) -> Option<Self> {
        match status {
            ProviderKeyStatus::Valid => None,
            ProviderKeyStatus::InvalidKey => Some(Self::Rejected),
            ProviderKeyStatus::QuotaExhausted => Some(Self::NoCredits),
            ProviderKeyStatus::RateLimited | ProviderKeyStatus::Unreachable => {
                Some(Self::Unreachable)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_keys_decide_who_transcribes() {
        for (narilabs, deepgram, route, partner) in [
            (false, true, CloudRoute::GroqDeepgram, Provider::Groq),
            (false, false, CloudRoute::GroqDeepgram, Provider::Groq),
            (true, true, CloudRoute::NariDeepgram, Provider::Narilabs),
            (true, false, CloudRoute::NariAlone, Provider::Narilabs),
        ] {
            assert_eq!(CloudRoute::from_keys(narilabs, deepgram), route);
            assert_eq!(route.partner(), partner);
        }
    }

    #[test]
    fn narilabs_failure_maps_key_status_and_recovers_from_its_runtime_message() {
        assert_eq!(
            NarilabsFailure::from_key_status(ProviderKeyStatus::Valid),
            None
        );
        for (status, failure) in [
            (ProviderKeyStatus::InvalidKey, NarilabsFailure::Rejected),
            (
                ProviderKeyStatus::QuotaExhausted,
                NarilabsFailure::NoCredits,
            ),
            (ProviderKeyStatus::RateLimited, NarilabsFailure::Unreachable),
            (ProviderKeyStatus::Unreachable, NarilabsFailure::Unreachable),
        ] {
            assert_eq!(NarilabsFailure::from_key_status(status), Some(failure));
        }
        for failure in NarilabsFailure::ALL {
            assert_eq!(
                NarilabsFailure::from_runtime_message(failure.runtime_message()),
                Some(failure)
            );
        }
        assert_eq!(
            NarilabsFailure::from_runtime_message("Groq or Deepgram couldn't give us text"),
            None
        );
    }
}
