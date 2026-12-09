//! The small non-secret settings file. API keys never go here: they live in
//! Credential Manager (see `platform::secrets`).

use std::fs;
use std::io;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
pub use voisu_core::CloudModel;
use voisu_core::Tone;
use voisu_core::local_tier::LocalModel;

use crate::trigger_key::TriggerChord;

/// Where the user put the recording Overlay: the pill centre as fractions
/// (0.0–1.0) of the work area of whichever monitor it shows on. A value out
/// of range, not a number or missing a coordinate does not deserialize, so
/// the setting reads as `None`: the default bottom-centre.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawPosition")]
pub struct OverlayPosition {
    pub x: f64,
    pub y: f64,
}

impl OverlayPosition {
    /// `None` unless both values are finite and within 0.0–1.0.
    pub fn new(x: f64, y: f64) -> Option<Self> {
        let usable = |v: f64| (0.0..=1.0).contains(&v);
        (usable(x) && usable(y)).then_some(Self { x, y })
    }
}

#[derive(Deserialize)]
struct RawPosition {
    x: f64,
    y: f64,
}

impl TryFrom<RawPosition> for OverlayPosition {
    type Error = &'static str;

    fn try_from(raw: RawPosition) -> Result<Self, Self::Error> {
        Self::new(raw.x, raw.y).ok_or("overlay position outside 0.0-1.0")
    }
}

/// How long the microphone stays open between Recordings (Windows). Ready,
/// a press records at once and keeps the half second before it; closed, it
/// opens on the press, which takes about 0.8 s.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeepMicReady {
    /// Opened at app start and kept open.
    #[default]
    WhileRunning,
    /// Kept open for five minutes after each Recording.
    ForFiveMinutes,
    /// Opened on each press, as before this setting existed.
    Off,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "snake_case")]
pub struct Settings {
    /// Start at login is switched on once, after the first successful setup.
    /// Later the user's own choice (stored by Windows in HKCU Run) wins, so a
    /// re-save never re-enables what they turned off.
    pub autostart_default_applied: bool,
    /// The Trigger Key, in its written form (`Ctrl+Win`). A value that does
    /// not parse or is not one of this platform's presets falls back to the
    /// default: Ctrl+Win, or Ctrl+Option on a Mac.
    #[serde(deserialize_with = "lenient_trigger_key")]
    pub hotkey: TriggerChord,
    /// Paste the Transcript into the focused app. Off, it only goes to the
    /// clipboard and Last transcript.
    #[serde(deserialize_with = "lenient_on")]
    pub auto_paste: bool,
    /// None is the default spot: centred, 96.4 % of the way down.
    /// Junk reads as None.
    #[serde(deserialize_with = "lenient")]
    pub overlay_position: Option<OverlayPosition>,
    /// The user's boost words, normalized (see `vocabulary::normalize`).
    #[serde(deserialize_with = "lenient_terms")]
    pub boost_words: Vec<String>,
    /// Formal keeps full words; informal turns chat phrases into
    /// abbreviations like btw and drops the final full stop. Read as each
    /// Recording starts; anything unknown is formal.
    #[serde(deserialize_with = "lenient")]
    pub tone: Tone,
    /// Ask once for a GitHub star after steady use (see `star_prompt`).
    /// Off stops the banner and the notification, never the Settings card.
    #[serde(deserialize_with = "lenient_on")]
    pub star_prompt: bool,
    /// The version whose What's new the user last saw (or that Setup
    /// finished on). The window shows the notes again once the running
    /// version differs. None before any; junk reads as None.
    #[serde(deserialize_with = "lenient")]
    pub seen_version: Option<String>,
    /// Keep microphone ready. Files from before it, and values this version
    /// does not know, read as while Voisu is running.
    #[serde(deserialize_with = "lenient")]
    pub keep_mic_ready: KeepMicReady,
    /// Cloud (the default) or opt-in Local mode (Windows only, ADR 0014).
    /// Anything unknown reads as Cloud. Not written while Cloud, so a Cloud
    /// user's file is unchanged.
    #[serde(deserialize_with = "lenient", skip_serializing_if = "Mode::is_cloud")]
    pub mode: Mode,
    /// The Local model tier: `auto` (the default) runs Accurate on a GPU and
    /// Fast on the CPU; `accurate` or `fast` pins one, as on Linux. Anything
    /// unknown reads as `auto`, which is not written.
    #[serde(
        deserialize_with = "lenient_local_model",
        serialize_with = "local_model_value",
        skip_serializing_if = "is_auto"
    )]
    pub local_model: LocalModel,
    /// Which cloud model Cloud mode uses: Accurate (Groq and Deepgram,
    /// reconciled) or Instant (Nari Labs alone). Read as each Recording
    /// starts. Anything unknown reads as Accurate, which is not written.
    #[serde(deserialize_with = "lenient", skip_serializing_if = "is_accurate")]
    pub cloud_model: CloudModel,
}

