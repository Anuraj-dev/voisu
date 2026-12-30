//! Which services transcribe Cloud Recordings, read from the saved keys. The
//! daemon, `voisu doctor` and the TUI all ask this module.

use voisu_core::{CloudRoute, Provider, SecretStore};

/// A key that cannot be read counts as missing, so a locked keyring leaves
/// the Groq + Deepgram route to report it.
pub fn from_saved_keys(store: &mut dyn SecretStore, deepgram_on: bool) -> CloudRoute {
    if store.load(Provider::Narilabs).is_err() {
        return CloudRoute::GroqDeepgram;
    }
    CloudRoute::from_keys(true, deepgram_on && store.load(Provider::Deepgram).is_ok())
}
