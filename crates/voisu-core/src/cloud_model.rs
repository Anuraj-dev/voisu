//! The Cloud model choice and the Nari Labs failure categories, shared by the
//! Linux daemon, CLI and TUI and the desktop app so every surface stores the
//! same values and shows the same copy.

use serde::{Deserialize, Serialize};

use crate::{Provider, ProviderKeyStatus};

/// Which cloud pipeline transcribes a Recording under the Cloud engine.
/// Stored as `cloud_model = "accurate" | "instant"`; the stored values never
/// name a vendor, and a value Voisu cannot read means `Accurate`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CloudModel {
    /// Groq and Deepgram, reconciled, with Intent Reconstruction. Two keys.
    #[default]
    Accurate,
    /// Nari Labs alone: no Groq, Deepgram or Intent Reconstruction call. One key.
    Instant,
}

impl CloudModel {
    pub const ALL: [Self; 2] = [Self::Accurate, Self::Instant];

    /// The stored value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accurate => "accurate",
            Self::Instant => "instant",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Accurate => "Accurate",
            Self::Instant => "Instant",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            Self::Accurate => {
                "Groq + Deepgram, with Intent Reconstruction. Best accuracy. Two free keys."
            }
            Self::Instant => {
                "Nari Labs. Text in about 0.4 s. Misses more names and jargon. One key."
            }
        }
    }

    /// Reads a stored or typed value, in any letter case.
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|model| value.trim().eq_ignore_ascii_case(model.as_str()))
    }

    /// The Provider that runs alone, or `None` for Groq and Deepgram.
    pub fn single_provider(self) -> Option<Provider> {
        match self {
            Self::Accurate => None,
            Self::Instant => Some(Provider::Narilabs),
        }
    }
}

/// Shown when Instant is picked without a key.
pub const INSTANT_KEY_PROMPT: &str =
    "Instant needs a Nari Labs key. Get one at app.narilabs.com/keys";

/// Why a Nari Labs key check or an Instant Recording failed. Each category
/// has one key-check message and one runtime message; the runtime message is
/// the failed Recording's public error, so a surface that only sees that text
/// (history, overlay, status) recovers the category with
/// [`NarilabsFailure::from_runtime_message`]. There is no automatic fallback
/// to Accurate: switching is the user's choice.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NarilabsFailure {
    /// The key was refused (HTTP 401/403, `INVALID_API_KEY`).
    Rejected,
    /// The account is out of credits or quota (HTTP 402, a bare 429,
    /// `INSUFFICIENT_CREDITS`).
    NoCredits,
    /// Nari Labs could not be reached, timed out, throttled the session, or
    /// failed in some other way that retrying may fix.
    Unreachable,
}

impl NarilabsFailure {
    pub const ALL: [Self; 3] = [Self::Rejected, Self::NoCredits, Self::Unreachable];

    /// The answer to a live key check (`voisu key check narilabs`, the key
    /// prompt's check before switching to Instant).
    pub fn key_check_message(self) -> &'static str {
        match self {
            Self::Rejected => "Nari Labs refused this key.",
            Self::NoCredits => "This key has no credits left.",
            Self::Unreachable => "Couldn't reach Nari Labs. Try again.",
        }
    }

    /// The public error of an Instant Recording that failed this way.
    pub fn runtime_message(self) -> &'static str {
        match self {
            Self::Rejected => "Nari Labs refused your key. Replace it, or switch to Accurate.",
            Self::NoCredits => "Nari Labs credits ran out. Top up, or switch to Accurate.",
            Self::Unreachable => "Couldn't reach Nari Labs. Try again, or switch to Accurate.",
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
    fn cloud_model_values_round_trip_and_unknown_is_not_parsed() {
        for model in CloudModel::ALL {
            assert_eq!(CloudModel::parse(model.as_str()), Some(model));
            assert_eq!(
                serde_json::to_value(model).unwrap(),
                serde_json::Value::from(model.as_str())
            );
        }
        assert_eq!(CloudModel::parse(" INSTANT "), Some(CloudModel::Instant));
        assert_eq!(CloudModel::parse("narilabs"), None);
        assert_eq!(CloudModel::default(), CloudModel::Accurate);
        assert_eq!(CloudModel::Accurate.single_provider(), None);
        assert_eq!(
            CloudModel::Instant.single_provider(),
            Some(Provider::Narilabs)
        );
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