fn is_auto(model: &LocalModel) -> bool {
    *model == LocalModel::Auto
}

/// [`lenient`] for the Local tier, read in any case as on Linux.
fn lenient_local_model<'de, D: Deserializer<'de>>(deserializer: D) -> Result<LocalModel, D::Error> {
    let value = value(deserializer)?;
    Ok(value
        .as_str()
        .and_then(LocalModel::from_value)
        .unwrap_or_default())
}

fn local_model_value<S: serde::Serializer>(
    model: &LocalModel,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(model.as_str())
}

/// Where a Recording is transcribed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Deepgram and Groq with the user's keys.
    #[default]
    Cloud,
    /// On this PC with the downloaded whisper.cpp model.
    Local,
}

impl Mode {
    fn is_cloud(&self) -> bool {
        *self == Self::Cloud
    }

    /// The mode a Recording uses here: Local exists only on Windows, so a
    /// settings file carried to a Mac still dictates with Cloud.
    pub fn effective(self) -> Self {
        if cfg!(windows) { self } else { Self::Cloud }
    }
}

fn is_accurate(model: &CloudModel) -> bool {
    *model == CloudModel::Accurate
}

/// A field with a value this version does not understand (a size a later
/// release added, a hand edit) falls back to its default instead of
/// discarding every other setting with it.
fn lenient<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = value(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

/// One field's JSON, or `null` when it is valid JSON that still does not
/// parse as a value: a number out of range like `1e400` fails while it is
/// read, before any fallback could see it. Taken raw first, so only this
/// field drops back to its default. Malformed JSON still fails the file.
fn value<'de, D: Deserializer<'de>>(deserializer: D) -> Result<serde_json::Value, D::Error> {
    let raw = Box::<serde_json::value::RawValue>::deserialize(deserializer)?;
    Ok(serde_json::from_str(raw.get()).unwrap_or_default())
}

/// [`lenient`] for a word list: a stray non-string entry is dropped on its
/// own, so it cannot erase the rest of the list on the next save.
fn lenient_terms<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let value = value(deserializer)?;
    let terms = value.as_array().map(|items| {
        items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect()
    });
    Ok(terms.unwrap_or_default())
}

/// [`lenient`] for the Trigger Key, logged so a hand edit that fell back is
/// visible in the local log.
fn lenient_trigger_key<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<TriggerChord, D::Error> {
    let value = value(deserializer)?;
    Ok(
        serde_json::from_value(value.clone()).unwrap_or_else(|error| {
            tracing::warn!(%value, %error, "Trigger Key setting not usable; using Ctrl+Win");
            TriggerChord::default()
        }),
    )
}

/// [`lenient`] for a toggle whose default is on.
fn lenient_on<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    let value = value(deserializer)?;
    Ok(value.as_bool().unwrap_or(true))
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            autostart_default_applied: false,
            hotkey: TriggerChord::default(),
            auto_paste: true,
            overlay_position: None,
            boost_words: vec!["Voisu".to_owned()],
            tone: Tone::Formal,
            star_prompt: true,
            seen_version: None,
            keep_mic_ready: KeepMicReady::WhileRunning,
            mode: Mode::Cloud,
            local_model: LocalModel::Auto,
            cloud_model: CloudModel::Accurate,
        }
    }
}

