//! The one-time Home notice that offers Nari Labs to people whose Cloud still
//! runs on Groq and Deepgram.
//!
//! It shows on the Cloud engine while no Nari Labs key is saved, until it is
//! answered. `↵` (add key) and `x` (dismiss) both create the marker file
//! `$XDG_STATE_HOME/voisu/nari-notice-done`, and it never shows again.

use std::path::{Path, PathBuf};

/// The keys of the Home line, [`voisu_core::NARILABS_OFFER`]: `↵` asks for the key, `x` dismisses the line.
pub const HOME_KEYS: &str = "↵ add key · x dismiss";

pub fn state_path() -> Option<PathBuf> {
    voisu_core::state_dir()
        .ok()
        .map(|dir| dir.join("nari-notice-done"))
}

/// Records the answer.
pub fn mark_done(path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, b"")
}

/// Whether the notice shows now. Without a state folder it never does: an
/// answer could not be kept. `has_key` costs a keyring lookup, so it is asked
/// last.
pub fn line_shows(path: Option<&Path>, cloud_engine: bool, has_key: impl FnOnce() -> bool) -> bool {
    cloud_engine && path.is_some_and(|path| !path.exists()) && !has_key()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_shows_only_to_cloud_users_without_the_key_who_have_not_answered() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("voisu").join("nari-notice-done");
        assert!(line_shows(Some(&path), true, || false));
        assert!(!line_shows(Some(&path), true, || true));
        assert!(!line_shows(Some(&path), false, || false));
        assert!(!line_shows(None, true, || false));

        mark_done(&path).expect("saved");
        mark_done(&path).expect("answering twice is harmless");
        assert!(!line_shows(Some(&path), true, || false));
    }
}
