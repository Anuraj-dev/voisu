//! The one-time Home notice that introduces the Instant Cloud model.
//!
//! It shows to people on the Cloud engine with the Accurate Cloud model, who
//! have not yet answered it. `↵` (set up) and `x` (dismiss) both create the
//! marker file `$XDG_STATE_HOME/voisu/instant-notice-done`, and it never shows
//! again. People on Local, and people already on Instant, never see it.

use std::path::{Path, PathBuf};

use crate::config::CloudModel;

/// The TUI Home line, before its keys.
pub const HOME_LINE: &str = "New: Instant cloud model, about 3x faster with one Nari Labs key.";

/// Its keys: `↵` sets Instant up, `x` dismisses the line.
pub const HOME_KEYS: &str = "↵ set up · x dismiss";

pub fn state_path() -> Option<PathBuf> {
    voisu_core::state_dir()
        .ok()
        .map(|dir| dir.join("instant-notice-done"))
}

/// Records the answer.
pub fn mark_done(path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, b"")
}

/// Whether the Home notice shows now: Cloud engine, Accurate model, no
/// marker. Without a state folder it never does: an answer could not be kept.
pub fn line_shows(path: Option<&Path>, cloud_engine: bool, model: CloudModel) -> bool {
    cloud_engine && model == CloudModel::Accurate && path.is_some_and(|path| !path.exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_shows_only_to_cloud_accurate_users_who_have_not_answered() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("voisu").join("instant-notice-done");
        assert!(line_shows(Some(&path), true, CloudModel::Accurate));
        assert!(!line_shows(Some(&path), true, CloudModel::Instant));
        assert!(!line_shows(Some(&path), false, CloudModel::Accurate));
        assert!(!line_shows(None, true, CloudModel::Accurate));

        mark_done(&path).expect("saved");
        mark_done(&path).expect("answering twice is harmless");
        assert!(!line_shows(Some(&path), true, CloudModel::Accurate));
    }
}
