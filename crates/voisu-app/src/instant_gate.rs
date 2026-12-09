//! The rule behind every switch to the Instant Cloud model: it commits only
//! once a Nari Labs key passes a live check. The CLI, the TUI and Setup all
//! ask this module, so they refuse the same way with the same words.

use voisu_core::{Credential, KeyDiagnosis, NarilabsFailure, Provider, SecretStore};

use crate::setup::KeyValidator;

/// Said when a locked keyring kept the stored key from being checked.
const KEYRING_LOCKED: &str =
    "Voisu can't read your Nari Labs key right now. Check that your keyring is unlocked.";

/// Said when a broken override variable shadows the stored key.
const OVERRIDE_INVALID: &str = "VOISU_NARILABS_API_KEY is set but empty or malformed, so Voisu can't use your Nari Labs key. \
     Unset or fix it.";

/// What a stored Nari Labs key says about switching to Instant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoredKey {
    /// A key is stored and passed the live check.
    Passes,
    /// Nothing is stored, so the caller must ask for a key.
    Missing,
    /// A key may be stored but could not be read (a locked keyring, a broken
    /// override): not the same as no key, so asking for one would be wrong.
    /// Carries what to tell the person.
    Unreadable(&'static str),
    /// A key is stored and failed the live check.
    Fails(NarilabsFailure),
}

/// The failure a live check of `credential` found, or `None` when it passes.
pub fn check(validator: &mut dyn KeyValidator, credential: &Credential) -> Option<NarilabsFailure> {
    NarilabsFailure::from_key_status(validator.validate(Provider::Narilabs, credential))
}

/// Checks the stored Nari Labs key, if any.
pub fn check_stored(store: &mut dyn SecretStore, validator: &mut dyn KeyValidator) -> StoredKey {
    match store.diagnose(Provider::Narilabs) {
        KeyDiagnosis::Found { credential, .. } => match check(validator, &credential) {
            None => StoredKey::Passes,
            Some(failure) => StoredKey::Fails(failure),
        },
        // `Unavailable` and `ToolMissing` only come back once the plaintext
        // fallback has no key either, so with no keyring there is no key.
        KeyDiagnosis::Absent | KeyDiagnosis::Unavailable | KeyDiagnosis::ToolMissing => {
            StoredKey::Missing
        }
        KeyDiagnosis::Locked => StoredKey::Unreadable(KEYRING_LOCKED),
        KeyDiagnosis::EnvOverrideInvalid => StoredKey::Unreadable(OVERRIDE_INVALID),
    }
}

#[cfg(test)]
mod tests {
    use voisu_core::{BoundaryError, KeyLocation, ProviderKeyStatus};

    use super::*;

    /// A keyring that gives its one answer.
    struct Store(Option<KeyDiagnosis>);

    impl SecretStore for Store {
        fn replace(&mut self, _: Provider, _: Credential) -> Result<(), BoundaryError> {
            unreachable!("the gate never writes a key")
        }
        fn load(&mut self, _: Provider) -> Result<Credential, BoundaryError> {
            unreachable!("diagnose decides")
        }
        fn diagnose(&mut self, _: Provider) -> KeyDiagnosis {
            self.0.take().unwrap()
        }
    }

    struct Validator(Option<ProviderKeyStatus>);

    impl KeyValidator for Validator {
        fn validate(&mut self, provider: Provider, _: &Credential) -> ProviderKeyStatus {
            assert_eq!(provider, Provider::Narilabs);
            self.0.take().expect("no key, so nothing to check")
        }
    }

    fn found() -> KeyDiagnosis {
        KeyDiagnosis::Found {
            location: KeyLocation::Keyring,
            credential: Credential::new("k".to_owned()).unwrap(),
        }
    }

    #[test]
    fn a_stored_key_decides_by_its_live_check() {
        for (status, expected) in [
            (ProviderKeyStatus::Valid, StoredKey::Passes),
            (
                ProviderKeyStatus::InvalidKey,
                StoredKey::Fails(NarilabsFailure::Rejected),
            ),
            (
                ProviderKeyStatus::QuotaExhausted,
                StoredKey::Fails(NarilabsFailure::NoCredits),
            ),
            (
                ProviderKeyStatus::Unreachable,
                StoredKey::Fails(NarilabsFailure::Unreachable),
            ),
        ] {
            let checked = check_stored(&mut Store(Some(found())), &mut Validator(Some(status)));
            assert_eq!(checked, expected);
        }
    }

    /// Nothing is checked without a key. No keyring at all means no key; a
    /// locked one or a broken override may hide one, and says so.
    #[test]
    fn a_missing_key_and_an_unreadable_one_are_told_apart() {
        for diagnosis in [
            KeyDiagnosis::Absent,
            KeyDiagnosis::Unavailable,
            KeyDiagnosis::ToolMissing,
        ] {
            let checked = check_stored(&mut Store(Some(diagnosis)), &mut Validator(None));
            assert_eq!(checked, StoredKey::Missing);
        }
        let locked = check_stored(&mut Store(Some(KeyDiagnosis::Locked)), &mut Validator(None));
        assert_eq!(locked, StoredKey::Unreadable(KEYRING_LOCKED));
        let StoredKey::Unreadable(message) = check_stored(
            &mut Store(Some(KeyDiagnosis::EnvOverrideInvalid)),
            &mut Validator(None),
        ) else {
            panic!("a broken override is unreadable");
        };
        assert!(message.contains("VOISU_NARILABS_API_KEY"), "{message}");
    }
}