impl Settings {
    /// Recordings run Instant: Cloud is in effect and Instant is chosen.
    pub fn runs_instant(&self) -> bool {
        self.mode.effective() == Mode::Cloud && self.cloud_model == CloudModel::Instant
    }

    /// Loads settings; a missing or unreadable file yields defaults, because
    /// nothing in it is worth refusing to start over.
    pub fn load(path: &Path) -> Self {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                tracing::warn!(%error, "settings file unreadable; using defaults");
                Self::default()
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                tracing::warn!(%error, "settings file could not be read; using defaults");
                Self::default()
            }
        }
    }

    /// Writes atomically (temp file + rename) so a crash mid-write never
    /// leaves a truncated file behind.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let dir = path
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "settings path"))?;
        fs::create_dir_all(dir)?;
        let json = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        let temp = path.with_extension("json.tmp");
        fs::write(&temp, json)?;
        fs::rename(&temp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_loads_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            Settings::load(&dir.path().join("settings.json")),
            Settings::default()
        );
    }

    #[test]
    fn save_creates_the_directory_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Voisu").join("settings.json");
        let settings = Settings {
            autostart_default_applied: true,
            ..Settings::default()
        };
        settings.save(&path).unwrap();
        assert_eq!(Settings::load(&path), settings);
        assert!(!path.with_extension("json.tmp").exists());
    }

    #[test]
    fn corrupt_file_loads_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, b"{not json").unwrap();
        assert_eq!(Settings::load(&path), Settings::default());
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, br#"{"autostart_default_applied":true,"future":1}"#).unwrap();
        assert!(Settings::load(&path).autostart_default_applied);
    }

    #[test]
    fn file_from_before_the_hotkey_field_gets_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, br#"{"autostart_default_applied": true}"#).unwrap();
        let settings = Settings::load(&path);
        assert!(settings.autostart_default_applied);
        assert_eq!(settings.hotkey, TriggerChord::default());
    }

    #[test]
    fn a_chosen_trigger_key_round_trips_in_its_written_form() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        // Ctrl+` on Windows, Option+Cmd on a Mac.
        let chosen = crate::trigger_key::presets()[1].chord;
        let settings = Settings {
            hotkey: chosen,
            ..Settings::default()
        };
        settings.save(&path).unwrap();
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains(&format!(r#""hotkey": "{chosen}""#)), "{json}");
        assert_eq!(Settings::load(&path), settings);
    }

    #[test]
    fn an_unusable_trigger_key_falls_back_to_the_default_alone() {
        for value in [r#""Ctrl+Hyper""#, r#""Win""#, r#""Ctrl+C""#, "7", "null"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.json");
            let json = format!(r#"{{"auto_paste": false, "hotkey": {value}}}"#);
            fs::write(&path, json).unwrap();
            let settings = Settings::load(&path);
            assert_eq!(settings.hotkey, TriggerChord::default(), "{value}");
            assert!(!settings.auto_paste, "{value} wiped another setting");
        }
    }

    #[test]
    fn every_preset_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        for preset in crate::trigger_key::presets() {
            let settings = Settings {
                hotkey: preset.chord,
                ..Settings::default()
            };
            settings.save(&path).unwrap();
            assert_eq!(Settings::load(&path), settings, "{}", preset.name);
        }
    }

    #[test]
    fn a_custom_chord_saved_by_v0_68_or_v0_69_loads_as_the_default() {
        // The removed Custom… recorder could store any allowed chord.
        let mut values = vec![
            "Ctrl+Shift",
            "Right Alt",
            "F13",
            "Alt+Shift+F12",
            "Ctrl+Alt+R",
        ];
        // Ctrl+Alt is Ctrl+Option, the default preset, on a Mac.
        if cfg!(not(target_os = "macos")) {
            values.push("Ctrl+Alt");
        }
        for value in values {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.json");
            let json = format!(
                r#"{{"autostart_default_applied": true, "hotkey": "{value}", "boost_words": ["Voisu"]}}"#
            );
            fs::write(&path, json).unwrap();
            let settings = Settings::load(&path);
            assert_eq!(settings.hotkey, TriggerChord::default(), "{value}");
            assert!(settings.autostart_default_applied, "{value}");
            assert_eq!(settings.boost_words, ["Voisu"], "{value}");
        }
    }

    #[test]
    fn defaults_paste_automatically_boosting_voisu() {
        let settings = Settings::default();
        assert!(settings.auto_paste);
        assert_eq!(settings.boost_words, ["Voisu"]);
        assert_eq!(settings.tone, Tone::Formal);
        assert!(settings.star_prompt);
    }

    #[test]
    fn the_star_prompt_switch_round_trips_and_a_mistyped_value_is_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let off = Settings {
            star_prompt: false,
            ..Settings::default()
        };
        off.save(&path).unwrap();
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains(r#""star_prompt": false"#)
        );
        assert_eq!(Settings::load(&path), off);
        fs::write(&path, br#"{"star_prompt": "no"}"#).unwrap();
        assert!(Settings::load(&path).star_prompt);
    }

    #[test]
    fn file_from_before_the_preferences_keeps_its_values_and_gets_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            br#"{"autostart_default_applied": true, "hotkey": "Ctrl+Win"}"#,
        )
        .unwrap();
        assert_eq!(
            Settings::load(&path),
            Settings {
                autostart_default_applied: true,
                ..Settings::default()
            }
        );
    }

    #[test]
    fn preferences_round_trip_in_snake_case() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let settings = Settings {
            auto_paste: false,
            boost_words: vec!["Voisu".to_owned(), "Tauri".to_owned()],
            tone: Tone::Informal,
            ..Settings::default()
        };
        settings.save(&path).unwrap();
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains(r#""tone": "informal""#), "{json}");
        assert!(json.contains(r#""auto_paste": false"#), "{json}");
        assert_eq!(Settings::load(&path), settings);
    }

    #[test]
    fn an_unknown_or_mistyped_preference_falls_back_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            br#"{"autostart_default_applied": true, "auto_paste": "yes",
                 "boost_words": ["Voisu"], "tone": "casual"}"#,
        )
        .unwrap();
        let settings = Settings::load(&path);
        assert!(settings.autostart_default_applied);
        assert!(settings.auto_paste, "a mistyped toggle keeps its default");
        assert_eq!(settings.boost_words, ["Voisu"]);
        assert_eq!(settings.tone, Tone::Formal, "an unknown tone is formal");
    }

    #[test]
    fn a_file_with_the_removed_overlay_size_still_loads_and_drops_it() {
        // The Small / Medium / Large setting is gone; the pill is one size.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            br#"{"autostart_default_applied": true, "overlay_size": "large",
                 "overlay_position": {"x": 0.25, "y": 0.5}, "tone": "informal"}"#,
        )
        .unwrap();
        let settings = Settings::load(&path);
        assert_eq!(
            settings,
            Settings {
                autostart_default_applied: true,
                overlay_position: OverlayPosition::new(0.25, 0.5),
                tone: Tone::Informal,
                ..Settings::default()
            }
        );
        settings.save(&path).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("overlay_size"));
    }

    #[test]
    fn a_stray_boost_word_entry_drops_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, br#"{"boost_words": ["Voisu", 5, null, "Tauri"]}"#).unwrap();
        assert_eq!(Settings::load(&path).boost_words, ["Voisu", "Tauri"]);
        fs::write(&path, br#"{"boost_words": "Voisu"}"#).unwrap();
        assert!(Settings::load(&path).boost_words.is_empty());
    }

    #[test]
    fn an_overlay_position_round_trips_as_fractions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let moved = Settings {
            overlay_position: OverlayPosition::new(0.25, 1.0),
            ..Settings::default()
        };
        assert!(moved.overlay_position.is_some());
        moved.save(&path).unwrap();
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains(r#""x": 0.25"#), "{json}");
        assert!(json.contains(r#""y": 1.0"#), "{json}");
        assert_eq!(Settings::load(&path), moved);

        // The default writes null and reads back as the default.
        Settings::default().save(&path).unwrap();
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains(r#""overlay_position": null"#), "{json}");
        assert_eq!(Settings::load(&path).overlay_position, None);
    }

    #[test]
    fn a_missing_or_unusable_overlay_position_is_the_default_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        for value in [
            // A file from before the field.
            "",
            r#", "overlay_position": null"#,
            r#", "overlay_position": "top""#,
            r#", "overlay_position": {"x": 0.5}"#,
            r#", "overlay_position": {"x": "0.5", "y": 0.5}"#,
            r#", "overlay_position": {"x": 1.5, "y": 0.5}"#,
            r#", "overlay_position": {"x": 0.5, "y": -0.1}"#,
            // Out of f64 range: serde_json refuses it while reading.
            r#", "overlay_position": {"x": 1e400}"#,
            r#", "overlay_position": {"x": 1e400, "y": 0.5}"#,
        ] {
            let json = format!(r#"{{"auto_paste": false{value}}}"#);
            fs::write(&path, &json).unwrap();
            let settings = Settings::load(&path);
            assert_eq!(settings.overlay_position, None, "{json}");
            assert!(!settings.auto_paste, "{json} wiped another setting");
        }
        // Extra keys inside the object are ignored like any unknown key.
        fs::write(&path, br#"{"overlay_position": {"x": 0, "y": 1, "z": 3}}"#).unwrap();
        assert_eq!(
            Settings::load(&path).overlay_position,
            OverlayPosition::new(0.0, 1.0)
        );
    }

    #[test]
    fn a_nan_or_infinite_overlay_position_is_never_stored_or_loaded() {
        for (x, y) in [
            (f64::NAN, 0.5),
            (0.5, f64::NAN),
            (f64::INFINITY, 0.5),
            (0.5, f64::NEG_INFINITY),
        ] {
            assert_eq!(OverlayPosition::new(x, y), None, "{x} {y}");
        }
        // JSON has no NaN: serde_json writes it as null, which loads as the
        // default rather than failing the whole file.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let nan = Settings {
            overlay_position: Some(OverlayPosition {
                x: f64::NAN,
                y: 0.5,
            }),
            auto_paste: false,
            ..Settings::default()
        };
        nan.save(&path).unwrap();
        let settings = Settings::load(&path);
        assert_eq!(settings.overlay_position, None);
        assert!(!settings.auto_paste);
    }

    #[test]
    fn the_seen_version_round_trips_and_junk_reads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let seen = Settings {
            seen_version: Some("0.78.0".to_owned()),
            ..Settings::default()
        };
        seen.save(&path).unwrap();
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains(r#""seen_version": "0.78.0""#)
        );
        assert_eq!(Settings::load(&path), seen);

        // A file from before the field, and hand-edited junk, keep every
        // other setting.
        for value in [
            "",
            r#", "seen_version": 5"#,
            r#", "seen_version": {}"#,
            r#", "seen_version": null"#,
        ] {
            let json = format!(r#"{{"auto_paste": false{value}}}"#);
            fs::write(&path, &json).unwrap();
            let settings = Settings::load(&path);
            assert_eq!(settings.seen_version, None, "{json}");
            assert!(!settings.auto_paste, "{json} wiped another setting");
        }
    }

    #[test]
    fn keep_mic_ready_defaults_to_while_running_for_old_and_mistyped_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        assert_eq!(
            Settings::default().keep_mic_ready,
            KeepMicReady::WhileRunning
        );
        fs::write(&path, br#"{"hotkey": "Ctrl+Win", "tone": "informal"}"#).unwrap();
        let old = Settings::load(&path);
        assert_eq!(old.keep_mic_ready, KeepMicReady::WhileRunning);
        assert_eq!(old.tone, Tone::Informal);
        fs::write(
            &path,
            br#"{"keep_mic_ready": "always", "tone": "informal"}"#,
        )
        .unwrap();
        let mistyped = Settings::load(&path);
        assert_eq!(mistyped.keep_mic_ready, KeepMicReady::WhileRunning);
        assert_eq!(
            mistyped.tone,
            Tone::Informal,
            "only the bad field falls back"
        );
    }

    #[test]
    fn every_keep_mic_ready_choice_round_trips_in_snake_case() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        for (choice, written) in [
            (KeepMicReady::WhileRunning, "while_running"),
            (KeepMicReady::ForFiveMinutes, "for_five_minutes"),
            (KeepMicReady::Off, "off"),
        ] {
            let settings = Settings {
                keep_mic_ready: choice,
                ..Settings::default()
            };
            settings.save(&path).unwrap();
            let json = fs::read_to_string(&path).unwrap();
            assert!(
                json.contains(&format!(r#""keep_mic_ready": "{written}""#)),
                "{json}"
            );
            assert_eq!(Settings::load(&path), settings);
        }
    }

    #[test]
    fn mode_is_cloud_unless_local_was_chosen_and_cloud_is_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        Settings::default().save(&path).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("mode"));
        for value in ["", r#", "mode": "gpu""#, r#", "mode": 3"#] {
            let json = format!(r#"{{"auto_paste": false{value}}}"#);
            fs::write(&path, &json).unwrap();
            let settings = Settings::load(&path);
            assert_eq!(settings.mode, Mode::Cloud, "{json}");
            assert!(!settings.auto_paste, "{json} wiped another setting");
        }
        let local = Settings {
            mode: Mode::Local,
            ..Settings::default()
        };
        local.save(&path).unwrap();
        assert_eq!(Settings::load(&path), local);
        let expected = if cfg!(windows) {
            Mode::Local
        } else {
            Mode::Cloud
        };
        assert_eq!(Mode::Local.effective(), expected);
    }

    #[test]
    fn cloud_model_is_accurate_unless_instant_was_chosen_and_accurate_is_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        Settings::default().save(&path).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("cloud_model"));
        for value in ["", r#", "cloud_model": "turbo""#, r#", "cloud_model": 1"#] {
            let json = format!(r#"{{"auto_paste": false{value}}}"#);
            fs::write(&path, &json).unwrap();
            let settings = Settings::load(&path);
            assert_eq!(settings.cloud_model, CloudModel::Accurate, "{json}");
            assert!(!settings.auto_paste, "{json} wiped another setting");
        }
        let instant = Settings {
            cloud_model: CloudModel::Instant,
            ..Settings::default()
        };
        instant.save(&path).unwrap();
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains(r#""cloud_model": "instant""#)
        );
        assert_eq!(Settings::load(&path), instant);
    }

    #[test]
    fn the_local_tier_round_trips_and_anything_else_reads_as_auto() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        Settings::default().save(&path).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("local_model"));
        for model in [LocalModel::Accurate, LocalModel::Fast] {
            let settings = Settings {
                local_model: model,
                ..Settings::default()
            };
            settings.save(&path).unwrap();
            let written = fs::read_to_string(&path).unwrap();
            assert!(
                written.contains(&format!(r#""local_model": "{}""#, model.as_str())),
                "{written}"
            );
            assert_eq!(Settings::load(&path), settings);
        }
        for (value, expected) in [
            (r#""Accurate""#, LocalModel::Accurate),
            (r#""large""#, LocalModel::Auto),
            ("7", LocalModel::Auto),
            ("null", LocalModel::Auto),
        ] {
            let json = format!(r#"{{"auto_paste": false, "local_model": {value}}}"#);
            fs::write(&path, &json).unwrap();
            let settings = Settings::load(&path);
            assert_eq!(settings.local_model, expected, "{json}");
            assert!(!settings.auto_paste, "{json} wiped another setting");
        }
    }
}
