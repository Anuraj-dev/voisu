use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::Value;

pub const BEGIN_MARKER: &str = "-- BEGIN VOISU MANAGED TRIGGER";
pub const END_MARKER: &str = "-- END VOISU MANAGED TRIGGER";
pub const VOISU_TOGGLE_COMMAND: &str = "voisu toggle";
pub const VOISU_TRIGGER_DESCRIPTION: &str = "Voisu dictation";
pub const RECOVERY_COMMAND: &str = "voisu setup";
const CAPS_NONE: &str = "caps:none";
const BOTH_CAPSLOCK_CANCEL: &str = "shift:both_capslock_cancel";

/// A key chord that is safe for the daemon to emit after it has verified the
/// corresponding Hyprland binding. This is data only: no Lua or shell text is
/// ever executed by the paste path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PasteShortcut {
    pub binding: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PasteBehavior {
    /// The known Omarchy helper chooses a different application shortcut for a
    /// terminal. Immediately before emit, the daemon reads the focused window
    /// tags and presses `terminal` or `normal` itself.
    OmarchyUniversal {
        normal: PasteShortcut,
        terminal: PasteShortcut,
    },
    /// A literal `o.bind` dispatcher selected by the user. The command remains
    /// owned by Hyprland; Voisu only emits the verified binding key.
    Simple,
    /// No paste bind exists in the user's config (non-Omarchy setups such as
    /// end-4 dots-hyprland), so Voisu presses the standard chords itself:
    /// `terminal` when the focused window is a terminal, else `normal`.
    StandardChords {
        normal: PasteShortcut,
        terminal: PasteShortcut,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedPasteAction {
    pub shortcut: PasteShortcut,
    pub description: String,
    pub live_binding_identity: String,
    pub behavior: PasteBehavior,
    pub kind: PasteBindKind,
}

/// How Hyprland runs the verified paste bind.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PasteBindKind {
    /// A Lua callback (`__lua`, or `function: 0x…` on Hyprland 0.57). The
    /// command is the bind's source third argument: a string literal, or
    /// `<Lua dispatcher>` for the verified Omarchy helper.
    Lua { command: String },
    /// An `exec` bind; its identity is the command itself.
    Exec,
    /// No bind: the [`PasteBehavior::StandardChords`] fallback. Nothing in the
    /// user's config can change under it, so its identity is a constant.
    Generic,
}

const GENERIC_PASTE_IDENTITY: &str = "voisu:standard-paste";

impl VerifiedPasteAction {
    /// The fallback Paste Action used on a Hyprland Lua session whose config
    /// has no paste bind: Ctrl+V, or Ctrl+Shift+V in a terminal.
    pub fn standard_chords() -> Self {
        let chord = |binding: &str| PasteShortcut {
            binding: binding.to_owned(),
        };
        Self {
            shortcut: chord("CTRL + V"),
            description: "Standard paste".to_owned(),
            live_binding_identity: GENERIC_PASTE_IDENTITY.to_owned(),
            behavior: PasteBehavior::StandardChords {
                normal: chord("CTRL + V"),
                terminal: chord("CTRL + SHIFT + V"),
            },
            kind: PasteBindKind::Generic,
        }
    }

    /// Which paste path is active, for setup, doctor and the daemon log.
    pub fn path_label(&self) -> String {
        match &self.behavior {
            PasteBehavior::OmarchyUniversal { .. } => {
                format!("Omarchy Universal paste ({})", self.shortcut.binding)
            }
            PasteBehavior::Simple => self.shortcut.binding.clone(),
            PasteBehavior::StandardChords { .. } => {
                "standard Ctrl+V (Ctrl+Shift+V in terminals)".to_owned()
            }
        }
    }

    /// Whether `live` is still the same paste bind. A Lua callback's
    /// identity is the id Hyprland gives it (`"94"`, or on 0.57
    /// `"function: 0x…#94"`), and every config reload renumbers it, so for two
    /// Lua binds the identity is not compared; their source command is. An
    /// `exec` identity is the command itself and is compared exactly.
    pub fn is_same_binding(&self, live: &Self) -> bool {
        let identity_matches = matches!(self.kind, PasteBindKind::Lua { .. })
            || self.live_binding_identity == live.live_binding_identity;
        self.kind == live.kind
            && identity_matches
            && self.shortcut == live.shortcut
            && self.description == live.description
            && self.behavior == live.behavior
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TriggerKey {
    pub label: &'static str,
    pub code: &'static str,
}

pub const CAPS_LOCK: TriggerKey = TriggerKey {
    label: "Caps Lock",
    code: "code:66",
};

pub const RIGHT_ALT: TriggerKey = TriggerKey {
    label: "Right Alt",
    code: "code:108",
};

/// Left Alt remains a documented combination example; Hyprland setup never
/// auto-installs it as the Trigger Key.
pub const LEFT_ALT: TriggerKey = TriggerKey {
    label: "Left Alt",
    code: "code:64",
};

const PREFERRED_TRIGGER_KEYS: [TriggerKey; 2] = [CAPS_LOCK, RIGHT_ALT];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LuaBinding {
    pub key: String,
    pub description: String,
    pub command: String,
    dispatcher: Option<String>,
    dispatcher_arguments: Option<Vec<String>>,
    managed: bool,
    /// The Lua file the binding was read from, when known.
    origin: Option<PathBuf>,
}

impl LuaBinding {
    pub fn is_standalone(&self) -> bool {
        PREFERRED_TRIGGER_KEYS
            .iter()
            .any(|candidate| self.is_standalone_for(*candidate))
    }

    fn is_standalone_for(&self, candidate: TriggerKey) -> bool {
        let key = self.key.trim();
        if key.eq_ignore_ascii_case(candidate.code) {
            return true;
        }
        match candidate.code {
            "code:66" => {
                key.eq_ignore_ascii_case("Caps_Lock") || key.eq_ignore_ascii_case("CapsLock")
            }
            "code:108" => key.eq_ignore_ascii_case("Alt_R"),
            "code:64" => key.eq_ignore_ascii_case("Alt_L"),
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BindingConflict {
    pub candidate: TriggerKey,
    pub description: String,
    pub command: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TriggerBindingPlan {
    Install {
        key: TriggerKey,
    },
    AlreadyInstalled {
        key: TriggerKey,
    },
    Conflicts {
        conflicts: Vec<BindingConflict>,
    },
    Unparseable {
        detail: String,
    },
    /// A hand-written Voisu bind on `key` (outside the managed block) would
    /// leave two Voisu binds once Voisu writes or keeps its own.
    DuplicateVoisu {
        key: TriggerKey,
        origin: Option<PathBuf>,
    },
}

/// Occupancy used by the Hyprland Trigger Key prompt. Bindings come from the
/// same import walk plus sibling `bindings.lua` that install uses; `compose:caps`
/// comes from the last `kb_options` in execution order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TriggerOccupancy {
    pub managed_key: Option<TriggerKey>,
    pub unmanaged_caps_lock: Option<(String, String)>,
    pub compose_caps: bool,
}

pub fn inspect_trigger_occupancy(
    path: &Path,
    source: &str,
    files: &dyn BindingFileSystem,
) -> Result<TriggerOccupancy, String> {
    let bindings = load_lua_bindings_with_occupancy(path, source, files)?;
    let mut options = collect_reachable_kb_options(path, source, files)?;
    if options.is_empty() {
        let input_path = path.with_file_name("input.lua");
        if let Some(input) = files.read_to_string(&input_path)? {
            options.extend(kb_options_values(&input));
        }
    }
    Ok(occupancy_from_bindings(
        &bindings,
        options.last().map(String::as_str),
    ))
}

fn occupancy_from_bindings(
    bindings: &[LuaBinding],
    last_kb_options: Option<&str>,
) -> TriggerOccupancy {
    let managed_key = PREFERRED_TRIGGER_KEYS.into_iter().find(|&candidate| {
        let managed = bindings
            .iter()
            .any(|binding| binding.managed && binding.is_standalone_for(candidate));
        let unmanaged = bindings
            .iter()
            .any(|binding| !binding.managed && binding.is_standalone_for(candidate));
        managed && !unmanaged
    });
    let unmanaged_caps_lock = bindings.iter().find_map(|binding| {
        (!binding.managed && binding.is_standalone_for(CAPS_LOCK))
            .then(|| (binding.description.clone(), binding.command.clone()))
    });
    TriggerOccupancy {
        managed_key,
        unmanaged_caps_lock,
        compose_caps: last_kb_options.is_some_and(kb_options_contains_compose_caps),
    }
}

fn kb_options_contains_compose_caps(value: &str) -> bool {
    value
        .split(',')
        .map(str::trim)
        .any(|part| part == "compose:caps")
}

#[derive(Debug)]
pub enum TriggerBindingError {
    File {
        action: &'static str,
        path: PathBuf,
        detail: String,
    },
    Conflicts {
        conflicts: Vec<BindingConflict>,
    },
    Unparseable {
        detail: String,
    },
    DuplicateVoisuBinding {
        key: TriggerKey,
        origin: Option<PathBuf>,
    },
    ReloadFailed {
        detail: String,
        backup_path: PathBuf,
        restore_error: Option<String>,
    },
    VerificationFailed {
        detail: String,
        backup_path: PathBuf,
        restore_error: Option<String>,
    },
}

impl TriggerBindingError {
    pub fn from_conflicts(conflicts: Vec<BindingConflict>) -> Self {
        Self::Conflicts { conflicts }
    }

    pub const fn exit_code(&self) -> u8 {
        4
    }
}

impl fmt::Display for TriggerBindingError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File {
                action,
                path,
                detail,
            } => {
                write!(formatter, "cannot {action} {}: {detail}", path.display())
            }
            Self::Conflicts { conflicts } => {
                writeln!(
                    formatter,
                    "preferred Trigger Key candidates are already bound:"
                )?;
                for conflict in conflicts {
                    writeln!(
                        formatter,
                        "- {} ({}): {} -> {}",
                        conflict.candidate.label,
                        conflict.candidate.code,
                        conflict.description,
                        conflict.command
                    )?;
                }
                write!(
                    formatter,
                    "Recovery: remove or change one exact binding, then rerun `{RECOVERY_COMMAND}`."
                )
            }
            Self::Unparseable { detail } => write!(
                formatter,
                "cannot safely inspect the Hyprland Lua bindings: {detail}. Recovery: fix the binding expression and rerun `{RECOVERY_COMMAND}`."
            ),
            Self::DuplicateVoisuBinding { key, origin } => {
                write!(
                    formatter,
                    "{} ({}) already has a hand-written `{VOISU_TRIGGER_DESCRIPTION}` bind outside Voisu's managed block",
                    key.label, key.code
                )?;
                match origin {
                    Some(path) => write!(formatter, " in {}", path.display())?,
                    None => write!(
                        formatter,
                        " (Hyprland has it loaded; search your Hyprland config for `{VOISU_TOGGLE_COMMAND}`)"
                    )?,
                }
                write!(
                    formatter,
                    ". Setup will not add a second Voisu bind. Recovery: delete that hand-written bind, then rerun `{RECOVERY_COMMAND}`."
                )
            }
            Self::ReloadFailed {
                detail,
                backup_path,
                restore_error,
            } => write_recovery_error(
                formatter,
                "Hyprland reload failed",
                detail,
                backup_path,
                restore_error.as_deref(),
            ),
            Self::VerificationFailed {
                detail,
                backup_path,
                restore_error,
            } => write_recovery_error(
                formatter,
                "Hyprland binding verification failed",
                detail,
                backup_path,
                restore_error.as_deref(),
            ),
        }
    }
}

fn write_recovery_error(
    formatter: &mut fmt::Formatter<'_>,
    headline: &str,
    detail: &str,
    backup_path: &Path,
    restore_error: Option<&str>,
) -> fmt::Result {
    write!(
        formatter,
        "{headline}: {detail}; {}. Recovery: restore {} and run `hyprctl reload`.",
        restore_error
            .map(|error| format!("automatic restore failed: {error}"))
            .unwrap_or_else(|| "the previous configuration was restored".to_owned()),
        backup_path.display()
    )
}

impl std::error::Error for TriggerBindingError {}

pub trait BindingFileSystem {
    fn read_to_string(&self, path: &Path) -> Result<Option<String>, String>;
    fn write_atomic(&self, path: &Path, contents: &str) -> Result<(), String>;
    fn remove_file(&self, path: &Path) -> Result<(), String>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LocalBindingFileSystem;

impl BindingFileSystem for LocalBindingFileSystem {
    fn read_to_string(&self, path: &Path) -> Result<Option<String>, String> {
        match fs::read_to_string(path) {
            Ok(contents) => Ok(Some(contents)),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::IsADirectory
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error.to_string()),
        }
    }

    fn write_atomic(&self, path: &Path, contents: &str) -> Result<(), String> {
        let parent = path
            .parent()
            .ok_or_else(|| "configuration path has no parent".to_owned())?;
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;

        let mode = match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err("refusing to replace a symbolic link".to_owned());
            }
            Ok(metadata) => metadata.mode() & 0o777,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0o600,
            Err(error) => return Err(error.to_string()),
        };

        let mut staged = tempfile::Builder::new()
            .prefix(".voisu-hyprland.")
            .tempfile_in(parent)
            .map_err(|error| error.to_string())?;
        staged
            .write_all(contents.as_bytes())
            .and_then(|()| staged.as_file().sync_all())
            .map_err(|error| error.to_string())?;
        fs::set_permissions(staged.path(), fs::Permissions::from_mode(mode))
            .map_err(|error| error.to_string())?;
        staged
            .persist(path)
            .map_err(|error| error.error.to_string())?;
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| error.to_string())
    }

    fn remove_file(&self, path: &Path) -> Result<(), String> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }
}

pub trait HyprlandController {
    fn reload(&mut self) -> Result<(), String>;
    fn binding_is_installed(&mut self, key: &str, command: &str) -> Result<bool, String>;

    /// Returns the compositor's current binding table. A default keeps the
    /// trigger-binding seam source-compatible for callers that only need
    /// installation verification.
    fn live_bindings(&mut self) -> Result<Value, String> {
        Err("live Hyprland bindings are unavailable".to_owned())
    }

    /// Returns the errors of the loaded configuration (`hyprctl
    /// configerrors`). `hyprctl reload` reports success even when the Lua
    /// config failed, so this is how a broken edit is detected. An `Err`
    /// means the errors are unknown, not that the config is broken.
    fn config_errors(&mut self) -> Result<Vec<String>, String> {
        Err("Hyprland configuration errors are unavailable".to_owned())
    }
}

pub struct LiveHyprlandController;

impl HyprlandController for LiveHyprlandController {
    fn reload(&mut self) -> Result<(), String> {
        crate::system::run_restricted_stdout("hyprctl", &["reload"])
            .map(|_| ())
            .ok_or_else(|| "`hyprctl reload` returned a failure".to_owned())
    }

    fn binding_is_installed(&mut self, key: &str, command: &str) -> Result<bool, String> {
        let payload = crate::system::run_hyprctl_binds_json()?;
        serde_json::from_slice::<Value>(&payload)
            .map(|value| hyprland_binding_is_installed(&value, key, command))
            .map_err(|error| format!("invalid `hyprctl binds -j` response: {error}"))
    }

    fn live_bindings(&mut self) -> Result<Value, String> {
        let payload = crate::system::run_hyprctl_binds_json()?;
        serde_json::from_slice(&payload)
            .map_err(|error| format!("invalid `hyprctl binds -j` response: {error}"))
    }

    fn config_errors(&mut self) -> Result<Vec<String>, String> {
        let payload = crate::system::run_restricted_stdout("hyprctl", &["configerrors", "-j"])
            .ok_or_else(|| "`hyprctl configerrors -j` returned a failure".to_owned())?;
        parse_config_errors(&payload)
    }
}

/// Parses `hyprctl configerrors -j`: a JSON array of strings, `[""]` when the
/// config is clean. Blank entries are dropped; a multi-line entry becomes one
/// error per line.
fn parse_config_errors(payload: &[u8]) -> Result<Vec<String>, String> {
    let entries = serde_json::from_slice::<Vec<String>>(payload)
        .map_err(|error| format!("invalid `hyprctl configerrors -j` response: {error}"))?;
    Ok(entries
        .iter()
        .flat_map(|entry| entry.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Errors in `after` that were not already in `before`. Digits are ignored
/// when matching, because moving the managed block shifts the line numbers
/// of errors that were already there, and Lua addresses (`table: 0x..`)
/// change on every reload. Each earlier error excuses one later
/// error, so a second copy of an existing error still counts as new.
fn new_config_errors(before: &[String], after: &[String]) -> Vec<String> {
    let shape = |error: &str| {
        let mut shaped = String::with_capacity(error.len());
        let mut rest = error;
        while let Some(start) = rest.find("0x") {
            let hex = rest[start + 2..]
                .find(|character: char| !character.is_ascii_hexdigit())
                .unwrap_or(rest.len() - start - 2);
            shaped.push_str(&rest[..start]);
            if hex == 0 {
                shaped.push_str("0x");
            }
            rest = &rest[start + 2 + hex..];
        }
        shaped.push_str(rest);
        shaped.retain(|character| !character.is_ascii_digit());
        shaped
    };
    let mut unmatched = before.iter().map(|error| shape(error)).collect::<Vec<_>>();
    after
        .iter()
        .filter(|error| {
            let error_shape = shape(error);
            match unmatched.iter().position(|known| *known == error_shape) {
                Some(index) => {
                    unmatched.swap_remove(index);
                    false
                }
                None => true,
            }
        })
        .cloned()
        .collect()
}

/// Whether a live binding's reported `key` claims the same physical trigger
/// key as the managed `key` (`code:N`): the exact spelling plus the keysym
/// aliases the plan-time accept list (`is_standalone_for`) already recognizes,
/// so a personal bind spelled `Caps_Lock` cannot evade the duplicate check
/// that the `code:66` spelling cannot (and `Alt_R` the same for `code:108`).
/// No mapping is invented beyond that list.
fn live_key_claims(key: &str, live_key: &str) -> bool {
    if live_key == key {
        return true;
    }
    PREFERRED_TRIGGER_KEYS
        .iter()
        .find(|candidate| candidate.code == key)
        .is_some_and(|candidate| {
            LuaBinding {
                key: live_key.trim().to_owned(),
                description: String::new(),
                command: String::new(),
                dispatcher: None,
                dispatcher_arguments: None,
                managed: false,
                origin: None,
            }
            .is_standalone_for(*candidate)
        })
}

/// Whether the compositor reports the Trigger Key as installed: EXACTLY one
/// live Voisu binding for `key` and ZERO other bindings claiming the same key.
/// A second modmask-0 binding on the key (a stale personal bind, or a
/// hand-written Voisu bind next to the managed one) makes the Trigger Key fail
/// at press time, so verification fails closed instead of reporting success.
/// Bindings on other keys, inside a non-default submap, or with modifiers never
/// block.
pub fn hyprland_binding_is_installed(payload: &Value, key: &str, command: &str) -> bool {
    live_trigger_status(payload, key, command, true)
        .is_some_and(|status| status.voisu == 1 && status.others.is_empty())
}

/// What the live binding table holds on one Trigger Key.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct LiveTriggerStatus {
    /// Rows identified as a Voisu Trigger Key binding.
    voisu: usize,
    /// Other default-submap, unmodified rows on the same key, as
    /// `(description, command)`.
    others: Vec<(String, String)>,
}

/// Counts the Voisu and other rows of `hyprctl binds -j` on `key` (`code:N`).
/// Identification is dispatcher-agnostic, because Hyprland reports the same
/// Lua bind differently across versions: `exec` with the command (legacy
/// `.conf`), `__lua` or `function: 0x..` with a registry id, and on 0.57
/// `HL.Dispatcher(exec_cmd)` with an id. A Voisu row is one described
/// `Voisu dictation`, or an `exec` row running `command`.
///
/// `count_keyless` counts keyless legacy Voisu rows (see below) as on `key`.
/// Only post-reload verification may do that, where the key was just written;
/// planning must not, or one such row would occupy every candidate key.
fn live_trigger_status(
    payload: &Value,
    key: &str,
    command: &str,
    count_keyless: bool,
) -> Option<LiveTriggerStatus> {
    let rows = payload.as_array()?;
    let mut status = LiveTriggerStatus::default();
    for row in rows {
        if !is_default_unmodified_row(row) {
            continue;
        }
        let voisu = is_voisu_row(row, command);
        match live_row_claims(row, key) {
            Some(true) if voisu => status.voisu += 1,
            Some(true) => status.others.push(describe_live_row(row)),
            Some(false) => {}
            // Hyprland before 0.57 reported Lua binds with no key at all. The
            // exact Voisu description with a Lua registry id is then the only
            // identity available; the source parse proved the key.
            // The registry id in `arg` is not a keycode, so the row cannot
            // be placed on a key.
            None => {
                if count_keyless
                    && voisu
                    && live_dispatcher(row) == Some("__lua")
                    && binding_argument(row).is_some_and(|arg| arg.trim().parse::<u64>().is_ok())
                {
                    status.voisu += 1;
                }
            }
        }
    }
    Some(status)
}

/// A row in the default submap with no modifiers: the only rows that can
/// deliver or shadow a standalone Trigger Key. Hyprland reports the default
/// submap as an absent, empty, or `default` field.
fn is_default_unmodified_row(row: &Value) -> bool {
    let submap = row
        .get("submap")
        .and_then(Value::as_str)
        .unwrap_or_default();
    (submap.is_empty() || submap.eq_ignore_ascii_case("default"))
        && row.get("modmask").and_then(Value::as_u64) == Some(0)
}

fn is_voisu_row(row: &Value, command: &str) -> bool {
    row.get("description").and_then(Value::as_str) == Some(VOISU_TRIGGER_DESCRIPTION)
        || (live_dispatcher(row) == Some("exec")
            && binding_argument(row).map(str::trim) == Some(command))
}

/// Whether a live row is on `key` (`code:N`). Hyprland 0.57 reports a
/// `code:N` bind as `key: ""` with `keycode: N`; older versions and keysym
/// binds report the `key` string. `None` means the row exposes no key.
fn live_row_claims(row: &Value, key: &str) -> Option<bool> {
    let keycode = row.get("keycode").and_then(Value::as_u64).unwrap_or(0);
    if keycode != 0 {
        let wanted = key
            .trim()
            .strip_prefix("code:")
            .and_then(|code| code.trim().parse::<u64>().ok());
        return Some(wanted == Some(keycode));
    }
    let live_key = row.get("key").and_then(Value::as_str).unwrap_or_default();
    if live_key.trim().is_empty() {
        return None;
    }
    Some(live_key_claims(key, live_key.trim()))
}

fn describe_live_row(row: &Value) -> (String, String) {
    let description = row
        .get("description")
        .and_then(Value::as_str)
        .filter(|description| !description.trim().is_empty())
        .unwrap_or("(no description)")
        .to_owned();
    let dispatcher = row
        .get("dispatcher")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let argument = binding_argument(row).unwrap_or_default();
    (
        description,
        format!("{dispatcher} {argument}").trim().to_owned(),
    )
}

/// Live occupancy of each preferred Trigger Key, from `hyprctl binds -j`.
#[derive(Clone, Debug, Default)]
struct LiveOccupancy {
    caps_lock: LiveTriggerStatus,
    right_alt: LiveTriggerStatus,
}

impl LiveOccupancy {
    fn from_payload(payload: &Value) -> Self {
        let status = |candidate: TriggerKey| {
            live_trigger_status(payload, candidate.code, VOISU_TOGGLE_COMMAND, false)
                .unwrap_or_default()
        };
        Self {
            caps_lock: status(CAPS_LOCK),
            right_alt: status(RIGHT_ALT),
        }
    }

    fn get(&self, candidate: TriggerKey) -> &LiveTriggerStatus {
        if candidate == CAPS_LOCK {
            &self.caps_lock
        } else {
            &self.right_alt
        }
    }
}

fn binding_argument(binding: &Value) -> Option<&str> {
    binding.get("arg").and_then(Value::as_str).or_else(|| {
        binding
            .get("arg")
            .and_then(|arg| arg.get("arg"))
            .and_then(Value::as_str)
    })
}

/// The live `dispatcher` of a `hyprctl binds -j` row. Hyprland before 0.57
/// reports a Lua callback as `__lua`; 0.57 reports it as `function: 0x<addr>`.
/// Both mean the same thing, so this returns `__lua` for either.
fn live_dispatcher(binding: &Value) -> Option<&str> {
    let dispatcher = binding.get("dispatcher").and_then(Value::as_str)?;
    let is_lua_function = dispatcher
        .strip_prefix("function: 0x")
        .is_some_and(|address| {
            !address.is_empty() && address.chars().all(|c| c.is_ascii_hexdigit())
        });
    Some(if is_lua_function { "__lua" } else { dispatcher })
}

fn live_binding_identity(binding: &Value, dispatcher: &str) -> Option<String> {
    let argument = binding_argument(binding)?.trim();
    match dispatcher {
        // 0.57 also reports the callback address; include it so a replaced
        // callback that reuses the registry slot is still a different binding.
        "__lua" => argument.parse::<u64>().ok().map(|_| {
            match binding.get("dispatcher").and_then(Value::as_str) {
                Some(raw) if raw.starts_with("function: 0x") => format!("{raw}#{argument}"),
                _ => argument.to_owned(),
            }
        }),
        "exec" => Some(argument.to_owned()),
        _ => None,
    }
}

/// Parses the `o.bind` calls of a Lua source. Paste discovery uses this.
pub fn parse_lua_bindings(source: &str) -> Result<Vec<LuaBinding>, String> {
    parse_lua_bindings_with(source, false)
}

/// Trigger Key occupancy also reads plain Hyprland `hl.bind` calls: the
/// managed block is written that way, and non-Omarchy configs have no `o`.
fn parse_trigger_lua_bindings(source: &str) -> Result<Vec<LuaBinding>, String> {
    parse_lua_bindings_with(source, true)
}

fn parse_lua_bindings_with(source: &str, include_hl_bind: bool) -> Result<Vec<LuaBinding>, String> {
    let mut bindings = Vec::new();
    for (chunk, managed) in split_lua_chunks(source)? {
        bindings.extend(parse_lua_chunk(&chunk, managed, include_hl_bind)?);
    }
    Ok(bindings)
}

fn split_lua_chunks(source: &str) -> Result<Vec<(String, bool)>, String> {
    let mut chunks = Vec::new();
    let mut chunk = String::new();
    let mut managed = false;
    let mut state = LuaSourceState::default();

    for line in source.split_inclusive('\n') {
        match state.marker_for_line(line) {
            Some(LuaMarker::Begin) if managed => {
                return Err("nested Voisu managed trigger begin marker".to_owned());
            }
            Some(LuaMarker::Begin) => {
                chunks.push((std::mem::take(&mut chunk), false));
                managed = true;
            }
            Some(LuaMarker::End) if !managed => {
                return Err(
                    "Voisu managed trigger end marker has no matching begin marker".to_owned(),
                );
            }
            Some(LuaMarker::End) => {
                chunks.push((std::mem::take(&mut chunk), true));
                managed = false;
            }
            None => chunk.push_str(line),
        }
        state.consume(line);
    }

    if managed {
        return Err("Voisu managed trigger begin marker has no matching end marker".to_owned());
    }
    chunks.push((chunk, false));
    Ok(chunks)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LuaMarker {
    Begin,
    End,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum LuaSourceMode {
    #[default]
    Code,
    LineComment,
    Quoted(char),
    LongBracket(String),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct LuaSourceState {
    mode: LuaSourceMode,
}

impl LuaSourceState {
    fn marker_for_line(&self, line: &str) -> Option<LuaMarker> {
        if self.mode != LuaSourceMode::Code {
            return None;
        }
        match line.trim() {
            BEGIN_MARKER => Some(LuaMarker::Begin),
            END_MARKER => Some(LuaMarker::End),
            _ => None,
        }
    }

    fn consume(&mut self, line: &str) {
        let chars: Vec<char> = line.chars().collect();
        let mut index = 0;
        while index < chars.len() {
            match &self.mode {
                LuaSourceMode::Code => {
                    if chars[index] == '-' && chars.get(index + 1) == Some(&'-') {
                        index += 2;
                        if let Some((closing, consumed)) = long_bracket_open(&chars, index) {
                            self.mode = LuaSourceMode::LongBracket(closing);
                            index = consumed;
                        } else {
                            self.mode = LuaSourceMode::LineComment;
                        }
                    } else if matches!(chars[index], '\'' | '"') {
                        self.mode = LuaSourceMode::Quoted(chars[index]);
                        index += 1;
                    } else if let Some((closing, consumed)) = long_bracket_open(&chars, index) {
                        self.mode = LuaSourceMode::LongBracket(closing);
                        index = consumed;
                    } else {
                        index += 1;
                    }
                }
                LuaSourceMode::LineComment => {
                    if chars[index] == '\n' {
                        self.mode = LuaSourceMode::Code;
                    }
                    index += 1;
                }
                LuaSourceMode::Quoted(quote) => {
                    if chars[index] == '\\' {
                        index = (index + 2).min(chars.len());
                    } else {
                        if chars[index] == *quote {
                            self.mode = LuaSourceMode::Code;
                        }
                        index += 1;
                    }
                }
                LuaSourceMode::LongBracket(closing) => {
                    if chars[index..].starts_with(&closing.chars().collect::<Vec<_>>()) {
                        index += closing.chars().count();
                        self.mode = LuaSourceMode::Code;
                    } else {
                        index += 1;
                    }
                }
            }
        }
        if self.mode == LuaSourceMode::LineComment {
            self.mode = LuaSourceMode::Code;
        }
    }
}

fn long_bracket_open(chars: &[char], start: usize) -> Option<(String, usize)> {
    if chars.get(start) != Some(&'[') {
        return None;
    }
    let mut index = start + 1;
    while chars.get(index) == Some(&'=') {
        index += 1;
    }
    if chars.get(index) != Some(&'[') {
        return None;
    }
    let equals = index - start - 1;
    Some((format!("]{}]", "=".repeat(equals)), index + 1))
}

/// Finds the first paste binding that is proven by both the active Lua source
/// and the compositor's live binding table. The source is deliberately
/// conservative: string-literal third arguments are accepted only when their
/// description identifies a paste action, and dynamic Lua functions are
/// accepted only for the exact Omarchy universal-paste helper shape.
pub fn discover_paste_action(
    sources: &[&str],
    live_bindings: &Value,
) -> Option<VerifiedPasteAction> {
    let bindings = sources
        .iter()
        .flat_map(|source| {
            parse_lua_bindings(source)
                .ok()
                .into_iter()
                .flatten()
                .map(|binding| (binding, (*source).to_owned()))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let live = live_bindings.as_array()?;

    for binding in live {
        let Some(dispatcher) = live_dispatcher(binding) else {
            continue;
        };
        let Some(live_binding_identity) = live_binding_identity(binding, dispatcher) else {
            continue;
        };
        let Some(live_description) = binding.get("description").and_then(Value::as_str) else {
            continue;
        };
        // One live row can share a description with several source binds. Try
        // each match so an earlier unverified candidate cannot hide a later
        // helper or string command.
        for (candidate, source_text) in &bindings {
            if candidate.description != live_description
                || !live_binding_matches_source(binding, candidate)
            {
                continue;
            }

            if dispatcher == "__lua"
                && let Some((normal, terminal)) =
                    omarchy_universal_paste_chords(candidate, source_text)
            {
                return Some(VerifiedPasteAction {
                    shortcut: PasteShortcut {
                        binding: candidate.key.trim().to_owned(),
                    },
                    description: candidate.description.clone(),
                    live_binding_identity,
                    behavior: PasteBehavior::OmarchyUniversal { normal, terminal },
                    kind: PasteBindKind::Lua {
                        command: candidate.command.clone(),
                    },
                });
            }

            // String o.bind commands are live __lua on current Hyprland, not
            // exec. The command stays with Hyprland; Voisu only emits the chord.
            // Identifier and function third arguments stay unverified except
            // the Omarchy helper above.
            if matches!(dispatcher, "exec" | "__lua")
                && is_string_literal_command(candidate)
                && is_paste_description(&candidate.description)
            {
                return Some(VerifiedPasteAction {
                    shortcut: PasteShortcut {
                        binding: candidate.key.trim().to_owned(),
                    },
                    description: candidate.description.clone(),
                    live_binding_identity,
                    behavior: PasteBehavior::Simple,
                    kind: if dispatcher == "exec" {
                        PasteBindKind::Exec
                    } else {
                        PasteBindKind::Lua {
                            command: candidate.command.clone(),
                        }
                    },
                });
            }
        }
    }
    None
}

/// Reads the active current-Lua root and every Lua file reachable from it
/// through the same import walker used for trigger-binding inspection. The
/// known Omarchy clipboard helper is added only when the active root refers
/// to Omarchy; sibling files that are not imported are ignored. Setup can
/// use this with its injected [`BindingFileSystem`] seam; production
/// discovery never scans arbitrary files or evaluates Lua.
pub fn discover_paste_action_from_sources(
    root: &Path,
    files: &dyn BindingFileSystem,
    hyprland: &mut dyn HyprlandController,
) -> Result<Option<VerifiedPasteAction>, String> {
    let root_source = files
        .read_to_string(root)?
        .ok_or_else(|| format!("active Hyprland Lua source is missing: {}", root.display()))?;
    let (mut source_storage, mut visited) =
        collect_reachable_lua_sources(root, &root_source, files)?;

    // Current Omarchy imports the clipboard bindings through its default
    // module tree rather than copying the helper into the user's file. Only
    // add the known file when the active source actually refers to Omarchy;
    // this keeps unrelated or inactive Lua files out of the decision.
    let root_mentions_omarchy = root_source.contains("omarchy")
        || std::env::var("XDG_CURRENT_DESKTOP")
            .is_ok_and(|desktop| desktop_has_label(&desktop, "omarchy"));
    if root_mentions_omarchy {
        for path in omarchy_clipboard_source_candidates(root) {
            let path = normalize_path(&path);
            if !visited.insert(path.clone()) {
                continue;
            }
            if let Some(source) = files.read_to_string(&path)? {
                source_storage.push(source);
                break;
            }
        }
    }

    let live = hyprland.live_bindings()?;
    let sources = source_storage
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    Ok(discover_paste_action(&sources, &live))
}

/// Whether the daemon can ask this Hyprland instance to press keys.
///
/// Distinct from binding verification: an empty or missing compositor
/// signature means the press path cannot run even if a Paste Action would
/// otherwise verify.
pub fn hyprland_press_path_available() -> bool {
    std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .ok()
        .is_some_and(|value| !value.trim().is_empty())
}

/// Production discovery for the daemon. A missing or unreadable source is a
/// safe clipboard-only result; setup/diagnostic callers that need the exact
/// failure should use [`discover_paste_action_from_sources`] directly.
///
/// When discovery succeeds but finds no paste bind, the result is the
/// standard-chords fallback, so every Hyprland Lua session can paste. Callers
/// that need to know whether the user's config binds paste use
/// [`discover_live_bound_paste_action`].
pub fn discover_live_paste_action() -> Option<VerifiedPasteAction> {
    standard_chords_when_unbound(discover_live_paste_discovery()?)
}

/// A bind found in the user's config always wins (Omarchy's Universal paste,
/// or a Simple bind); only when discovery ran and found none does paste fall
/// back to the standard chords.
fn standard_chords_when_unbound(found: Option<VerifiedPasteAction>) -> Option<VerifiedPasteAction> {
    Some(found.unwrap_or_else(VerifiedPasteAction::standard_chords))
}

/// Like [`discover_live_paste_action`] but without the fallback: only a paste
/// bind found in the user's config.
pub fn discover_live_bound_paste_action() -> Option<VerifiedPasteAction> {
    discover_live_paste_discovery().flatten()
}

/// `None`: discovery could not run. `Some(None)`: it ran and found no bind.
fn discover_live_paste_discovery() -> Option<Option<VerifiedPasteAction>> {
    std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    let config_root = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|home| home.join(".config"))
        })?;
    let root = config_root.join("hypr/hyprland.lua");
    let files = LocalBindingFileSystem;
    let mut hyprland = LiveHyprlandController;
    discover_paste_action_from_sources(&root, &files, &mut hyprland).ok()
}

fn omarchy_clipboard_source_candidates(root: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("OMARCHY_PATH") {
        candidates.push(PathBuf::from(path).join("default/hypr/bindings/clipboard.lua"));
    }
    if let Some(home) = root
        .ancestors()
        .find(|path| path.file_name().is_some_and(|name| name == "hypr"))
        .and_then(Path::parent)
    {
        candidates.push(home.join("default/hypr/bindings/clipboard.lua"));
    }
    candidates.push(PathBuf::from(
        "/usr/share/omarchy/default/hypr/bindings/clipboard.lua",
    ));
    candidates
}

fn live_binding_matches_source(live: &Value, source: &LuaBinding) -> bool {
    let Some((source_modmask, source_key)) = shortcut_parts(&source.key) else {
        return false;
    };
    let dispatcher = live_dispatcher(live);
    let live_key = live.get("key").and_then(Value::as_str).unwrap_or_default();
    // Current Hyprland reports Lua binds with an empty key and often
    // modmask 0. The physical chord is recovered from the matching source
    // after description, dispatcher, and helper-body checks succeed.
    let opaque_lua_key = dispatcher == Some("__lua") && live_key.trim().is_empty();
    if !opaque_lua_key {
        let live_modmask = live
            .get("modmask")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        if source_modmask != live_modmask || normalize_key(live_key) != normalize_key(&source_key) {
            return false;
        }
    }
    match dispatcher {
        Some("exec") => {
            is_string_literal_command(source)
                && binding_argument(live)
                    .map(str::trim)
                    .is_some_and(|argument| argument == source.command.trim())
        }
        Some("__lua") => {
            live_binding_identity(live, "__lua").is_some()
                && (is_string_literal_command(source)
                    || (source.command == "<Lua dispatcher>"
                        && source.dispatcher.as_deref().is_some()))
        }
        _ => false,
    }
}

pub(crate) fn shortcut_parts(binding: &str) -> Option<(u64, String)> {
    let pieces = binding
        .split('+')
        .map(str::trim)
        .filter(|piece| !piece.is_empty())
        .collect::<Vec<_>>();
    let key = pieces.last()?.to_owned();
    let mut modmask = 0;
    for modifier in &pieces[..pieces.len().saturating_sub(1)] {
        modmask |= match modifier.to_ascii_uppercase().as_str() {
            "SHIFT" => 1,
            // Caps is a Hyprland modmask bit, but paste emission has no Caps
            // keycode. Treat it as unverified rather than discovering a chord
            // that later fails with "unknown modifier".
            "CAPS" | "CAPSLOCK" => return None,
            "CTRL" | "CONTROL" => 4,
            "ALT" => 8,
            "SUPER" | "META" | "WIN" | "MOD4" => 64,
            _ => return None,
        };
    }
    Some((modmask, key.to_owned()))
}

/// Splits a verified chord into Hyprland `send_key_state` tokens. Only
/// `[A-Za-z0-9_]+` pieces are returned; anything else fails closed.
pub(crate) fn sanitized_send_key_tokens(binding: &str) -> Option<(String, String)> {
    let _ = shortcut_parts(binding)?;
    let pieces = binding
        .split('+')
        .map(str::trim)
        .filter(|piece| !piece.is_empty())
        .collect::<Vec<_>>();
    let key = *pieces.last()?;
    if !is_safe_lua_token(key) {
        return None;
    }
    let mut mods = Vec::new();
    for modifier in &pieces[..pieces.len().saturating_sub(1)] {
        if !is_safe_lua_token(modifier) {
            return None;
        }
        let token = match modifier.to_ascii_uppercase().as_str() {
            "SHIFT" => "SHIFT",
            "CTRL" | "CONTROL" => "CTRL",
            "ALT" => "ALT",
            "SUPER" | "META" | "WIN" | "MOD4" => "SUPER",
            _ => return None,
        };
        mods.push(token);
    }
    Some((mods.join(" + "), key.to_owned()))
}

fn is_safe_lua_token(token: &str) -> bool {
    !token.is_empty() && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn normalize_key(key: &str) -> String {
    key.trim().to_ascii_uppercase()
}

fn desktop_has_label(desktop: &str, wanted: &str) -> bool {
    desktop
        .split([':', ';'])
        .map(str::trim)
        .any(|label| label.eq_ignore_ascii_case(wanted))
}

fn is_paste_description(description: &str) -> bool {
    let description = description.to_ascii_lowercase();
    description.contains("paste")
        || (description.contains("clipboard") && description.contains("insert"))
}

fn is_string_literal_command(binding: &LuaBinding) -> bool {
    binding.command != "<Lua dispatcher>" && binding.dispatcher.is_none()
}

/// The normal and terminal chords of a verified Omarchy helper binding. The
/// helper bodies must match exactly, but the chords come from the binding's own
/// arguments: Voisu presses what the user's Super+V presses, and Omarchy can
/// change those keys between releases (4.5 moved terminals from Shift+Insert to
/// Ctrl+Shift+V).
fn omarchy_universal_paste_chords(
    binding: &LuaBinding,
    source: &str,
) -> Option<(PasteShortcut, PasteShortcut)> {
    if binding.command != "<Lua dispatcher>"
        || binding.dispatcher.as_deref() != Some("universal_clipboard_shortcut")
        || binding.description != "Universal paste"
        || !binding.key.contains('+')
    {
        return None;
    }
    let [normal_mods, normal_key, terminal_mods, terminal_key] =
        binding.dispatcher_arguments.as_deref()?
    else {
        return None;
    };
    let normal = helper_chord(normal_mods, normal_key)?;
    let terminal = helper_chord(terminal_mods, terminal_key)?;
    let tokens = lex_lua(source).ok()?;
    (function_body_matches(
        &tokens,
        "universal_clipboard_shortcut",
        &[
            "default_mods",
            "default_key",
            "terminal_mods",
            "terminal_key",
        ],
        r#"
return function()
  if active_window_is_terminal() then
    send_shortcut_once(terminal_mods, terminal_key)()
  else
    send_shortcut_once(default_mods, default_key)()
  end
end
"#,
    ) && function_body_matches(
        &tokens,
        "send_shortcut_once",
        &["mods", "key"],
        r#"
return function()
  hl.dispatch(hl.dsp.send_key_state({ mods = mods, key = key, state = "down" }))
  hl.timer(function()
    hl.dispatch(hl.dsp.send_key_state({ mods = mods, key = key, state = "up" }))
  end, { timeout = 50, type = "oneshot" })
end
"#,
    ) && function_body_matches(
        &tokens,
        "active_window_is_terminal",
        &[],
        r#"
local window = hl.get_active_window()
if not window then
  return false
end
for _, tag in ipairs(window.tags or {}) do
  if tag:gsub("%*$", "") == "terminal" then
    return true
  end
end
return false
"#,
    ))
    .then_some((normal, terminal))
}

/// Joins helper arguments such as `("CTRL SHIFT", "V")` into a chord. Refuses a
/// chord with no modifier and anything the emitter could not press safely; it
/// does not judge whether the chord pastes, which the user's binding decides.
fn helper_chord(mods: &str, key: &str) -> Option<PasteShortcut> {
    let key = key.trim();
    // Checked here because an empty key would turn the last modifier into the key.
    if !is_safe_lua_token(key) {
        return None;
    }
    let mods = mods
        .split(|c: char| c == '+' || c.is_whitespace())
        .filter(|modifier| !modifier.is_empty())
        .collect::<Vec<_>>();
    let binding = format!("{} + {}", mods.join(" + "), key);
    let (sanitized_mods, _) = sanitized_send_key_tokens(&binding)?;
    (!sanitized_mods.is_empty()).then_some(PasteShortcut { binding })
}

fn function_body_matches(
    tokens: &[LuaToken],
    name: &str,
    expected_parameters: &[&str],
    expected_body: &str,
) -> bool {
    let Some(body) = named_function_body(tokens, name, expected_parameters) else {
        return false;
    };
    lex_lua(expected_body).is_ok_and(|expected| expected.as_slice() == body)
}

fn named_function_body<'a>(
    tokens: &'a [LuaToken],
    name: &str,
    expected_parameters: &[&str],
) -> Option<&'a [LuaToken]> {
    for function_index in 0..tokens.len().saturating_sub(3) {
        if !matches!(
            (&tokens[function_index], &tokens[function_index + 1]),
            (LuaToken::Identifier(keyword), LuaToken::Identifier(function_name))
                if keyword == "function" && function_name == name
        ) {
            continue;
        }
        if !matches!(tokens.get(function_index + 2), Some(LuaToken::Symbol('('))) {
            continue;
        }
        let (body_start, parameters) = parse_function_parameters(tokens, function_index + 2)?;
        if parameters != expected_parameters {
            continue;
        }
        let body_end = matching_function_end(tokens, body_start)?;
        return Some(&tokens[body_start..body_end]);
    }
    None
}

fn parse_function_parameters(tokens: &[LuaToken], open_index: usize) -> Option<(usize, Vec<&str>)> {
    let mut index = open_index + 1;
    let mut parameters = Vec::new();
    loop {
        match tokens.get(index)? {
            LuaToken::Identifier(parameter) => {
                parameters.push(parameter.as_str());
                index += 1;
                if !matches!(tokens.get(index), Some(LuaToken::Symbol(','))) {
                    if !matches!(tokens.get(index), Some(LuaToken::Symbol(')'))) {
                        return None;
                    }
                    return Some((index + 1, parameters));
                }
                index += 1;
            }
            LuaToken::Symbol(')') => return Some((index + 1, parameters)),
            _ => return None,
        }
    }
}

fn matching_function_end(tokens: &[LuaToken], body_start: usize) -> Option<usize> {
    let mut blocks = vec![LuaBlock::Function];
    let mut awaiting_loop_do = false;
    for (index, token) in tokens.iter().enumerate().skip(body_start) {
        let LuaToken::Identifier(keyword) = token else {
            continue;
        };
        match keyword.as_str() {
            "function" => {
                blocks.push(LuaBlock::Function);
                awaiting_loop_do = false;
            }
            "if" => {
                blocks.push(LuaBlock::Conditional);
                awaiting_loop_do = false;
            }
            "for" | "while" => {
                blocks.push(LuaBlock::Loop);
                awaiting_loop_do = true;
            }
            "do" if awaiting_loop_do => awaiting_loop_do = false,
            "do" => {
                blocks.push(LuaBlock::Do);
                awaiting_loop_do = false;
            }
            "repeat" => {
                blocks.push(LuaBlock::Repeat);
                awaiting_loop_do = false;
            }
            "until" if matches!(blocks.last(), Some(LuaBlock::Repeat)) => {
                blocks.pop();
            }
            "until" => return None,
            "end" => {
                blocks.pop()?;
                if blocks.is_empty() {
                    return Some(index);
                }
                awaiting_loop_do = false;
            }
            _ => {}
        }
    }
    None
}

enum LuaBlock {
    Function,
    Conditional,
    Loop,
    Do,
    Repeat,
}

pub fn plan_trigger_binding(source: &str, prefer_caps_lock: bool) -> TriggerBindingPlan {
    plan_trigger_bindings(&[source], prefer_caps_lock)
}

/// Plans the Trigger Key from every occupancy source. Sibling files such as
/// `bindings.lua` must be included so an exact unmanaged Caps Lock bind there
/// is not installed again in `hyprland.lua`.
pub fn plan_trigger_bindings(sources: &[&str], prefer_caps_lock: bool) -> TriggerBindingPlan {
    let mut bindings = Vec::new();
    for source in sources {
        match parse_trigger_lua_bindings(source) {
            Ok(parsed) => bindings.extend(parsed),
            Err(detail) => return TriggerBindingPlan::Unparseable { detail },
        }
    }
    plan_trigger_binding_from_bindings(&bindings, None, prefer_caps_lock)
}

struct PlannedTriggerBinding {
    bindings: Vec<LuaBinding>,
    plan: TriggerBindingPlan,
}

fn plan_trigger_binding_with_imports(
    path: &Path,
    source: &str,
    files: &dyn BindingFileSystem,
    live: Option<&Value>,
    prefer_caps_lock: bool,
) -> PlannedTriggerBinding {
    match load_lua_bindings_with_occupancy(path, source, files) {
        Ok(bindings) => PlannedTriggerBinding {
            plan: plan_trigger_binding_from_bindings(&bindings, live, prefer_caps_lock),
            bindings,
        },
        Err(detail) => PlannedTriggerBinding {
            bindings: Vec::new(),
            plan: TriggerBindingPlan::Unparseable { detail },
        },
    }
}

fn plan_trigger_binding_from_bindings(
    bindings: &[LuaBinding],
    live: Option<&Value>,
    prefer_caps_lock: bool,
) -> TriggerBindingPlan {
    if let Some(binding) = bindings.iter().find(|binding| {
        binding.managed
            && binding.is_standalone()
            && (binding.description != VOISU_TRIGGER_DESCRIPTION
                || binding.command != VOISU_TOGGLE_COMMAND)
    }) {
        let candidate = PREFERRED_TRIGGER_KEYS
            .into_iter()
            .find(|candidate| binding.is_standalone_for(*candidate))
            .expect("standalone managed binding has a preferred candidate");
        return TriggerBindingPlan::Unparseable {
            detail: format!(
                "the managed {} binding does not match Voisu's expected description or command",
                candidate.label
            ),
        };
    }

    // The live table is consulted as well as the parsed source: it sees binds
    // in files or computed expressions the parser skips. It can only add
    // occupancy, never hide a source conflict.
    let live = live.map(LiveOccupancy::from_payload).unwrap_or_default();
    let is_voisu = |binding: &LuaBinding| {
        binding.command == VOISU_TOGGLE_COMMAND || binding.description == VOISU_TRIGGER_DESCRIPTION
    };
    let managed_count = |candidate: TriggerKey| {
        bindings
            .iter()
            .filter(|binding| binding.managed && binding.is_standalone_for(candidate))
            .count()
    };
    let other = |candidate: TriggerKey| -> Option<(String, String)> {
        bindings
            .iter()
            .find(|binding| {
                !binding.managed && binding.is_standalone_for(candidate) && !is_voisu(binding)
            })
            .map(|binding| (binding.description.clone(), binding.command.clone()))
            .or_else(|| live.get(candidate).others.first().cloned())
    };
    // A hand-written Voisu bind: one in the source outside the managed block,
    // or more live Voisu rows than the managed block accounts for.
    let hand_written = |candidate: TriggerKey| -> Option<Option<PathBuf>> {
        bindings
            .iter()
            .find(|binding| {
                !binding.managed && binding.is_standalone_for(candidate) && is_voisu(binding)
            })
            .map(|binding| binding.origin.clone())
            .or_else(|| (live.get(candidate).voisu > managed_count(candidate)).then_some(None))
    };

    // Never end with two Voisu binds. One hand-written Voisu bind on a free
    // key is kept as the Trigger Key; anything that would add a second Voisu
    // bind next to it stops before writing and names the bind to remove.
    let hand_written_keys = PREFERRED_TRIGGER_KEYS
        .into_iter()
        .filter(|&candidate| other(candidate).is_none())
        .filter_map(|candidate| hand_written(candidate).map(|origin| (candidate, origin)))
        .collect::<Vec<_>>();
    let any_managed = bindings
        .iter()
        .any(|binding| binding.managed && binding.is_standalone());
    if let Some((key, origin)) = hand_written_keys.first().cloned() {
        if any_managed || hand_written_keys.len() > 1 || (key == CAPS_LOCK && !prefer_caps_lock) {
            return TriggerBindingPlan::DuplicateVoisu { key, origin };
        }
        return TriggerBindingPlan::AlreadyInstalled { key };
    }

    for candidate in PREFERRED_TRIGGER_KEYS {
        if managed_count(candidate) > 0 && other(candidate).is_none() {
            return TriggerBindingPlan::AlreadyInstalled { key: candidate };
        }
    }

    if prefer_caps_lock && other(CAPS_LOCK).is_none() {
        return TriggerBindingPlan::Install { key: CAPS_LOCK };
    }
    if other(RIGHT_ALT).is_none() {
        return TriggerBindingPlan::Install { key: RIGHT_ALT };
    }

    let mut conflicts = Vec::new();
    for candidate in PREFERRED_TRIGGER_KEYS {
        if let Some((description, command)) = other(candidate) {
            conflicts.push(BindingConflict {
                candidate,
                description,
                command,
            });
        }
    }
    if !conflicts.is_empty() {
        return TriggerBindingPlan::Conflicts { conflicts };
    }

    unreachable!("a conflict-free binding plan always finds an available candidate")
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct LuaImport {
    loader: &'static str,
    path: String,
}

fn load_lua_bindings_with_occupancy(
    root_path: &Path,
    root_source: &str,
    files: &dyn BindingFileSystem,
) -> Result<Vec<LuaBinding>, String> {
    let mut visited = HashSet::new();
    let mut bindings = Vec::new();
    for_each_lua_source(
        root_path,
        root_source,
        files,
        &mut visited,
        &mut |path, source| {
            bindings.extend(with_origin(parse_trigger_lua_bindings(source)?, path));
            Ok(())
        },
    )?;
    let sibling_path = normalize_path(&root_path.with_file_name("bindings.lua"));
    if !visited.contains(&sibling_path)
        && let Some(sibling) = files.read_to_string(&sibling_path)?
    {
        bindings.extend(with_origin(
            parse_trigger_lua_bindings(&sibling)?,
            &sibling_path,
        ));
    }
    Ok(bindings)
}

fn with_origin(bindings: Vec<LuaBinding>, path: &Path) -> Vec<LuaBinding> {
    bindings
        .into_iter()
        .map(|binding| LuaBinding {
            origin: Some(path.to_owned()),
            ..binding
        })
        .collect()
}

fn collect_reachable_lua_sources(
    root_path: &Path,
    root_source: &str,
    files: &dyn BindingFileSystem,
) -> Result<(Vec<String>, HashSet<PathBuf>), String> {
    let mut visited = HashSet::new();
    let mut sources = Vec::new();
    for_each_lua_source(
        root_path,
        root_source,
        files,
        &mut visited,
        &mut |_path, source| {
            sources.push(source.to_owned());
            Ok(())
        },
    )?;
    Ok((sources, visited))
}

fn collect_reachable_kb_options(
    root_path: &Path,
    root_source: &str,
    files: &dyn BindingFileSystem,
) -> Result<Vec<String>, String> {
    let mut active = HashSet::new();
    let mut required = HashSet::new();
    let mut options = Vec::new();
    collect_kb_options_in_execution_order(
        root_path,
        root_source,
        files,
        &mut active,
        &mut required,
        &mut options,
    )?;
    Ok(options)
}

fn collect_kb_options_in_execution_order(
    path: &Path,
    source: &str,
    files: &dyn BindingFileSystem,
    active: &mut HashSet<PathBuf>,
    required: &mut HashSet<PathBuf>,
    options: &mut Vec<String>,
) -> Result<(), String> {
    let path = normalize_path(path);
    if !active.insert(path.clone()) {
        return Ok(());
    }

    let tokens = lex_lua(source)?;
    let mut index = 0;
    while index < tokens.len() {
        if let (
            Some(LuaToken::Identifier(name)),
            Some(LuaToken::Symbol('=')),
            Some(LuaToken::String(value)),
        ) = (
            tokens.get(index),
            tokens.get(index + 1),
            tokens.get(index + 2),
        ) && name == "kb_options"
        {
            options.push(value.clone());
            index += 3;
            continue;
        }

        let Some((import, consumed)) = parse_lua_import_at(&tokens, index)? else {
            index += 1;
            continue;
        };
        let Some(imported_path) = resolve_lua_import(&path, &import, files)? else {
            index += consumed;
            continue;
        };
        if import.loader == "require" && !required.insert(imported_path.clone()) {
            index += consumed;
            continue;
        }
        let imported_source = files
            .read_to_string(&imported_path)
            .map_err(|detail| {
                format!(
                    "cannot read imported Lua file {}: {detail}",
                    imported_path.display()
                )
            })?
            .ok_or_else(|| {
                format!(
                    "imported Lua file {} does not exist",
                    imported_path.display()
                )
            })?;
        collect_kb_options_in_execution_order(
            &imported_path,
            &imported_source,
            files,
            active,
            required,
            options,
        )?;
        index += consumed;
    }
    active.remove(&path);
    Ok(())
}

fn for_each_lua_source(
    path: &Path,
    source: &str,
    files: &dyn BindingFileSystem,
    visited: &mut HashSet<PathBuf>,
    visit: &mut dyn FnMut(&Path, &str) -> Result<(), String>,
) -> Result<(), String> {
    let path = normalize_path(path);
    if !visited.insert(path.clone()) {
        return Ok(());
    }

    visit(&path, source)?;
    for import in parse_lua_imports(source)? {
        let Some(imported_path) = resolve_lua_import(&path, &import, files)? else {
            continue;
        };
        let imported_source = files
            .read_to_string(&imported_path)
            .map_err(|detail| {
                format!(
                    "cannot read imported Lua file {}: {detail}",
                    imported_path.display()
                )
            })?
            .ok_or_else(|| {
                format!(
                    "imported Lua file {} does not exist",
                    imported_path.display()
                )
            })?;
        for_each_lua_source(&imported_path, &imported_source, files, visited, visit)?;
    }
    Ok(())
}

fn parse_lua_import_at(
    tokens: &[LuaToken],
    index: usize,
) -> Result<Option<(LuaImport, usize)>, String> {
    let Some(LuaToken::Identifier(loader)) = tokens.get(index) else {
        return Ok(None);
    };
    if !matches!(
        loader.as_str(),
        "dofile" | "loadfile" | "require" | "source"
    ) {
        return Ok(None);
    }
    let (path, consumed) = match tokens.get(index + 1) {
        Some(LuaToken::Symbol('(')) => match tokens.get(index + 2) {
            Some(LuaToken::String(path)) => (path, 3),
            _ if loader.as_str() == "require" => {
                return Err(format!(
                    "the Lua import {loader} must use a string literal path"
                ));
            }
            // Non-literal dofile/loadfile/source cannot be resolved; skip this
            // token so later literal requires are still walked.
            _ => return Ok(None),
        },
        Some(LuaToken::String(path)) => (path, 2),
        _ => return Ok(None),
    };
    if path.is_empty() {
        return Err(format!("the Lua import {loader} has an empty path"));
    }
    Ok(Some((
        LuaImport {
            loader: match loader.as_str() {
                "dofile" => "dofile",
                "loadfile" => "loadfile",
                "require" => "require",
                "source" => "source",
                _ => unreachable!(),
            },
            path: path.clone(),
        },
        consumed,
    )))
}

fn parse_lua_imports(source: &str) -> Result<Vec<LuaImport>, String> {
    let tokens = lex_lua(source)?;
    let mut imports = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let Some((import, consumed)) = parse_lua_import_at(&tokens, index)? else {
            index += 1;
            continue;
        };
        imports.push(import);
        index += consumed;
    }
    Ok(imports)
}

fn resolve_lua_import(
    importing_path: &Path,
    import: &LuaImport,
    files: &dyn BindingFileSystem,
) -> Result<Option<PathBuf>, String> {
    let import_path = Path::new(&import.path);
    let parent = importing_path.parent().unwrap_or_else(|| Path::new("."));
    let mut candidates = vec![if import_path.is_absolute() {
        import_path.to_owned()
    } else {
        parent.join(import_path)
    }];

    // `Path::extension` treats `hypr.input` as a file with extension `input`.
    // Lua require names use dots as module separators, so convert unless the
    // argument already names a `.lua` file.
    if import.loader == "require" && !import.path.ends_with(".lua") {
        let module_path = import.path.replace('.', "/");
        candidates.push(parent.join(format!("{module_path}.lua")));
        candidates.push(parent.join(&module_path).join("init.lua"));
    }

    for candidate in &candidates {
        if files
            .read_to_string(candidate)
            .map_err(|detail| {
                format!(
                    "cannot inspect imported Lua file {}: {detail}",
                    candidate.display()
                )
            })?
            .is_some()
        {
            return Ok(Some(normalize_path(candidate)));
        }
    }

    if import.loader == "require" {
        Ok(None)
    } else {
        Err(format!(
            "Lua import {} refers to missing file {}",
            import.loader,
            candidates
                .first()
                .map_or_else(|| import.path.clone(), |path| path.display().to_string())
        ))
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

pub fn backup_path(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("hyprland.lua"));
    let mut backup_name = OsString::from(".");
    backup_name.push(file_name);
    backup_name.push(".voisu-backup");
    path.with_file_name(backup_name)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TriggerBindingInstallReport {
    pub key: TriggerKey,
    pub changed: bool,
    pub backup_path: PathBuf,
}

pub fn install_trigger_binding(
    path: &Path,
    files: &dyn BindingFileSystem,
    hyprland: &mut dyn HyprlandController,
    prefer_caps_lock: bool,
) -> Result<TriggerBindingInstallReport, TriggerBindingError> {
    let original = files
        .read_to_string(path)
        .map_err(|detail| TriggerBindingError::File {
            action: "read",
            path: path.to_owned(),
            detail,
        })?;
    let source = original.as_deref().unwrap_or_default();
    let backup = backup_path(path);
    // Unavailable live bindings leave the source-only scan, as before.
    let live = hyprland.live_bindings().ok();
    let PlannedTriggerBinding { bindings, plan } =
        plan_trigger_binding_with_imports(path, source, files, live.as_ref(), prefer_caps_lock);
    let input_path = path.with_file_name("input.lua");
    let original_input =
        files
            .read_to_string(&input_path)
            .map_err(|detail| TriggerBindingError::File {
                action: "read",
                path: input_path,
                detail,
            })?;

    let key = match plan {
        TriggerBindingPlan::Conflicts { conflicts } => {
            return Err(TriggerBindingError::from_conflicts(conflicts));
        }
        TriggerBindingPlan::Unparseable { detail } => {
            return Err(TriggerBindingError::Unparseable { detail });
        }
        TriggerBindingPlan::DuplicateVoisu { key, origin } => {
            return Err(TriggerBindingError::DuplicateVoisuBinding { key, origin });
        }
        TriggerBindingPlan::AlreadyInstalled { key } => {
            let managed = bindings
                .iter()
                .any(|binding| binding.managed && binding.is_standalone_for(key));
            if !managed {
                verify_already_installed(hyprland, key, &backup)?;
                return Ok(TriggerBindingInstallReport {
                    key,
                    changed: false,
                    backup_path: backup,
                });
            }
            key
        }
        TriggerBindingPlan::Install { key } => key,
    };
    let ordered_kb_options = if key == CAPS_LOCK {
        match collect_reachable_kb_options(path, source, files) {
            Ok(options) => options,
            Err(detail) => return Err(TriggerBindingError::Unparseable { detail }),
        }
    } else {
        Vec::new()
    };

    let updated = match desired_hyprland_source(
        source,
        key,
        original_input.as_deref().unwrap_or(""),
        &ordered_kb_options,
    ) {
        Ok(updated) => updated,
        Err(detail) => return Err(TriggerBindingError::Unparseable { detail }),
    };
    if updated == source {
        verify_already_installed(hyprland, key, &backup)?;
        return Ok(TriggerBindingInstallReport {
            key,
            changed: false,
            backup_path: backup,
        });
    }

    // Errors that were already there must not block setup; only errors the
    // edit introduces do. Unknown errors (no `hyprctl`, bad output) are not a
    // failure: the live binding check below still runs.
    let errors_before = hyprland.config_errors().ok();

    files
        .write_atomic(&backup, source)
        .map_err(|detail| TriggerBindingError::File {
            action: "save a recoverable backup",
            path: backup.clone(),
            detail,
        })?;

    if let Err(detail) = files.write_atomic(path, &updated) {
        let restore_error = restore_original(files, path, original.as_deref()).err();
        return Err(TriggerBindingError::File {
            action: "install the Hyprland binding",
            path: path.to_owned(),
            detail: restore_error
                .map(|restore| format!("{detail}; automatic restore failed: {restore}"))
                .unwrap_or(detail),
        });
    }

    if let Err(detail) = hyprland.reload() {
        let restore_error = restore_original_and_reload(files, path, original.as_deref(), hyprland);
        return Err(TriggerBindingError::ReloadFailed {
            detail,
            backup_path: backup,
            restore_error,
        });
    }

    if let Some(before) = errors_before
        && let Ok(after) = hyprland.config_errors()
    {
        let new_errors = new_config_errors(&before, &after);
        if !new_errors.is_empty() {
            let restore_error =
                restore_original_and_reload(files, path, original.as_deref(), hyprland);
            return Err(TriggerBindingError::ReloadFailed {
                detail: format!(
                    "Hyprland reported a configuration error after Voisu added the {} ({}) bind: {}",
                    key.label,
                    key.code,
                    new_errors.join("; ")
                ),
                backup_path: backup,
                restore_error,
            });
        }
    }

    match hyprland.binding_is_installed(key.code, VOISU_TOGGLE_COMMAND) {
        Ok(true) => Ok(TriggerBindingInstallReport {
            key,
            changed: true,
            backup_path: backup,
        }),
        Ok(false) => {
            // Read the table before rolling back so the message says what
            // Hyprland actually loaded.
            let status = hyprland.live_bindings().ok().and_then(|payload| {
                live_trigger_status(&payload, key.code, VOISU_TOGGLE_COMMAND, true)
            });
            let restore_error =
                restore_original_and_reload(files, path, original.as_deref(), hyprland);
            Err(TriggerBindingError::VerificationFailed {
                detail: verification_failure_detail(key, status.as_ref()),
                backup_path: backup,
                restore_error,
            })
        }
        Err(detail) => {
            let restore_error =
                restore_original_and_reload(files, path, original.as_deref(), hyprland);
            Err(TriggerBindingError::VerificationFailed {
                detail,
                backup_path: backup,
                restore_error,
            })
        }
    }
}

fn verification_failure_detail(key: TriggerKey, status: Option<&LiveTriggerStatus>) -> String {
    let target = format!("{} ({})", key.label, key.code);
    match status {
        Some(status) if !status.others.is_empty() => {
            let others = status
                .others
                .iter()
                .map(|(description, command)| format!("{description} -> {command}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "another binding on {target} shadows the Trigger Key: {others}; remove it before the Trigger Key can work"
            )
        }
        Some(status) if status.voisu == 0 => format!(
            "Hyprland reloaded but loaded no `{VOISU_TRIGGER_DESCRIPTION}` binding on {target}; check `hyprctl configerrors`"
        ),
        Some(status) => format!(
            "Hyprland loaded {} `{VOISU_TRIGGER_DESCRIPTION}` bindings on {target}; delete the hand-written Voisu bind outside Voisu's managed block",
            status.voisu
        ),
        None => format!(
            "Hyprland did not report exactly one `{VOISU_TRIGGER_DESCRIPTION}` binding on {target} with no other binding on that key"
        ),
    }
}

fn verify_already_installed(
    hyprland: &mut dyn HyprlandController,
    key: TriggerKey,
    backup: &Path,
) -> Result<(), TriggerBindingError> {
    if let Err(detail) = hyprland.reload() {
        return Err(TriggerBindingError::ReloadFailed {
            detail,
            backup_path: backup.to_owned(),
            restore_error: None,
        });
    }
    let verified = hyprland
        .binding_is_installed(key.code, VOISU_TOGGLE_COMMAND)
        .map_err(|detail| TriggerBindingError::VerificationFailed {
            detail,
            backup_path: backup.to_owned(),
            restore_error: None,
        })?;
    if verified {
        Ok(())
    } else {
        Err(TriggerBindingError::VerificationFailed {
            detail: format!(
                "{} ({}) is managed by Voisu but Hyprland does not report exactly one binding for it with no other default-submap binding claiming the same key",
                key.label, key.code
            ),
            backup_path: backup.to_owned(),
            restore_error: None,
        })
    }
}

fn restore_original(
    files: &dyn BindingFileSystem,
    path: &Path,
    original: Option<&str>,
) -> Result<(), String> {
    match original {
        Some(contents) => files.write_atomic(path, contents),
        None => files.remove_file(path),
    }
}

fn restore_original_and_reload(
    files: &dyn BindingFileSystem,
    path: &Path,
    original: Option<&str>,
    hyprland: &mut dyn HyprlandController,
) -> Option<String> {
    if let Err(detail) = restore_original(files, path, original) {
        return Some(detail);
    }
    hyprland
        .reload()
        .err()
        .map(|detail| format!("reloading the restored configuration failed: {detail}"))
}

fn desired_hyprland_source(
    source: &str,
    key: TriggerKey,
    input_source: &str,
    ordered_kb_options: &[String],
) -> Result<String, String> {
    let kb_options = if key == CAPS_LOCK {
        // input.lua is a special sibling that may be loaded independently of
        // the active root. The remaining entries follow the root's execution
        // order, including each imported Lua file at its call site.
        let existing = ordered_kb_options
            .last()
            .cloned()
            .or_else(|| kb_options_values(input_source).into_iter().next_back());
        Some(merge_caps_lock_kb_options(existing))
    } else {
        None
    };
    append_managed_binding(source, key, kb_options.as_deref())
}

fn append_managed_binding(
    source: &str,
    key: TriggerKey,
    kb_options: Option<&str>,
) -> Result<String, String> {
    let mut content = remove_managed_blocks(source)?;
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    if !content.is_empty() && !content.ends_with("\n\n") {
        content.push('\n');
    }
    content.push_str(BEGIN_MARKER);
    content.push('\n');
    if let Some(kb_options) = kb_options {
        // Stock Hyprland Lua has no Omarchy package.path, so a sibling
        // require("hypr.input") is a hard error. Last-wins hl.config here
        // applies Caps Lock kb_options without loading another file.
        content.push_str("-- Caps Lock is the Trigger Key; disable lock on that key.\n");
        content.push_str("hl.config({\n");
        content.push_str("  input = {\n");
        content.push_str(&format!("    kb_options = \"{kb_options}\",\n"));
        content.push_str("  },\n");
        content.push_str("})\n");
    }
    // Plain Hyprland Lua: Omarchy's `o.bind` is only a wrapper around this
    // call, and without Omarchy `o` is nil and the whole config fails.
    content.push_str(&format!(
        "hl.bind(\"{}\", hl.dsp.exec_cmd(\"{VOISU_TOGGLE_COMMAND}\"), {{ description = \"{VOISU_TRIGGER_DESCRIPTION}\" }})\n",
        key.code
    ));
    content.push_str(END_MARKER);
    content.push('\n');
    Ok(content)
}

#[cfg(test)]
fn last_kb_options(sources: &[&str]) -> Option<String> {
    sources
        .iter()
        .rev()
        .find_map(|source| kb_options_values(source).into_iter().next_back())
}

fn kb_options_values(source: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut rest = source;
    while let Some(index) = rest.find("kb_options") {
        rest = &rest[index + "kb_options".len()..];
        let trimmed = rest.trim_start();
        let Some(trimmed) = trimmed.strip_prefix('=') else {
            continue;
        };
        let trimmed = trimmed.trim_start();
        let quote = match trimmed.chars().next() {
            Some('"') => '"',
            Some('\'') => '\'',
            _ => continue,
        };
        let inner = &trimmed[1..];
        if let Some(end) = inner.find(quote) {
            values.push(inner[..end].to_owned());
        }
    }
    values
}

fn merge_caps_lock_kb_options(existing: Option<String>) -> String {
    let mut kept = Vec::new();
    if let Some(existing) = existing {
        for option in existing.split(',') {
            let option = option.trim();
            if option.is_empty()
                || option == "compose:caps"
                || option.starts_with("caps:")
                || option == BOTH_CAPSLOCK_CANCEL
                || option == "shift:both_capslock"
            {
                continue;
            }
            if !kept.iter().any(|kept: &String| kept == option) {
                kept.push(option.to_owned());
            }
        }
    }
    let mut result = vec![CAPS_NONE.to_owned(), BOTH_CAPSLOCK_CANCEL.to_owned()];
    result.extend(kept);
    result.join(",")
}

fn remove_managed_blocks(source: &str) -> Result<String, String> {
    Ok(split_lua_chunks(source)?
        .into_iter()
        .filter(|(_, managed)| !managed)
        .map(|(chunk, _)| chunk)
        .collect())
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum LuaToken {
    Identifier(String),
    String(String),
    Number(String),
    Symbol(char),
}

type ParsedBindArguments = (String, String, String, Option<String>, Option<Vec<String>>);

fn parse_lua_chunk(
    source: &str,
    managed: bool,
    include_hl_bind: bool,
) -> Result<Vec<LuaBinding>, String> {
    let tokens = lex_lua(source)?;
    let mut bindings = Vec::new();
    let mut index = 0;
    while index + 3 < tokens.len() {
        let bind_object = match (
            &tokens[index],
            &tokens[index + 1],
            &tokens[index + 2],
            &tokens[index + 3],
        ) {
            (
                LuaToken::Identifier(object),
                LuaToken::Symbol('.'),
                LuaToken::Identifier(method),
                LuaToken::Symbol('('),
            ) if method == "bind" => Some(object.as_str()),
            _ => None,
        };
        if include_hl_bind && bind_object == Some("hl") {
            let (binding, next) = parse_hl_bind_call(&tokens, index + 3, managed)?;
            bindings.extend(binding);
            index = next;
            continue;
        }
        if bind_object != Some("o") {
            index += 1;
            continue;
        }
        match parse_bind_arguments(&tokens[index + 4..]) {
            Ok(Some((key, description, command, mut dispatcher, mut dispatcher_arguments))) => {
                if let Some((helper, arguments)) = bound_field_helper(&tokens, index) {
                    dispatcher = Some(helper);
                    dispatcher_arguments = Some(arguments);
                }
                bindings.push(LuaBinding {
                    key,
                    description,
                    command,
                    dispatcher,
                    dispatcher_arguments,
                    managed,
                    origin: None,
                });
                index += 4;
            }
            // Computed chords (`"SUPER + " .. key`) and Lua callbacks on
            // combination keys are not Caps Lock occupancy. Skip the call.
            Ok(None) => index = matching_parenthesis(&tokens, index + 3)?,
            Err(error) => match tokens.get(index + 4) {
                Some(LuaToken::String(key)) if !occupies_preferred_trigger_key(key) => {
                    index = matching_parenthesis(&tokens, index + 3)?;
                }
                _ => return Err(error),
            },
        }
    }
    Ok(bindings)
}

/// Parses a plain Hyprland `hl.bind(<key>, <dispatcher>, { description = .. })`
/// call whose `(` is at `open_index`. Returns the binding (when the key is a
/// string literal) and the index after the call. Computed keys such as
/// `mods .. " + code:" .. code` are skipped rather than failing the whole
/// config: the live `hyprctl binds -j` table covers what source parsing
/// cannot see. The command is the string of an exact
/// `hl.dsp.exec_cmd("...")` dispatcher, otherwise `<Lua dispatcher>`.
fn parse_hl_bind_call(
    tokens: &[LuaToken],
    open_index: usize,
    managed: bool,
) -> Result<(Option<LuaBinding>, usize), String> {
    let after_call = matching_parenthesis(tokens, open_index)?;
    let arguments = &tokens[open_index + 1..after_call - 1];
    let (Some(LuaToken::String(key)), Some(LuaToken::Symbol(','))) =
        (arguments.first(), arguments.get(1))
    else {
        return Ok((None, after_call));
    };

    // Split the remaining arguments at top-level commas.
    let rest = &arguments[2..];
    let mut depth = 0_i32;
    let mut dispatcher_end = rest.len();
    for (index, token) in rest.iter().enumerate() {
        match token {
            LuaToken::Symbol('(' | '{' | '[') => depth += 1,
            LuaToken::Symbol(')' | '}' | ']') => depth -= 1,
            LuaToken::Symbol(',') if depth == 0 => {
                dispatcher_end = index;
                break;
            }
            _ => {}
        }
    }
    let dispatcher = &rest[..dispatcher_end];
    let command = match dispatcher {
        [
            LuaToken::Identifier(hl),
            LuaToken::Symbol('.'),
            LuaToken::Identifier(dsp),
            LuaToken::Symbol('.'),
            LuaToken::Identifier(exec_cmd),
            LuaToken::Symbol('('),
            LuaToken::String(command),
            LuaToken::Symbol(')'),
        ] if hl == "hl" && dsp == "dsp" && exec_cmd == "exec_cmd" => command.clone(),
        _ => "<Lua dispatcher>".to_owned(),
    };
    let options = rest.get(dispatcher_end + 1..).unwrap_or_default();
    let description = options
        .windows(3)
        .find_map(|window| match window {
            [
                LuaToken::Identifier(name),
                LuaToken::Symbol('='),
                LuaToken::String(value),
            ] if name == "description" => Some(value.clone()),
            _ => None,
        })
        .unwrap_or_default();
    Ok((
        Some(LuaBinding {
            key: key.clone(),
            description,
            command,
            dispatcher: None,
            dispatcher_arguments: None,
            managed,
            origin: None,
        }),
        after_call,
    ))
}

/// Omarchy 4.6 stores its paste helper in a field before binding it:
///
/// ```lua
/// o.universal_paste = universal_clipboard_shortcut("CTRL", "V", "CTRL SHIFT", "V")
/// o.bind("SUPER + V", "Universal paste", o.universal_paste)
/// ```
///
/// For an `o.bind` at `bind_index` whose third argument is exactly `o.<field>`,
/// returns the helper name and string arguments of the last assignment to that
/// field earlier in the same chunk. That assignment is the value the bind
/// captured. It must be a plain `<helper>("..", ...)` call that ends the
/// statement; any other shape, or no earlier assignment, returns `None` so the
/// binding stays unverified.
fn bound_field_helper(tokens: &[LuaToken], bind_index: usize) -> Option<(String, Vec<String>)> {
    let field = match tokens.get(bind_index + 4..bind_index + 11)? {
        [
            LuaToken::String(_),
            LuaToken::Symbol(','),
            LuaToken::String(_),
            LuaToken::Symbol(','),
            LuaToken::Identifier(object),
            LuaToken::Symbol('.'),
            LuaToken::Identifier(field),
        ] if object == "o" => field,
        _ => return None,
    };
    if !matches!(tokens.get(bind_index + 11), Some(LuaToken::Symbol(')'))) {
        return None;
    }

    let assignment = (0..bind_index).rev().find(|&start| {
        matches!(
            tokens.get(start..start + 4),
            Some([
                LuaToken::Identifier(object),
                LuaToken::Symbol('.'),
                LuaToken::Identifier(name),
                LuaToken::Symbol('='),
            ]) if object == "o" && name == field
        ) && !matches!(tokens.get(start + 4), Some(LuaToken::Symbol('=')))
            && !matches!(
                start
                    .checked_sub(1)
                    .and_then(|previous| tokens.get(previous)),
                Some(LuaToken::Symbol('.' | ':'))
            )
    })?;

    let LuaToken::Identifier(helper) = tokens.get(assignment + 4)? else {
        return None;
    };
    if !matches!(tokens.get(assignment + 5), Some(LuaToken::Symbol('('))) {
        return None;
    }
    let (after_call, arguments) = parse_dispatcher_arguments(tokens, assignment + 5).ok()?;
    let arguments = arguments?;
    // The lexer drops operators and brackets, so only accept a call followed by
    // the start of another statement; anything else may continue the expression.
    let ends_statement = match tokens.get(after_call) {
        Some(LuaToken::Identifier(next)) if next == "o" || next == "hl" => {
            matches!(tokens.get(after_call + 1), Some(LuaToken::Symbol('.')))
        }
        Some(LuaToken::Identifier(next)) => matches!(
            next.as_str(),
            "local" | "function" | "return" | "if" | "for" | "while" | "do" | "repeat" | "end"
        ),
        _ => false,
    };
    // A block boundary between the assignment and the bind means the assignment
    // may sit in a branch, loop or function body Lua never ran.
    let crosses_block = tokens[after_call.min(bind_index)..bind_index]
        .iter()
        .any(|token| {
            matches!(token, LuaToken::Identifier(word) if matches!(
                word.as_str(),
                "if" | "then" | "else" | "elseif" | "end" | "for" | "while" | "do"
                    | "repeat" | "until" | "function" | "goto" | "return"
            ))
        });
    (ends_statement && !crosses_block && after_call <= bind_index)
        .then(|| (helper.clone(), arguments))
}

fn occupies_preferred_trigger_key(key: &str) -> bool {
    PREFERRED_TRIGGER_KEYS.iter().any(|candidate| {
        LuaBinding {
            key: key.to_owned(),
            description: String::new(),
            command: String::new(),
            dispatcher: None,
            dispatcher_arguments: None,
            managed: false,
            origin: None,
        }
        .is_standalone_for(*candidate)
    })
}

fn parse_bind_arguments(tokens: &[LuaToken]) -> Result<Option<ParsedBindArguments>, String> {
    let mut index = 0;
    let read_string = |index: &mut usize, label: &str| -> Result<String, String> {
        let value = match tokens.get(*index) {
            Some(LuaToken::String(value)) => value.clone(),
            Some(_) => return Err(format!("the {label} must be a string literal")),
            None => return Err(format!("the {label} is missing")),
        };
        *index += 1;
        Ok(value)
    };
    let key = read_string(&mut index, "binding key")?;
    if !matches!(tokens.get(index), Some(LuaToken::Symbol(','))) {
        if occupies_preferred_trigger_key(&key) {
            return Err("the binding key must be followed by a comma".to_owned());
        }
        return Ok(None);
    }
    index += 1;
    let description = match tokens.get(index) {
        Some(LuaToken::String(value)) => {
            index += 1;
            value.clone()
        }
        Some(_) if !occupies_preferred_trigger_key(&key) => return Ok(None),
        Some(_) => return Err("the binding description must be a string literal".to_owned()),
        None => return Err("the binding description is missing".to_owned()),
    };
    if !matches!(tokens.get(index), Some(LuaToken::Symbol(','))) {
        if occupies_preferred_trigger_key(&key) {
            return Err("the binding description must be followed by a comma".to_owned());
        }
        return Ok(None);
    }
    index += 1;
    let (command, dispatcher, dispatcher_arguments) = match tokens.get(index) {
        Some(LuaToken::String(value)) => {
            index += 1;
            (value.clone(), None, None)
        }
        Some(LuaToken::Symbol(')')) => return Err("the binding command is missing".to_owned()),
        Some(LuaToken::Identifier(name)) => {
            let name = name.clone();
            index += 1;
            let arguments = if matches!(tokens.get(index), Some(LuaToken::Symbol('('))) {
                let (next, arguments) = parse_dispatcher_arguments(tokens, index)?;
                index = next;
                arguments
            } else {
                index = binding_expression_end(tokens, index)?;
                None
            };
            ("<Lua dispatcher>".to_owned(), Some(name), arguments)
        }
        Some(_) => {
            index = binding_expression_end(tokens, index)?;
            ("<Lua dispatcher>".to_owned(), None, None)
        }
        None => return Err("the binding command is missing".to_owned()),
    };
    if !matches!(tokens.get(index), Some(LuaToken::Symbol(')'))) {
        return Err("the binding command must be followed by a closing parenthesis".to_owned());
    }
    Ok(Some((
        key,
        description,
        command,
        dispatcher,
        dispatcher_arguments,
    )))
}

fn parse_dispatcher_arguments(
    tokens: &[LuaToken],
    open_index: usize,
) -> Result<(usize, Option<Vec<String>>), String> {
    let mut index = open_index + 1;
    let mut arguments = Vec::new();
    loop {
        match tokens.get(index) {
            Some(LuaToken::String(argument)) => {
                arguments.push(argument.clone());
                index += 1;
            }
            Some(LuaToken::Symbol(')')) => return Ok((index + 1, Some(arguments))),
            Some(_) => return Ok((matching_parenthesis(tokens, open_index)?, None)),
            None => return Err("the dispatcher call is missing a closing parenthesis".to_owned()),
        }
        match tokens.get(index) {
            Some(LuaToken::Symbol(',')) => index += 1,
            Some(LuaToken::Symbol(')')) => return Ok((index + 1, Some(arguments))),
            Some(_) => {
                return Err("the dispatcher arguments must be separated by commas".to_owned());
            }
            None => return Err("the dispatcher call is missing a closing parenthesis".to_owned()),
        }
    }
}

fn matching_parenthesis(tokens: &[LuaToken], open_index: usize) -> Result<usize, String> {
    let mut depth = 0;
    for (index, token) in tokens.iter().enumerate().skip(open_index) {
        match token {
            LuaToken::Symbol('(') => depth += 1,
            LuaToken::Symbol(')') => {
                depth -= 1;
                if depth == 0 {
                    return Ok(index + 1);
                }
            }
            _ => {}
        }
    }
    Err("the dispatcher call is missing a closing parenthesis".to_owned())
}

fn binding_expression_end(tokens: &[LuaToken], start_index: usize) -> Result<usize, String> {
    let mut depth = 0;
    for (index, token) in tokens.iter().enumerate().skip(start_index) {
        match token {
            LuaToken::Symbol('(') => depth += 1,
            LuaToken::Symbol(')') if depth == 0 => return Ok(index),
            LuaToken::Symbol(')') => depth -= 1,
            _ => {}
        }
    }
    Err("the binding command is missing a closing parenthesis".to_owned())
}

fn lex_lua(source: &str) -> Result<Vec<LuaToken>, String> {
    let mut chars = source.chars().peekable();
    let mut tokens = Vec::new();
    while let Some(character) = chars.next() {
        if character == '-' && chars.peek() == Some(&'-') {
            chars.next();
            if let Some(closing) = take_long_bracket_open(&mut chars) {
                skip_long_bracket(&mut chars, &closing)?;
                continue;
            }
            for character in chars.by_ref() {
                if character == '\n' {
                    break;
                }
            }
            continue;
        }
        if character == '"' || character == '\'' {
            let value = read_lua_string(&mut chars, character)?;
            tokens.push(LuaToken::String(value));
            continue;
        }
        if character == '[' {
            if let Some(closing) = take_long_bracket_open(&mut chars) {
                skip_long_bracket(&mut chars, &closing)?;
            }
            continue;
        }
        if character.is_ascii_alphabetic() || character == '_' {
            let mut identifier = String::from(character);
            while let Some(next) = chars.peek().copied() {
                if next.is_ascii_alphanumeric() || next == '_' {
                    identifier.push(next);
                    chars.next();
                } else {
                    break;
                }
            }
            tokens.push(LuaToken::Identifier(identifier));
            continue;
        }
        if character.is_ascii_digit() {
            let mut number = String::from(character);
            while let Some(next) = chars.peek().copied() {
                if next.is_ascii_digit() {
                    number.push(next);
                    chars.next();
                } else {
                    break;
                }
            }
            tokens.push(LuaToken::Number(number));
            continue;
        }
        if matches!(
            character,
            '.' | '('
                | ')'
                | ','
                | '{'
                | '}'
                | '='
                | ':'
                | '['
                | ']'
                | '+'
                | '-'
                | '*'
                | '/'
                | '%'
                | '^'
                | '#'
                | '<'
                | '>'
                | '~'
                | '&'
                | '|'
        ) {
            tokens.push(LuaToken::Symbol(character));
        }
    }
    Ok(tokens)
}

fn take_long_bracket_open(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<String> {
    let mut lookahead = chars.clone();
    let mut equals = 0;
    while lookahead.peek() == Some(&'=') {
        equals += 1;
        lookahead.next();
    }
    if lookahead.next() != Some('[') {
        return None;
    }
    *chars = lookahead;
    Some(format!("]{}]", "=".repeat(equals)))
}

fn skip_long_bracket(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    closing: &str,
) -> Result<(), String> {
    let closing: Vec<char> = closing.chars().collect();
    let mut tail = Vec::new();
    for character in chars.by_ref() {
        tail.push(character);
        if tail.ends_with(&closing) {
            return Ok(());
        }
        if tail.len() > closing.len() {
            tail.drain(..tail.len() - closing.len());
        }
    }
    Err("unterminated Lua long string or comment".to_owned())
}

fn read_lua_string(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    quote: char,
) -> Result<String, String> {
    let mut value = String::new();
    while let Some(character) = chars.next() {
        match character {
            '\\' => read_lua_escape(chars, &mut value)?,
            character if character == quote => return Ok(value),
            '\n' | '\r' => return Err("unterminated Lua string literal".to_owned()),
            character => value.push(character),
        }
    }
    Err("unterminated Lua string literal".to_owned())
}

fn read_lua_escape(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    value: &mut String,
) -> Result<(), String> {
    let Some(escaped) = chars.next() else {
        return Err("Lua string ends with an incomplete escape".to_owned());
    };
    match escaped {
        'a' => value.push('\u{7}'),
        'b' => value.push('\u{8}'),
        'f' => value.push('\u{c}'),
        'n' => value.push('\n'),
        'r' => value.push('\r'),
        't' => value.push('\t'),
        'v' => value.push('\u{b}'),
        '\\' | '"' | '\'' => value.push(escaped),
        '\n' => value.push('\n'),
        '\r' => {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            value.push('\n');
        }
        'z' => {
            while chars
                .peek()
                .is_some_and(|character| character.is_ascii_whitespace())
            {
                chars.next();
            }
        }
        'x' => {
            let high = chars.next().and_then(|character| character.to_digit(16));
            let low = chars.next().and_then(|character| character.to_digit(16));
            let Some(byte) = high.zip(low).map(|(high, low)| (high * 16 + low) as u8) else {
                return Err("Lua hexadecimal escape must contain two digits".to_owned());
            };
            value.push(byte as char);
        }
        'u' => {
            if chars.next() != Some('{') {
                return Err("Lua Unicode escape must use the form \\u{...}".to_owned());
            }
            let mut digits = String::new();
            let mut closed = false;
            for character in chars.by_ref() {
                if character == '}' {
                    closed = true;
                    break;
                }
                if !character.is_ascii_hexdigit() {
                    return Err("Lua Unicode escape contains a non-hex digit".to_owned());
                }
                digits.push(character);
            }
            let Some(codepoint) = closed
                .then(|| u32::from_str_radix(&digits, 16).ok())
                .flatten()
                .and_then(char::from_u32)
            else {
                return Err("Lua Unicode escape is invalid".to_owned());
            };
            value.push(codepoint);
        }
        character if character.is_ascii_digit() => {
            let mut digits = String::from(character);
            while digits.len() < 3 {
                let Some(next) = chars.peek().copied().filter(|next| next.is_ascii_digit()) else {
                    break;
                };
                digits.push(next);
                chars.next();
            }
            let byte = digits
                .parse::<u8>()
                .map_err(|_| "Lua decimal escape is outside the byte range".to_owned())?;
            value.push(byte as char);
        }
        other => {
            return Err(format!("unsupported Lua escape sequence \\\\{other}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    struct FakeHyprland {
        reload_results: Vec<bool>,
        reload_calls: usize,
        verification_succeeds: bool,
    }

    impl FakeHyprland {
        fn new(reload_results: &[bool], verification_succeeds: bool) -> Self {
            Self {
                reload_results: reload_results.to_vec(),
                reload_calls: 0,
                verification_succeeds,
            }
        }
    }

    impl HyprlandController for FakeHyprland {
        fn reload(&mut self) -> Result<(), String> {
            let succeeds = self
                .reload_results
                .get(self.reload_calls)
                .copied()
                .unwrap_or(false);
            self.reload_calls += 1;
            succeeds
                .then_some(())
                .ok_or_else(|| "reload failed".to_owned())
        }

        fn binding_is_installed(&mut self, _key: &str, _command: &str) -> Result<bool, String> {
            Ok(self.verification_succeeds)
        }
    }

    fn config_dir() -> (TempDir, std::path::PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("hyprland.lua");
        (directory, path)
    }

    fn managed_bind_line(code: &str) -> String {
        format!(
            "hl.bind(\"{code}\", hl.dsp.exec_cmd(\"voisu toggle\"), {{ description = \"Voisu dictation\" }})"
        )
    }

    fn managed_block(source: &str) -> &str {
        let start = source.find(BEGIN_MARKER).expect("managed begin marker");
        let end = source.find(END_MARKER).expect("managed end marker") + END_MARKER.len();
        &source[start..end]
    }

    fn assert_caps_lock_managed_block(source: &str) {
        let block = managed_block(source);
        assert!(
            !block.contains("require("),
            "managed trigger block must not require a sibling file: {block}"
        );
        assert!(
            !block.contains("require(\"hypr.input\")") && !block.contains("require(\"input\")"),
            "managed trigger block must not load input.lua: {block}"
        );
        assert!(block.contains(&managed_bind_line("code:66")), "{block}");
        let last = last_kb_options(&[block]).expect("managed kb_options");
        assert!(
            last.split(',').map(str::trim).any(|part| part == CAPS_NONE),
            "last-wins kb_options must include {CAPS_NONE}: {last}"
        );
        assert!(
            last.split(',')
                .map(str::trim)
                .any(|part| part == BOTH_CAPSLOCK_CANCEL),
            "last-wins kb_options must keep {BOTH_CAPSLOCK_CANCEL}: {last}"
        );
    }

    fn assert_right_alt_managed_block(source: &str) {
        let block = managed_block(source);
        assert!(block.contains(&managed_bind_line("code:108")), "{block}");
        assert!(
            !block.contains("kb_options"),
            "Right Alt must not inject kb_options: {block}"
        );
        assert!(
            !block.contains("require("),
            "Right Alt must not inject a require: {block}"
        );
    }

    #[test]
    fn lua_parser_keeps_combinations_out_of_standalone_conflicts() {
        let source = r#"
-- o.bind("code:64", "comment", "not a binding")
o.bind("ALT, code:64", "Alt Tab", "workspace next")
o.bind(
    "code:108",
    "Open terminal",
    "kitty"
)
"#;

        let bindings = parse_lua_bindings(source).unwrap();

        assert_eq!(bindings.len(), 2);
        assert!(!bindings[0].is_standalone());
        assert_eq!(bindings[0].description, "Alt Tab");
        assert!(bindings[1].is_standalone());
        assert_eq!(bindings[1].key, "code:108");
        assert_eq!(bindings[1].command, "kitty");
    }

    #[test]
    fn keysym_aliases_occupy_the_same_physical_trigger_keys() {
        let source = r#"
o.bind("Caps_Lock", "Launch terminal", "kitty")
o.bind("ALT, Alt_R", "Modified right alt", "workspace next")
"#;

        assert_eq!(
            plan_trigger_binding(source, true),
            TriggerBindingPlan::Install { key: RIGHT_ALT }
        );

        let both = r#"
o.bind("caps_lock", "Launch terminal", "kitty")
o.bind("Alt_R", "Launcher", "launcher")
"#;
        let TriggerBindingPlan::Conflicts { conflicts } = plan_trigger_binding(both, true) else {
            panic!("Caps_Lock and Alt_R must occupy the preferred physical keys");
        };
        assert_eq!(conflicts.len(), 2);
        assert_eq!(conflicts[0].candidate, CAPS_LOCK);
        assert_eq!(conflicts[1].candidate, RIGHT_ALT);
    }

    #[test]
    fn left_alt_is_not_a_setup_candidate() {
        let source = r#"
o.bind("code:64", "Launch terminal", "kitty")
o.bind("ALT, code:108", "Modified right alt", "workspace next")
"#;

        assert_eq!(
            plan_trigger_binding(source, true),
            TriggerBindingPlan::Install { key: CAPS_LOCK }
        );
        assert!(
            !LuaBinding {
                key: "ALT, code:64".to_owned(),
                description: "Alt Tab".to_owned(),
                command: "workspace next".to_owned(),
                dispatcher: None,
                dispatcher_arguments: None,
                managed: false,
                origin: None,
            }
            .is_standalone()
        );
    }

    #[test]
    fn caps_lock_conflict_falls_back_to_right_alt() {
        let source = r#"
o.bind("code:66", "Launch terminal", "kitty")
o.bind("ALT, code:108", "Modified right alt", "workspace next")
"#;

        assert_eq!(
            plan_trigger_binding(source, true),
            TriggerBindingPlan::Install { key: RIGHT_ALT }
        );
    }

    #[test]
    fn declining_caps_lock_installs_right_alt() {
        assert_eq!(
            plan_trigger_binding("", false),
            TriggerBindingPlan::Install { key: RIGHT_ALT }
        );
    }

    #[test]
    fn exact_bindings_with_lua_dispatchers_are_still_conflicts() {
        let source = r#"
o.bind("code:66", "Terminal", { omarchy = "terminal" })
o.bind("code:108", "Launcher", hl.dsp.exec_cmd("launcher"))
"#;

        let TriggerBindingPlan::Conflicts { conflicts } = plan_trigger_binding(source, true) else {
            panic!("non-string dispatchers must not leave exact keys available");
        };
        assert_eq!(conflicts.len(), 2);
        assert_eq!(conflicts[0].description, "Terminal");
        assert_eq!(conflicts[0].command, "<Lua dispatcher>");
        assert_eq!(conflicts[1].description, "Launcher");
        assert_eq!(conflicts[1].command, "<Lua dispatcher>");
    }

    #[test]
    fn managed_binding_does_not_hide_a_new_user_conflict() {
        let source = format!(
            "{BEGIN_MARKER}\no.bind(\"code:66\", \"Voisu dictation\", \"voisu toggle\")\n{END_MARKER}\no.bind(\"code:108\", \"Launcher\", \"launcher\")\n"
        );

        assert_eq!(
            plan_trigger_binding(&source, true),
            TriggerBindingPlan::AlreadyInstalled { key: CAPS_LOCK }
        );
    }

    #[test]
    fn same_key_user_binding_is_not_accepted_as_already_installed() {
        let source = format!(
            "{BEGIN_MARKER}\no.bind(\"code:66\", \"Voisu dictation\", \"voisu toggle\")\n{END_MARKER}\no.bind(\"code:66\", \"Launcher\", \"launcher\")\n"
        );

        assert_eq!(
            plan_trigger_binding(&source, true),
            TriggerBindingPlan::Install { key: RIGHT_ALT }
        );

        let both_keys_user_owned =
            format!("{source}o.bind(\"code:108\", \"Lock\", \"loginctl lock-session\")\n");
        let TriggerBindingPlan::Conflicts { conflicts } =
            plan_trigger_binding(&both_keys_user_owned, true)
        else {
            panic!("a same-key user binding must not hide conflicts behind AlreadyInstalled");
        };
        assert_eq!(conflicts.len(), 2);
        assert_eq!(conflicts[0].candidate, CAPS_LOCK);
        assert_eq!(conflicts[1].candidate, RIGHT_ALT);
    }

    #[test]
    fn unparseable_candidate_binding_fails_closed() {
        let source = r#"
local caps_lock = "code:66"
o.bind(caps_lock, "Terminal", "kitty")
"#;

        let TriggerBindingPlan::Unparseable { detail } = plan_trigger_binding(source, true) else {
            panic!("a dynamic candidate key must not be treated as free");
        };
        assert!(detail.contains("binding key"));
    }

    #[test]
    fn concatenated_combination_binds_are_skipped_without_hiding_caps_lock() {
        let source = r#"
o.bind("code:66", "Voisu dictation", "voisu toggle")
o.bind(
  "SUPER + " .. key,
  "Switch both monitors to desktop " .. desktop,
  function() paired_desktop_switch(desktop) end
)
o.bind("SUPER + TAB", "Next two-monitor desktop", function() paired_desktop_cycle(1) end)
o.bind("SUPER + CTRL + TAB", "Former two-monitor desktop", paired_desktop_former)
"#;

        assert_eq!(
            plan_trigger_binding(source, true),
            TriggerBindingPlan::AlreadyInstalled { key: CAPS_LOCK }
        );
    }

    #[test]
    fn concatenated_caps_lock_key_still_fails_closed() {
        let source = r#"o.bind("code:66" .. suffix, "Terminal", "kitty")"#;
        let TriggerBindingPlan::Unparseable { detail } = plan_trigger_binding(source, true) else {
            panic!("concatenating a Caps Lock code must not look free");
        };
        assert!(detail.contains("comma"), "{detail}");
    }

    #[test]
    fn imported_lua_bindings_are_checked_before_installing() {
        let (_directory, path) = config_dir();
        let imported = path.with_file_name("bindings.lua");
        fs::write(&path, "dofile(\"bindings.lua\")\n").unwrap();
        fs::write(
            &imported,
            "o.bind(\"code:66\", \"Launch terminal\", \"kitty\")\n",
        )
        .unwrap();
        let original = fs::read_to_string(&path).unwrap();
        let mut hyprland = FakeHyprland::new(&[true], true);
        let report = install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true)
            .expect("an imported Caps Lock binding must force the Right Alt fallback");

        assert_eq!(report.key, RIGHT_ALT);
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.starts_with(&(original + "\n-- BEGIN VOISU MANAGED TRIGGER\n")));
        assert!(updated.contains("code:108"));
        assert_right_alt_managed_block(&updated);
        assert_eq!(hyprland.reload_calls, 1);
    }

    #[test]
    fn parenthesis_free_lua_imports_are_scanned() {
        let imports = parse_lua_imports(r#"require "bindings" dofile 'extra.lua'"#).unwrap();
        assert_eq!(
            imports,
            vec![
                LuaImport {
                    loader: "require",
                    path: "bindings".to_owned(),
                },
                LuaImport {
                    loader: "dofile",
                    path: "extra.lua".to_owned(),
                },
            ]
        );

        let (_directory, path) = config_dir();
        let imported = path.with_file_name("bindings.lua");
        fs::write(&path, "require \"bindings\"\n").unwrap();
        fs::write(
            &imported,
            "o.bind(\"code:66\", \"Launch terminal\", \"kitty\")\n",
        )
        .unwrap();
        let source = fs::read_to_string(&path).unwrap();

        assert_eq!(
            plan_trigger_binding_with_imports(&path, &source, &LocalBindingFileSystem, None, true)
                .plan,
            TriggerBindingPlan::Install { key: RIGHT_ALT }
        );
    }

    #[test]
    fn non_string_lua_import_args_fail_closed() {
        let error = parse_lua_imports(r#"require(module_name)"#).unwrap_err();
        assert!(error.contains("string literal"));
    }

    const OMARCHY_BOOTSTRAP_DOFILE: &str = r#"dofile((os.getenv("OMARCHY_PATH") or "/usr/share/omarchy") .. "/default/hypr/bootstrap.lua")"#;

    #[test]
    fn omarchy_bootstrap_dofile_is_skipped_and_later_requires_are_found() {
        let source = format!("{OMARCHY_BOOTSTRAP_DOFILE}\nrequire(\"hypr.bindings\")\n");
        assert_eq!(
            parse_lua_imports(&source).unwrap(),
            vec![LuaImport {
                loader: "require",
                path: "hypr.bindings".to_owned(),
            }]
        );
    }

    #[test]
    fn non_literal_dofile_and_loadfile_skip_while_require_stays_fail_closed() {
        assert_eq!(
            parse_lua_imports(
                r#"dofile(os.getenv("X")) loadfile(foo) source(bar) require("hypr.bindings")"#
            )
            .unwrap(),
            vec![LuaImport {
                loader: "require",
                path: "hypr.bindings".to_owned(),
            }]
        );
        let error =
            parse_lua_imports(r#"dofile(os.getenv("X")) require(module_name)"#).unwrap_err();
        assert!(error.contains("string literal"));
        let empty = parse_lua_imports(r#"dofile("")"#).unwrap_err();
        assert!(empty.contains("empty path"));
    }

    #[test]
    fn omarchy_bootstrap_dofile_does_not_hide_sibling_caps_lock_occupancy() {
        let (_directory, path) = config_dir();
        fs::write(
            &path,
            format!("{OMARCHY_BOOTSTRAP_DOFILE}\nrequire(\"hypr.bindings\")\n"),
        )
        .unwrap();
        fs::write(
            path.with_file_name("bindings.lua"),
            "o.bind(\"code:66\", \"Launch terminal\", \"kitty\")\n",
        )
        .unwrap();
        let source = fs::read_to_string(&path).unwrap();

        assert_eq!(
            plan_trigger_binding_with_imports(&path, &source, &LocalBindingFileSystem, None, true)
                .plan,
            TriggerBindingPlan::Install { key: RIGHT_ALT }
        );
    }

    #[test]
    fn omarchy_bootstrap_dofile_does_not_hide_reachable_kb_options() {
        let (directory, path) = config_dir();
        fs::create_dir(directory.path().join("hypr")).unwrap();
        fs::write(
            &path,
            format!("{OMARCHY_BOOTSTRAP_DOFILE}\nrequire(\"hypr.input\")\n"),
        )
        .unwrap();
        fs::write(
            directory.path().join("hypr").join("input.lua"),
            "hl.config({\n  input = {\n    kb_options = \"compose:caps,grp:alt_shift_toggle\",\n  },\n})\n",
        )
        .unwrap();
        let source = fs::read_to_string(&path).unwrap();
        let options =
            collect_reachable_kb_options(&path, &source, &LocalBindingFileSystem).unwrap();

        assert_eq!(
            options.last().map(String::as_str),
            Some("compose:caps,grp:alt_shift_toggle")
        );
        let occupancy = inspect_trigger_occupancy(&path, &source, &LocalBindingFileSystem).unwrap();
        assert!(occupancy.compose_caps);
        assert!(occupancy.unmanaged_caps_lock.is_none());
    }

    #[test]
    fn sibling_input_lua_kb_options_are_visible_when_not_imported() {
        let (_directory, path) = config_dir();
        fs::write(&path, "-- stock hyprland.lua\n").unwrap();
        fs::write(
            path.with_file_name("input.lua"),
            "kb_options = \"compose:caps\"\n",
        )
        .unwrap();
        let source = fs::read_to_string(&path).unwrap();
        let occupancy = inspect_trigger_occupancy(&path, &source, &LocalBindingFileSystem).unwrap();
        assert!(occupancy.compose_caps);
    }

    #[test]
    fn unmanaged_voisu_toggle_on_caps_lock_is_already_installed_when_preferred() {
        let source = r#"o.bind("code:66", "Voisu dictation", "voisu toggle")"#;
        assert_eq!(
            plan_trigger_binding(source, true),
            TriggerBindingPlan::AlreadyInstalled { key: CAPS_LOCK }
        );
        // Declining Caps Lock would add a Right Alt Voisu bind next to the
        // hand-written Caps Lock one: refuse and name the bind to delete.
        assert_eq!(
            plan_trigger_binding(source, false),
            TriggerBindingPlan::DuplicateVoisu {
                key: CAPS_LOCK,
                origin: None
            }
        );
    }

    #[test]
    fn require_skips_a_module_directory_and_loads_lua_candidates() {
        let (directory, path) = config_dir();
        fs::create_dir(directory.path().join("bindings")).unwrap();
        fs::write(
            directory.path().join("bindings.lua"),
            "o.bind(\"code:66\", \"Launch terminal\", \"kitty\")\n",
        )
        .unwrap();
        fs::write(&path, "require(\"bindings\")\n").unwrap();
        let source = fs::read_to_string(&path).unwrap();

        assert_eq!(
            plan_trigger_binding_with_imports(&path, &source, &LocalBindingFileSystem, None, true)
                .plan,
            TriggerBindingPlan::Install { key: RIGHT_ALT }
        );

        fs::remove_file(directory.path().join("bindings.lua")).unwrap();
        fs::write(
            directory.path().join("bindings").join("init.lua"),
            "o.bind(\"code:66\", \"Launch terminal\", \"kitty\")\n",
        )
        .unwrap();

        assert_eq!(
            plan_trigger_binding_with_imports(&path, &source, &LocalBindingFileSystem, None, true)
                .plan,
            TriggerBindingPlan::Install { key: RIGHT_ALT }
        );
    }

    #[test]
    fn missing_dofile_import_fails_closed() {
        let (directory, path) = config_dir();
        fs::create_dir(directory.path().join("missing")).unwrap();
        let missing_file = plan_trigger_binding_with_imports(
            &path,
            "dofile(\"absent.lua\")\n",
            &LocalBindingFileSystem,
            None,
            true,
        )
        .plan;
        let TriggerBindingPlan::Unparseable { detail } = missing_file else {
            panic!("a missing dofile must not be treated as success");
        };
        assert!(detail.contains("missing file"));

        let directory_target = plan_trigger_binding_with_imports(
            &path,
            "dofile(\"missing\")\n",
            &LocalBindingFileSystem,
            None,
            true,
        )
        .plan;
        let TriggerBindingPlan::Unparseable { detail } = directory_target else {
            panic!("dofile of a directory must not be treated as success");
        };
        assert!(detail.contains("missing file"));
    }

    #[test]
    fn long_bracket_utf8_content_does_not_panic() {
        let source = "--[[é]]\no.bind(\"code:64\", \"Launch terminal\", \"kitty\")\n";
        let bindings = parse_lua_bindings(source).expect("multibyte long comments must stay UTF-8");
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].key, "code:64");
        assert_eq!(
            plan_trigger_binding("local docs = [[é]]\n", true),
            TriggerBindingPlan::Install { key: CAPS_LOCK }
        );
    }

    #[test]
    fn marker_like_lines_inside_lua_long_strings_are_not_managed_blocks() {
        let source = r#"
local documentation = [[
-- BEGIN VOISU MANAGED TRIGGER
-- END VOISU MANAGED TRIGGER
]]
"#;

        assert_eq!(
            plan_trigger_binding(source, true),
            TriggerBindingPlan::Install { key: CAPS_LOCK }
        );
    }

    #[test]
    fn unbalanced_managed_markers_fail_closed() {
        let source =
            format!("{BEGIN_MARKER}\no.bind(\"code:64\", \"Voisu dictation\", \"voisu toggle\")\n");

        let TriggerBindingPlan::Unparseable { detail } = plan_trigger_binding(&source, true) else {
            panic!("an unmatched managed marker must not be accepted");
        };
        assert!(detail.contains("no matching end marker"));
    }

    #[test]
    fn stale_managed_binding_is_not_accepted_as_voisu() {
        let source = format!(
            "{BEGIN_MARKER}\no.bind(\"code:66\", \"Voisu dictation\", \"kitty\")\n{END_MARKER}\n"
        );

        let TriggerBindingPlan::Unparseable { detail } = plan_trigger_binding(&source, true) else {
            panic!("a managed binding with a different command must not be accepted");
        };
        assert!(detail.contains("expected description or command"));
    }

    #[test]
    fn lua_hex_escapes_are_decoded_before_conflict_detection() {
        let source = r#"o.bind("code\x3a66", "Launch terminal", "kitty")
o.bind("code:108", "Launcher", "launcher")"#;

        let TriggerBindingPlan::Conflicts { conflicts } = plan_trigger_binding(source, true) else {
            panic!("a Lua hexadecimal escape must still occupy Caps Lock");
        };
        assert_eq!(conflicts[0].candidate, CAPS_LOCK);
    }

    #[test]
    fn hyprland_verification_requires_an_exact_unmodified_exec_binding() {
        let installed = serde_json::json!([
            {
                "key": "code:64",
                "modmask": 0,
                "dispatcher": "exec",
                "arg": "voisu toggle"
            }
        ]);
        assert!(hyprland_binding_is_installed(
            &installed,
            LEFT_ALT.code,
            VOISU_TOGGLE_COMMAND
        ));

        let combination = serde_json::json!([
            {
                "key": "code:64",
                "modmask": 64,
                "dispatcher": "exec",
                "arg": "voisu toggle"
            }
        ]);
        assert!(!hyprland_binding_is_installed(
            &combination,
            LEFT_ALT.code,
            VOISU_TOGGLE_COMMAND
        ));

        let lua_binding = serde_json::json!([
            {
                "key": "",
                "modmask": 0,
                "description": VOISU_TRIGGER_DESCRIPTION,
                "dispatcher": "__lua",
                "arg": "64"
            }
        ]);
        assert!(hyprland_binding_is_installed(
            &lua_binding,
            LEFT_ALT.code,
            VOISU_TOGGLE_COMMAND
        ));

        let unrelated_lua_binding = serde_json::json!([
            {
                "key": "",
                "modmask": 0,
                "description": "Other binding",
                "dispatcher": "__lua",
                "arg": "64"
            }
        ]);
        assert!(!hyprland_binding_is_installed(
            &unrelated_lua_binding,
            LEFT_ALT.code,
            VOISU_TOGGLE_COMMAND
        ));
    }

    #[test]
    fn hyprland_verification_fails_closed_on_a_duplicate_same_key_binding() {
        let managed_lua = serde_json::json!([{
            "key": "",
            "modmask": 0,
            "description": VOISU_TRIGGER_DESCRIPTION,
            "dispatcher": "__lua",
            "arg": "66"
        }]);
        assert!(hyprland_binding_is_installed(
            &managed_lua,
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND
        ));
        // Zero live bindings is not installed.
        assert!(!hyprland_binding_is_installed(
            &serde_json::json!([]),
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND
        ));

        // An unmanaged binding alone is not an installed Voisu trigger…
        let stale_personal = serde_json::json!([{
            "key": CAPS_LOCK.code,
            "modmask": 0,
            "dispatcher": "exec",
            "arg": "kitty"
        }]);
        assert!(!hyprland_binding_is_installed(
            &stale_personal,
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND
        ));

        // …and managed + stale is the real incident that made the Trigger Key
        // fail at press time while setup reported success: fail closed.
        let managed_and_stale = serde_json::json!([
            {
                "key": "",
                "modmask": 0,
                "description": VOISU_TRIGGER_DESCRIPTION,
                "dispatcher": "__lua",
                "arg": "66"
            },
            {
                "key": CAPS_LOCK.code,
                "modmask": 0,
                "dispatcher": "exec",
                "arg": "kitty"
            }
        ]);
        assert!(!hyprland_binding_is_installed(
            &managed_and_stale,
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND
        ));

        // A binding on a different key never blocks the trigger…
        let managed_and_unrelated_key = serde_json::json!([
            {
                "key": "",
                "modmask": 0,
                "description": VOISU_TRIGGER_DESCRIPTION,
                "dispatcher": "__lua",
                "arg": "66"
            },
            {
                "key": RIGHT_ALT.code,
                "modmask": 0,
                "dispatcher": "exec",
                "arg": "kitty"
            }
        ]);
        assert!(hyprland_binding_is_installed(
            &managed_and_unrelated_key,
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND
        ));

        // …and "installed" means EXACTLY one managed binding.
        let managed_native = serde_json::json!([{
            "key": CAPS_LOCK.code,
            "modmask": 0,
            "dispatcher": "exec",
            "arg": VOISU_TOGGLE_COMMAND
        }]);
        assert!(hyprland_binding_is_installed(
            &managed_native,
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND
        ));
        let two_managed = serde_json::json!([
            {
                "key": "",
                "modmask": 0,
                "description": VOISU_TRIGGER_DESCRIPTION,
                "dispatcher": "__lua",
                "arg": "66"
            },
            {
                "key": CAPS_LOCK.code,
                "modmask": 0,
                "dispatcher": "exec",
                "arg": VOISU_TOGGLE_COMMAND
            }
        ]);
        assert!(!hyprland_binding_is_installed(
            &two_managed,
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND
        ));
    }

    fn stale_row(key: &str) -> Value {
        serde_json::json!([{
            "key": key,
            "modmask": 0,
            "dispatcher": "exec",
            "arg": "kitty"
        }])
    }

    fn managed_row_plus(extra: Value) -> Value {
        let mut rows = serde_json::json!([{
            "key": "",
            "modmask": 0,
            "description": VOISU_TRIGGER_DESCRIPTION,
            "dispatcher": "__lua",
            "arg": "66"
        }]);
        rows.as_array_mut()
            .unwrap()
            .extend(extra.as_array().unwrap().iter().cloned());
        rows
    }

    #[test]
    fn hyprland_verification_counts_keysym_spellings_as_the_same_key() {
        // A personal native bind spelled with the keysym claims the same
        // physical key as the `code:N` spelling and must fail the duplicate
        // check exactly like the exact-code spelling does.
        for keysym in ["Caps_Lock", "CapsLock"] {
            assert!(
                !hyprland_binding_is_installed(
                    &managed_row_plus(stale_row(keysym)),
                    CAPS_LOCK.code,
                    VOISU_TOGGLE_COMMAND
                ),
                "{keysym} must count as a duplicate of code:66"
            );
            assert!(!hyprland_binding_is_installed(
                &stale_row(keysym),
                CAPS_LOCK.code,
                VOISU_TOGGLE_COMMAND
            ));
        }
        assert!(
            !hyprland_binding_is_installed(
                &managed_row_plus(stale_row("Alt_R")),
                RIGHT_ALT.code,
                VOISU_TOGGLE_COMMAND
            ),
            "Alt_R must count as a duplicate of code:108"
        );
        // The same accept list works in the managed direction: a Voisu toggle
        // written with the keysym spelling verifies as the one managed binding.
        let managed_keysym = serde_json::json!([{
            "key": "Caps_Lock",
            "modmask": 0,
            "dispatcher": "exec",
            "arg": VOISU_TOGGLE_COMMAND
        }]);
        assert!(hyprland_binding_is_installed(
            &managed_keysym,
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND
        ));
        // No invented mappings: a keysym that is not in the accept list is
        // just another key, and an opaque `__lua` row claims nothing.
        assert!(hyprland_binding_is_installed(
            &managed_row_plus(stale_row("code:108")),
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND
        ));
        assert!(hyprland_binding_is_installed(
            &managed_row_plus(stale_row("Caps_Lock_x")),
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND
        ));
    }

    #[test]
    fn hyprland_verification_ignores_duplicates_in_non_default_submaps() {
        // A bind inside a non-default submap only fires while that submap is
        // active and cannot shadow the default-submap Trigger Key.
        let submapped = serde_json::json!([{
            "key": CAPS_LOCK.code,
            "modmask": 0,
            "submap": "resize",
            "dispatcher": "exec",
            "arg": "kitty"
        }]);
        assert!(hyprland_binding_is_installed(
            &managed_row_plus(submapped),
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND
        ));
        // The default submap is an absent, empty, or literal-"default" field —
        // those duplicates still fail verification.
        for default_submap in [None, Some(""), Some("default")] {
            let mut duplicate = serde_json::json!([{
                "key": CAPS_LOCK.code,
                "modmask": 0,
                "dispatcher": "exec",
                "arg": "kitty"
            }]);
            if let Some(submap) = default_submap {
                duplicate[0]["submap"] = serde_json::Value::String(submap.to_owned());
            }
            assert!(
                !hyprland_binding_is_installed(
                    &managed_row_plus(duplicate),
                    CAPS_LOCK.code,
                    VOISU_TOGGLE_COMMAND
                ),
                "a default-submap duplicate ({default_submap:?}) must fail verification"
            );
        }
    }

    #[test]
    fn both_exact_conflicts_describe_bindings_and_recovery() {
        let source = r#"
o.bind("code:66", "Launch terminal", "kitty")
o.bind("code:108", "Lock screen", "loginctl lock-session")
"#;

        let plan = plan_trigger_binding(source, true);
        let TriggerBindingPlan::Conflicts { conflicts } = plan else {
            panic!("both exact bindings must conflict");
        };
        assert_eq!(conflicts.len(), 2);
        assert_eq!(conflicts[0].description, "Launch terminal");
        assert_eq!(conflicts[1].description, "Lock screen");
        let error = TriggerBindingError::from_conflicts(conflicts);
        assert_eq!(error.exit_code(), 4);
        let message = error.to_string();
        assert!(message.contains("Launch terminal"));
        assert!(message.contains("Lock screen"));
        assert!(message.contains("voisu setup"));
    }

    #[test]
    fn install_writes_one_atomic_managed_block_and_keeps_backup() {
        let (_directory, path) = config_dir();
        let original =
            "-- user bindings\no.bind(\"ALT, code:64\", \"Alt Tab\", \"workspace next\")\n";
        fs::write(&path, original).unwrap();
        let mut hyprland = FakeHyprland::new(&[true], true);

        let report =
            install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();

        assert_eq!(report.key, CAPS_LOCK);
        assert!(report.changed);
        let updated = fs::read_to_string(&path).unwrap();
        assert_eq!(updated.matches(BEGIN_MARKER).count(), 1);
        assert_caps_lock_managed_block(&updated);
        assert!(updated.contains("-- user bindings"));
        assert_eq!(fs::read_to_string(&report.backup_path).unwrap(), original);
        assert!(!path.with_file_name("input.lua").exists());
        assert!(fs::read_dir(path.parent().unwrap()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".voisu-hyprland.")
        }));
    }

    #[test]
    fn fallback_preserves_the_exact_caps_lock_binding() {
        let (_directory, path) = config_dir();
        let original = "o.bind(\"code:66\", \"Terminal\", \"kitty\")\n";
        fs::write(&path, original).unwrap();
        let mut hyprland = FakeHyprland::new(&[true], true);

        let report =
            install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();
        let updated = fs::read_to_string(&path).unwrap();

        assert_eq!(report.key, RIGHT_ALT);
        assert!(updated.contains(original));
        assert_right_alt_managed_block(&updated);
        assert!(!path.with_file_name("input.lua").exists());
    }

    #[test]
    fn both_conflicts_leave_the_file_and_compositor_untouched() {
        let (_directory, path) = config_dir();
        let original = concat!(
            "o.bind(\"code:66\", \"Terminal\", \"kitty\")\n",
            "o.bind(\"code:108\", \"Launcher\", \"launcher\")\n"
        );
        fs::write(&path, original).unwrap();
        let mut hyprland = FakeHyprland::new(&[], false);

        let error = install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true)
            .expect_err("both conflicts must stop before any external action");

        assert_eq!(error.exit_code(), 4);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(!backup_path(&path).exists());
    }

    #[test]
    fn rerunning_does_not_duplicate_the_managed_binding() {
        let (_directory, path) = config_dir();
        fs::write(&path, "-- user bindings\n").unwrap();
        let mut first = FakeHyprland::new(&[true], true);
        install_trigger_binding(&path, &LocalBindingFileSystem, &mut first, true).unwrap();
        let before = fs::read_to_string(&path).unwrap();
        let mut second = FakeHyprland::new(&[true], true);

        let report =
            install_trigger_binding(&path, &LocalBindingFileSystem, &mut second, false).unwrap();

        assert_eq!(report.key, CAPS_LOCK);
        assert!(!report.changed);
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        assert_eq!(before.matches(BEGIN_MARKER).count(), 1);
        assert_caps_lock_managed_block(&before);
        assert_eq!(second.reload_calls, 1);
    }

    #[test]
    fn already_installed_reload_failure_leaves_the_file_untouched() {
        let (_directory, path) = config_dir();
        fs::write(&path, "-- user bindings\n").unwrap();
        let mut first = FakeHyprland::new(&[true], true);
        install_trigger_binding(&path, &LocalBindingFileSystem, &mut first, true).unwrap();
        let before = fs::read_to_string(&path).unwrap();
        let mut second = FakeHyprland::new(&[false], true);

        let error = install_trigger_binding(&path, &LocalBindingFileSystem, &mut second, true)
            .expect_err("a stale compositor must not skip reload on rerun");

        assert!(error.to_string().contains("reload"));
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        assert_eq!(second.reload_calls, 1);
    }

    #[test]
    fn reload_failure_restores_the_previous_file() {
        let (_directory, path) = config_dir();
        let original = "-- original\n";
        fs::write(&path, original).unwrap();
        let input_path = path.with_file_name("input.lua");
        let original_input = "require = nil -- user input.lua must stay untouched\n";
        fs::write(&input_path, original_input).unwrap();
        let mut hyprland = FakeHyprland::new(&[false, true], true);

        let error = install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true)
            .expect_err("reload failure must fail setup");

        assert!(error.to_string().contains("reload"));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(
            fs::read_to_string(backup_path(Path::new(&path))).unwrap(),
            original
        );
        assert_eq!(fs::read_to_string(&input_path).unwrap(), original_input);
        assert_eq!(hyprland.reload_calls, 2);
    }

    #[test]
    fn verification_failure_restores_the_previous_file() {
        let (_directory, path) = config_dir();
        let original = "-- original\n";
        fs::write(&path, original).unwrap();
        let mut hyprland = FakeHyprland::new(&[true, true], false);

        let error = install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true)
            .expect_err("verification failure must fail setup");

        assert!(error.to_string().contains("verification"));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(!path.with_file_name("input.lua").exists());
        assert_eq!(hyprland.reload_calls, 2);
    }

    #[test]
    fn unmanaged_voisu_toggle_caps_lock_is_kept_without_rewrite() {
        let (_directory, path) = config_dir();
        let original = "o.bind(\"code:66\", \"Voisu dictation\", \"voisu toggle\")\n";
        fs::write(&path, original).unwrap();
        let mut hyprland = FakeHyprland::new(&[true], true);

        let report =
            install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();

        assert_eq!(report.key, CAPS_LOCK);
        assert!(!report.changed);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(!fs::read_to_string(&path).unwrap().contains("code:108"));
        assert_eq!(hyprland.reload_calls, 1);
    }

    #[test]
    fn unmanaged_caps_lock_in_sibling_bindings_falls_back_to_right_alt() {
        let (_directory, path) = config_dir();
        fs::write(&path, "").unwrap();
        let bindings = path.with_file_name("bindings.lua");
        let original_bindings = "o.bind(\"code:66\", \"Launch terminal\", \"kitty\")\n";
        fs::write(&bindings, original_bindings).unwrap();
        let mut hyprland = FakeHyprland::new(&[true], true);

        let report =
            install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();
        let hyprland_lua = fs::read_to_string(&path).unwrap();

        assert_eq!(report.key, RIGHT_ALT);
        assert!(!hyprland_lua.contains("code:66"));
        assert_right_alt_managed_block(&hyprland_lua);
        assert_eq!(fs::read_to_string(&bindings).unwrap(), original_bindings);
        assert!(!path.with_file_name("input.lua").exists());
    }

    #[test]
    fn stock_hyprland_without_input_require_gets_bind_and_kb_options() {
        let (_directory, path) = config_dir();
        fs::write(
            &path,
            concat!(
                "-- stock Hyprland Lua has no Omarchy bootstrap\n",
                "o.bind(\"SUPER, Q\", \"Quit\", \"hyprctl dispatch exit\")\n"
            ),
        )
        .unwrap();
        let mut hyprland = FakeHyprland::new(&[true], true);

        let report =
            install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();
        let updated = fs::read_to_string(&path).unwrap();

        assert_eq!(report.key, CAPS_LOCK);
        assert!(updated.contains("o.bind(\"SUPER, Q\", \"Quit\", \"hyprctl dispatch exit\")"));
        assert!(!updated.contains("require("));
        assert_caps_lock_managed_block(&updated);
        assert!(!path.with_file_name("input.lua").exists());
    }

    #[test]
    fn rejected_caps_lock_installs_right_alt_without_input_rewrite() {
        let (_directory, path) = config_dir();
        fs::write(&path, "-- user bindings\n").unwrap();
        let mut hyprland = FakeHyprland::new(&[true], true);

        let report =
            install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, false).unwrap();

        assert_eq!(report.key, RIGHT_ALT);
        let updated = fs::read_to_string(&path).unwrap();
        assert_right_alt_managed_block(&updated);
        assert!(!updated.contains("hl.config"));
        assert!(!path.with_file_name("input.lua").exists());
    }

    #[test]
    fn already_installed_right_alt_is_kept_without_asking_caps_lock() {
        let (_directory, path) = config_dir();
        fs::write(
            &path,
            format!(
                "{BEGIN_MARKER}\n{}\n{END_MARKER}\n",
                managed_bind_line("code:108")
            ),
        )
        .unwrap();
        let before = fs::read_to_string(&path).unwrap();
        let mut hyprland = FakeHyprland::new(&[true], true);

        let report =
            install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();

        assert_eq!(report.key, RIGHT_ALT);
        assert!(!report.changed);
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        assert_right_alt_managed_block(&before);
        assert!(!path.with_file_name("input.lua").exists());
    }

    #[test]
    fn caps_lock_input_merges_existing_kb_options() {
        let (_directory, path) = config_dir();
        fs::write(&path, "-- user bindings\n").unwrap();
        fs::write(
            path.with_file_name("input.lua"),
            "hl.config({\n  input = {\n    kb_options = \"compose:caps,grp:alts_toggle\",\n  },\n})\n",
        )
        .unwrap();
        let mut hyprland = FakeHyprland::new(&[true], true);

        let original_input = fs::read_to_string(path.with_file_name("input.lua")).unwrap();
        install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();
        let hyprland_lua = fs::read_to_string(&path).unwrap();
        let input = fs::read_to_string(path.with_file_name("input.lua")).unwrap();
        let last = last_kb_options(&[&input, &hyprland_lua]).expect("managed kb_options");

        assert_eq!(input, original_input);
        assert_caps_lock_managed_block(&hyprland_lua);
        assert_eq!(
            last,
            format!("{CAPS_NONE},{BOTH_CAPSLOCK_CANCEL},grp:alts_toggle")
        );
        assert!(
            input.contains("compose:caps"),
            "the original assignment stays; last-wins managed kb_options overrides it"
        );
    }

    #[test]
    fn caps_lock_input_merges_kb_options_from_reachable_imports() {
        let (_directory, path) = config_dir();
        let imported = path.with_file_name("layout.lua");
        fs::write(&path, "dofile(\"layout.lua\")\n").unwrap();
        fs::write(
            &imported,
            "hl.config({\n  input = {\n    kb_options = \"us,compose:ralt,grp:alt_shift_toggle\",\n  },\n})\n",
        )
        .unwrap();
        let mut hyprland = FakeHyprland::new(&[true], true);

        install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();
        let updated = fs::read_to_string(&path).unwrap();
        let managed = managed_block(&updated);
        let options = last_kb_options(&[managed]).expect("managed kb_options");

        assert_eq!(
            options,
            format!("{CAPS_NONE},{BOTH_CAPSLOCK_CANCEL},us,compose:ralt,grp:alt_shift_toggle")
        );
    }

    #[test]
    fn caps_lock_input_keeps_root_kb_options_after_an_import() {
        let (_directory, path) = config_dir();
        let imported = path.with_file_name("layout.lua");
        fs::write(
            &path,
            concat!(
                "dofile(\"layout.lua\")\n",
                "hl.config({\n",
                "  input = {\n",
                "    kb_options = \"root-option\",\n",
                "  },\n",
                "})\n"
            ),
        )
        .unwrap();
        fs::write(
            &imported,
            "hl.config({\n  input = {\n    kb_options = \"imported-option\",\n  },\n})\n",
        )
        .unwrap();
        let mut hyprland = FakeHyprland::new(&[true], true);

        install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();
        let updated = fs::read_to_string(&path).unwrap();
        let managed = managed_block(&updated);
        let options = last_kb_options(&[managed]).expect("managed kb_options");

        assert_eq!(
            options,
            format!("{CAPS_NONE},{BOTH_CAPSLOCK_CANCEL},root-option")
        );
    }

    #[test]
    fn caps_lock_input_reexecutes_a_repeated_dofile_after_a_root_assignment() {
        let (_directory, path) = config_dir();
        let imported = path.with_file_name("layout.lua");
        fs::write(
            &path,
            concat!(
                "dofile(\"layout.lua\")\n",
                "hl.config({\n",
                "  input = {\n",
                "    kb_options = \"root-option\",\n",
                "  },\n",
                "})\n",
                "dofile(\"layout.lua\")\n"
            ),
        )
        .unwrap();
        fs::write(
            &imported,
            "hl.config({\n  input = {\n    kb_options = \"imported-option\",\n  },\n})\n",
        )
        .unwrap();
        let mut hyprland = FakeHyprland::new(&[true], true);

        install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();
        let updated = fs::read_to_string(&path).unwrap();
        let managed = managed_block(&updated);
        let options = last_kb_options(&[managed]).expect("managed kb_options");

        assert_eq!(
            options,
            format!("{CAPS_NONE},{BOTH_CAPSLOCK_CANCEL},imported-option")
        );
    }

    #[test]
    fn existing_caps_lock_input_is_not_rewritten() {
        let (_directory, path) = config_dir();
        fs::write(&path, "-- user bindings\n").unwrap();
        let input_path = path.with_file_name("input.lua");
        let original_input = "hl.config({\n  input = {\n    kb_options = \"caps:none,shift:both_capslock_cancel\",\n  },\n})\n";
        fs::write(&input_path, original_input).unwrap();
        let mut hyprland = FakeHyprland::new(&[true], true);

        install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();
        let hyprland_lua = fs::read_to_string(&path).unwrap();

        assert_eq!(fs::read_to_string(&input_path).unwrap(), original_input);
        assert_caps_lock_managed_block(&hyprland_lua);
    }

    #[test]
    fn existing_user_input_require_is_left_outside_the_managed_block() {
        let (_directory, path) = config_dir();
        fs::write(
            &path,
            concat!(
                "require(\"hypr.input\")\n",
                "o.bind(\"SUPER, Return\", \"Terminal\", \"kitty\")\n"
            ),
        )
        .unwrap();
        let mut hyprland = FakeHyprland::new(&[true], true);

        install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();
        let updated = fs::read_to_string(&path).unwrap();

        assert!(updated.contains("require(\"hypr.input\")"));
        assert!(!managed_block(&updated).contains("require("));
        assert_caps_lock_managed_block(&updated);
        assert!(!path.with_file_name("input.lua").exists());
    }

    #[test]
    fn already_installed_caps_lock_drops_managed_input_require() {
        let (_directory, path) = config_dir();
        fs::write(
            &path,
            concat!(
                "-- BEGIN VOISU MANAGED TRIGGER\n",
                "require(\"hypr.input\")\n",
                "o.bind(\"code:66\", \"Voisu dictation\", \"voisu toggle\")\n",
                "-- END VOISU MANAGED TRIGGER\n"
            ),
        )
        .unwrap();
        let mut hyprland = FakeHyprland::new(&[true], true);

        let report =
            install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();
        let updated = fs::read_to_string(&path).unwrap();

        assert_eq!(report.key, CAPS_LOCK);
        assert!(report.changed);
        assert_caps_lock_managed_block(&updated);
        assert!(!updated.contains("require("));
        assert!(!path.with_file_name("input.lua").exists());
    }

    /// The Voisu row `hyprctl binds -j` reports on Hyprland 0.57.2 for a
    /// `code:N` exec bind, copied from a real machine (keycode varies).
    fn hl057_voisu_row(keycode: u64) -> Value {
        serde_json::json!({"locked":false,"mouse":false,"release":false,"repeat":false,"longPress":false,"non_consuming":false,"auto_consuming":false,"has_description":true,"modmask":0,"submap":"","submap_universal":"false","key":"","keycode":keycode,"catch_all":false,"description":"Voisu dictation","allow_input_capture":false,"dispatcher":"HL.Dispatcher(exec_cmd)","arg":"420"})
    }

    /// A real Omarchy `o.bind` row from the same machine.
    fn omarchy_paste_row() -> Value {
        serde_json::json!({"locked":false,"mouse":false,"release":false,"repeat":false,"longPress":false,"non_consuming":false,"auto_consuming":false,"has_description":true,"modmask":64,"submap":"","submap_universal":"false","key":"V","keycode":0,"catch_all":false,"description":"Universal paste","allow_input_capture":false,"dispatcher":"function: 0x55820725f840","arg":"100"})
    }

    fn hl057_other_row(keycode: u64, description: &str) -> Value {
        let mut row = hl057_voisu_row(keycode);
        row["description"] = Value::String(description.to_owned());
        row["arg"] = Value::String("77".to_owned());
        row
    }

    fn rows(rows: &[Value]) -> Value {
        Value::Array(rows.to_vec())
    }

    /// A compositor whose binding table and config errors change with
    /// reloads: before the first reload it shows `before`, after the first
    /// reload `after`, and after the rollback reload `before` again.
    struct ScriptedHyprland {
        reload_calls: usize,
        live_before: Value,
        live_after: Value,
        errors_before: Result<Vec<String>, String>,
        errors_after: Result<Vec<String>, String>,
    }

    impl ScriptedHyprland {
        fn new(live_before: Value, live_after: Value) -> Self {
            Self {
                reload_calls: 0,
                live_before,
                live_after,
                errors_before: Ok(Vec::new()),
                errors_after: Ok(Vec::new()),
            }
        }

        fn loaded_edit(&self) -> bool {
            self.reload_calls == 1
        }
    }

    impl HyprlandController for ScriptedHyprland {
        fn reload(&mut self) -> Result<(), String> {
            self.reload_calls += 1;
            Ok(())
        }

        fn binding_is_installed(&mut self, key: &str, command: &str) -> Result<bool, String> {
            let live = self.live_bindings()?;
            Ok(hyprland_binding_is_installed(&live, key, command))
        }

        fn live_bindings(&mut self) -> Result<Value, String> {
            Ok(if self.loaded_edit() {
                self.live_after.clone()
            } else {
                self.live_before.clone()
            })
        }

        fn config_errors(&mut self) -> Result<Vec<String>, String> {
            if self.loaded_edit() {
                self.errors_after.clone()
            } else {
                self.errors_before.clone()
            }
        }
    }

    #[test]
    fn hyprland_057_exec_cmd_rows_verify_by_keycode() {
        let caps = rows(&[omarchy_paste_row(), hl057_voisu_row(66)]);
        assert!(hyprland_binding_is_installed(
            &caps,
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND
        ));
        assert!(!hyprland_binding_is_installed(
            &caps,
            RIGHT_ALT.code,
            VOISU_TOGGLE_COMMAND
        ));

        let right_alt = rows(&[omarchy_paste_row(), hl057_voisu_row(108)]);
        assert!(hyprland_binding_is_installed(
            &right_alt,
            RIGHT_ALT.code,
            VOISU_TOGGLE_COMMAND
        ));
        assert!(!hyprland_binding_is_installed(
            &right_alt,
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND
        ));

        // A Lua-callback Voisu row (`o.bind` on 0.57 with a function) with a
        // keycode is identified the same way.
        let mut callback = hl057_voisu_row(66);
        callback["dispatcher"] = Value::String("function: 0x55820725f840".to_owned());
        assert!(hyprland_binding_is_installed(
            &rows(&[callback]),
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND
        ));
    }

    #[test]
    fn hyprland_057_same_keycode_conflicts_and_duplicates_fail_verification() {
        // The other bind reports `key: ""` too; only its keycode collides.
        let shadowed = rows(&[hl057_voisu_row(66), hl057_other_row(66, "Terminal")]);
        let status =
            live_trigger_status(&shadowed, CAPS_LOCK.code, VOISU_TOGGLE_COMMAND, true).unwrap();
        assert_eq!(status.voisu, 1);
        assert_eq!(status.others.len(), 1);
        assert!(!hyprland_binding_is_installed(
            &shadowed,
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND
        ));

        let twice = rows(&[hl057_voisu_row(108), hl057_voisu_row(108)]);
        assert!(!hyprland_binding_is_installed(
            &twice,
            RIGHT_ALT.code,
            VOISU_TOGGLE_COMMAND
        ));

        // A modified or submapped bind on the same keycode never blocks.
        let mut modified = hl057_other_row(66, "Terminal");
        modified["modmask"] = serde_json::json!(64);
        let mut submapped = hl057_other_row(66, "Resize");
        submapped["submap"] = Value::String("resize".to_owned());
        assert!(hyprland_binding_is_installed(
            &rows(&[hl057_voisu_row(66), modified, submapped]),
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND
        ));
    }

    #[test]
    fn verification_failure_messages_name_what_hyprland_loaded() {
        let none = live_trigger_status(&rows(&[]), CAPS_LOCK.code, VOISU_TOGGLE_COMMAND, true);
        let zero = verification_failure_detail(CAPS_LOCK, none.as_ref());
        assert!(zero.contains("loaded no"), "{zero}");
        assert!(!zero.contains("duplicate"), "{zero}");

        let doubled = live_trigger_status(
            &rows(&[hl057_voisu_row(66), hl057_voisu_row(66)]),
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND,
            true,
        );
        let two = verification_failure_detail(CAPS_LOCK, doubled.as_ref());
        assert!(two.contains("loaded 2"), "{two}");
        assert!(two.contains("hand-written"), "{two}");

        let shadowed = live_trigger_status(
            &rows(&[hl057_voisu_row(66), hl057_other_row(66, "Terminal")]),
            CAPS_LOCK.code,
            VOISU_TOGGLE_COMMAND,
            true,
        );
        let other = verification_failure_detail(CAPS_LOCK, shadowed.as_ref());
        assert!(other.contains("Terminal"), "{other}");
        assert_ne!(zero, two);
    }

    #[test]
    fn hl_bind_calls_are_trigger_occupancy_and_computed_keys_are_skipped() {
        // end-4 dots-hyprland style: computed chords plus plain hl.bind.
        let source = r#"
for i = 1, 9 do
  local code = 9 + i
  hl.bind(mods .. " + code:" .. code, hl.dsp.focus({ workspace = i }), { description = "Workspace " .. i })
end
hl.bind("SUPER + Return", hl.dsp.exec_cmd("kitty"), { description = "Terminal" })
hl.bind("code:66", hl.dsp.exec_cmd("kitty"), { description = "Caps terminal" })
"#;
        let bindings = parse_trigger_lua_bindings(source).unwrap();
        assert_eq!(bindings.len(), 2, "{bindings:?}");
        assert_eq!(bindings[1].key, "code:66");
        assert_eq!(bindings[1].command, "kitty");
        assert_eq!(bindings[1].description, "Caps terminal");
        assert_eq!(
            plan_trigger_binding(source, true),
            TriggerBindingPlan::Install { key: RIGHT_ALT }
        );
        // Paste discovery keeps reading only `o.bind`.
        assert!(parse_lua_bindings(source).unwrap().is_empty());

        let computed_only = r#"hl.bind(mods .. " + code:" .. code, hl.dsp.exec_cmd("x"))"#;
        assert_eq!(
            plan_trigger_binding(computed_only, true),
            TriggerBindingPlan::Install { key: CAPS_LOCK }
        );
    }

    #[test]
    fn non_omarchy_config_gets_a_plain_hyprland_bind() {
        let (_directory, path) = config_dir();
        let original = concat!(
            "-- CachyOS + end-4: no Omarchy, so `o` is nil\n",
            "hl.bind(\"SUPER + Return\", hl.dsp.exec_cmd(\"kitty\"), { description = \"Terminal\" })\n",
        );
        fs::write(&path, original).unwrap();
        let mut hyprland =
            ScriptedHyprland::new(rows(&[]), rows(&[omarchy_paste_row(), hl057_voisu_row(66)]));

        let report =
            install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();

        assert_eq!(report.key, CAPS_LOCK);
        assert!(report.changed);
        let updated = fs::read_to_string(&path).unwrap();
        assert_caps_lock_managed_block(&updated);
        let block = managed_block(&updated);
        assert!(!block.contains("o."), "{block}");
        assert!(block.contains(&managed_bind_line("code:66")), "{block}");
        assert_eq!(hyprland.reload_calls, 1);

        // A rerun recognizes its own hl.bind block and writes nothing.
        let mut rerun =
            ScriptedHyprland::new(rows(&[hl057_voisu_row(66)]), rows(&[hl057_voisu_row(66)]));
        let report =
            install_trigger_binding(&path, &LocalBindingFileSystem, &mut rerun, true).unwrap();
        assert!(!report.changed);
        assert_eq!(fs::read_to_string(&path).unwrap(), updated);
    }

    #[test]
    fn old_omarchy_managed_block_is_replaced_with_hl_bind() {
        let (_directory, path) = config_dir();
        fs::write(
            &path,
            concat!(
                "-- user bindings\n",
                "\n-- BEGIN VOISU MANAGED TRIGGER\n",
                "-- Caps Lock is the Trigger Key; disable lock on that key.\n",
                "hl.config({\n  input = {\n    kb_options = \"caps:none,shift:both_capslock_cancel\",\n  },\n})\n",
                "o.bind(\"code:66\", \"Voisu dictation\", \"voisu toggle\")\n",
                "-- END VOISU MANAGED TRIGGER\n"
            ),
        )
        .unwrap();
        // The old block is loaded: Hyprland 0.57 shows it as exec_cmd.
        let mut hyprland =
            ScriptedHyprland::new(rows(&[hl057_voisu_row(66)]), rows(&[hl057_voisu_row(66)]));

        let report =
            install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();

        assert_eq!(report.key, CAPS_LOCK);
        assert!(report.changed);
        let updated = fs::read_to_string(&path).unwrap();
        assert_eq!(updated.matches(BEGIN_MARKER).count(), 1);
        assert!(!updated.contains("o.bind"), "{updated}");
        assert!(updated.starts_with("-- user bindings\n"));
        assert_caps_lock_managed_block(&updated);
    }

    #[test]
    fn preexisting_config_errors_do_not_block_but_new_ones_roll_back() {
        let (_directory, path) = config_dir();
        let original = "-- user bindings\n";
        fs::write(&path, original).unwrap();
        let existing = "/home/u/.config/hypr/monitors.lua:12: unknown monitor".to_owned();

        let mut tolerated = ScriptedHyprland::new(rows(&[]), rows(&[hl057_voisu_row(66)]));
        tolerated.errors_before = Ok(vec![existing.clone()]);
        tolerated.errors_after = Ok(vec![existing.clone()]);
        let report =
            install_trigger_binding(&path, &LocalBindingFileSystem, &mut tolerated, true).unwrap();
        assert!(report.changed);

        fs::write(&path, original).unwrap();
        let lua_error =
            "/home/u/.config/hypr/hyprland.lua:4: attempt to index a nil value (global 'o')"
                .to_owned();
        // `hyprctl reload` still "succeeds" and no Voisu bind is loaded.
        let mut broken = ScriptedHyprland::new(rows(&[]), rows(&[]));
        broken.errors_before = Ok(vec![existing.clone()]);
        broken.errors_after = Ok(vec![existing, lua_error]);
        let error = install_trigger_binding(&path, &LocalBindingFileSystem, &mut broken, true)
            .expect_err("a new Hyprland config error must fail setup");
        let message = error.to_string();
        assert!(message.contains("global 'o'"), "{message}");
        assert!(!message.contains("unknown monitor"), "{message}");
        assert!(!message.contains("duplicate"), "{message}");
        assert!(
            message.contains("previous configuration was restored"),
            "{message}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(broken.reload_calls, 2);

        // Unknown errors are not a failure; the binding check decides.
        fs::write(&path, original).unwrap();
        let mut unknown = ScriptedHyprland::new(rows(&[]), rows(&[hl057_voisu_row(66)]));
        unknown.errors_before = Err("no hyprctl".to_owned());
        unknown.errors_after = Ok(vec!["something".to_owned()]);
        install_trigger_binding(&path, &LocalBindingFileSystem, &mut unknown, true).unwrap();
    }

    #[test]
    fn zero_loaded_voisu_binds_reports_that_not_a_duplicate() {
        let (_directory, path) = config_dir();
        fs::write(&path, "-- user bindings\n").unwrap();
        let mut hyprland = ScriptedHyprland::new(rows(&[]), rows(&[omarchy_paste_row()]));

        let error = install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true)
            .expect_err("no loaded bind must fail verification");
        let message = error.to_string();
        assert!(message.contains("loaded no"), "{message}");
        assert!(!message.contains("duplicate"), "{message}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "-- user bindings\n");
    }

    fn legacy_keyless_voisu_row() -> Value {
        serde_json::json!({
            "key": "",
            "keycode": 0,
            "modmask": 0,
            "submap": "",
            "description": VOISU_TRIGGER_DESCRIPTION,
            "dispatcher": "__lua",
            "arg": "66"
        })
    }

    #[test]
    fn keyless_legacy_voisu_row_does_not_occupy_other_keys_when_planning() {
        let mut callback = legacy_keyless_voisu_row();
        callback["dispatcher"] = Value::String("function: 0x55820725f840".to_owned());
        for key in [CAPS_LOCK, RIGHT_ALT] {
            let blocks = [
                format!(
                    "{BEGIN_MARKER}\n{}\n{END_MARKER}\n",
                    managed_bind_line(key.code)
                ),
                format!(
                    "{BEGIN_MARKER}\no.bind(\"{}\", \"Voisu dictation\", \"voisu toggle\")\n{END_MARKER}\n",
                    key.code
                ),
            ];
            for source in &blocks {
                let bindings = parse_trigger_lua_bindings(source).unwrap();
                for row in [legacy_keyless_voisu_row(), callback.clone()] {
                    let live = rows(&[row]);
                    for prefer_caps_lock in [true, false] {
                        assert_eq!(
                            plan_trigger_binding_from_bindings(
                                &bindings,
                                Some(&live),
                                prefer_caps_lock
                            ),
                            TriggerBindingPlan::AlreadyInstalled { key },
                            "{source}"
                        );
                    }
                }
            }
        }
        // Verification of the key just written still accepts the row.
        assert!(hyprland_binding_is_installed(
            &rows(&[legacy_keyless_voisu_row()]),
            RIGHT_ALT.code,
            VOISU_TOGGLE_COMMAND
        ));
    }

    #[test]
    fn rerun_with_keyless_legacy_row_migrates_old_managed_block() {
        let (_directory, path) = config_dir();
        fs::write(
            &path,
            format!(
                "{BEGIN_MARKER}\no.bind(\"code:66\", \"Voisu dictation\", \"voisu toggle\")\n{END_MARKER}\n"
            ),
        )
        .unwrap();
        let live = rows(&[legacy_keyless_voisu_row()]);
        let mut hyprland = ScriptedHyprland::new(live.clone(), live);

        let report =
            install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();

        assert_eq!(report.key, CAPS_LOCK);
        assert!(!fs::read_to_string(&path).unwrap().contains("o.bind"));
    }

    #[test]
    fn config_error_lua_addresses_are_not_new_errors() {
        let before = vec![
            "hyprland.lua:12: bad argument (table: 0xa1f3c0de expected)".to_owned(),
            "rules.lua:3: function: 0x55820725f840 failed".to_owned(),
        ];
        let after = vec![
            "hyprland.lua:9: bad argument (table: 0x7ffe12ab expected)".to_owned(),
            "rules.lua:3: function: 0x5600aaccbbee failed".to_owned(),
        ];
        assert!(new_config_errors(&before, &after).is_empty());
        assert_eq!(
            new_config_errors(
                &before,
                &["hyprland.lua:20: attempt to index a nil value (global 'o')".to_owned()]
            )
            .len(),
            1
        );
    }

    #[test]
    fn config_errors_parse_and_compare_ignoring_shifted_line_numbers() {
        assert!(parse_config_errors(br#"[""]"#).unwrap().is_empty());
        assert_eq!(
            parse_config_errors(br#"["a.lua:1: x\nb.lua:2: y", ""]"#).unwrap(),
            vec!["a.lua:1: x".to_owned(), "b.lua:2: y".to_owned()]
        );
        assert!(parse_config_errors(b"not json").is_err());

        let before = vec!["hyprland.lua:40: bad value".to_owned()];
        // The same error moved up when the managed block was rewritten.
        assert!(new_config_errors(&before, &["hyprland.lua:31: bad value".to_owned()]).is_empty());
        // A second copy is new.
        assert_eq!(
            new_config_errors(
                &before,
                &[
                    "hyprland.lua:31: bad value".to_owned(),
                    "hyprland.lua:52: bad value".to_owned()
                ]
            )
            .len(),
            1
        );
    }

    #[test]
    fn live_only_conflict_on_caps_lock_falls_back_to_right_alt() {
        let (_directory, path) = config_dir();
        fs::write(&path, "-- user bindings\n").unwrap();
        // Bound in a file the source parse never reached.
        let terminal = hl057_other_row(66, "Caps terminal");
        let mut hyprland = ScriptedHyprland::new(
            rows(std::slice::from_ref(&terminal)),
            rows(&[terminal, hl057_voisu_row(108)]),
        );

        let report =
            install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();

        assert_eq!(report.key, RIGHT_ALT);
        assert_right_alt_managed_block(&fs::read_to_string(&path).unwrap());
    }

    #[test]
    fn live_conflicts_on_both_keys_stop_before_writing() {
        let (_directory, path) = config_dir();
        fs::write(&path, "-- user bindings\n").unwrap();
        let live = rows(&[
            hl057_other_row(66, "Caps terminal"),
            hl057_other_row(108, "Launcher"),
        ]);
        let mut hyprland = ScriptedHyprland::new(live.clone(), live);

        let error = install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true)
            .expect_err("both keys are bound live");
        let message = error.to_string();
        assert!(
            message.contains("Caps terminal") && message.contains("Launcher"),
            "{message}"
        );
        assert_eq!(hyprland.reload_calls, 0);
        assert!(!backup_path(&path).exists());
    }

    #[test]
    fn hand_written_voisu_bind_next_to_managed_block_is_refused() {
        // Live only: the hand-written bind sits in a file Voisu cannot read.
        let (_directory, path) = config_dir();
        let original = format!(
            "{BEGIN_MARKER}\n{}\n{END_MARKER}\n",
            managed_bind_line("code:108")
        );
        fs::write(&path, &original).unwrap();
        let live = rows(&[hl057_voisu_row(108), hl057_voisu_row(108)]);
        let mut hyprland = ScriptedHyprland::new(live.clone(), live);

        let error = install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true)
            .expect_err("two Voisu binds must not be accepted");
        let message = error.to_string();
        assert!(message.contains("hand-written"), "{message}");
        assert!(message.contains("Right Alt"), "{message}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(hyprland.reload_calls, 0);

        // In a readable file: the message names it.
        let custom = path.with_file_name("keybinds.lua");
        fs::write(
            &custom,
            "hl.bind(\"code:108\", hl.dsp.exec_cmd(\"voisu toggle\"), {description=\"Voisu dictation\"})\n",
        )
        .unwrap();
        fs::write(&path, format!("dofile(\"keybinds.lua\")\n{original}")).unwrap();
        let mut hyprland = ScriptedHyprland::new(rows(&[]), rows(&[]));
        let error = install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true)
            .expect_err("a hand-written Voisu bind next to the managed block");
        assert!(
            error.to_string().contains(&custom.display().to_string()),
            "{error}"
        );
    }

    #[test]
    fn hand_written_voisu_bind_alone_is_kept_as_the_trigger() {
        // Amit's case: a hand-written Right Alt bind and no managed block.
        let (_directory, path) = config_dir();
        let original = "-- user bindings\n";
        fs::write(&path, original).unwrap();
        let live = rows(&[omarchy_paste_row(), hl057_voisu_row(108)]);
        let mut hyprland = ScriptedHyprland::new(live.clone(), live);

        let report =
            install_trigger_binding(&path, &LocalBindingFileSystem, &mut hyprland, true).unwrap();

        assert_eq!(report.key, RIGHT_ALT);
        assert!(!report.changed);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    const OMARCHY_PASTE_SOURCE: &str = r#"
local function send_shortcut_once(mods, key)
  return function()
    hl.dispatch(hl.dsp.send_key_state({ mods = mods, key = key, state = "down" }))
    hl.timer(function()
      hl.dispatch(hl.dsp.send_key_state({ mods = mods, key = key, state = "up" }))
    end, { timeout = 50, type = "oneshot" })
  end
end

local function active_window_is_terminal()
  local window = hl.get_active_window()
  if not window then
    return false
  end
  for _, tag in ipairs(window.tags or {}) do
    if tag:gsub("%*$", "") == "terminal" then
      return true
    end
  end
  return false
end

local function universal_clipboard_shortcut(default_mods, default_key, terminal_mods, terminal_key)
  return function()
    if active_window_is_terminal() then
      send_shortcut_once(terminal_mods, terminal_key)()
    else
      send_shortcut_once(default_mods, default_key)()
    end
  end
end
o.bind("SUPER + V", "Universal paste", universal_clipboard_shortcut("CTRL", "V", "SHIFT", "Insert"))
"#;

    fn universal_paste_live(key: &str, modmask: u64) -> Value {
        serde_json::json!([{
            "key": key,
            "modmask": modmask,
            "description": "Universal paste",
            "dispatcher": "__lua",
            "arg": "91"
        }])
    }

    struct MemoryFiles(std::collections::HashMap<PathBuf, String>);

    impl MemoryFiles {
        fn from_files(files: &[(&str, &str)]) -> Self {
            Self(
                files
                    .iter()
                    .map(|(path, source)| (normalize_path(Path::new(path)), (*source).to_owned()))
                    .collect(),
            )
        }
    }

    impl BindingFileSystem for MemoryFiles {
        fn read_to_string(&self, path: &Path) -> Result<Option<String>, String> {
            Ok(self.0.get(&normalize_path(path)).cloned())
        }

        fn write_atomic(&self, _path: &Path, _contents: &str) -> Result<(), String> {
            Err("memory files are read-only".to_owned())
        }

        fn remove_file(&self, _path: &Path) -> Result<(), String> {
            Err("memory files are read-only".to_owned())
        }
    }

    struct FakeLiveHyprland {
        bindings: Value,
    }

    impl HyprlandController for FakeLiveHyprland {
        fn reload(&mut self) -> Result<(), String> {
            Ok(())
        }

        fn binding_is_installed(&mut self, _key: &str, _command: &str) -> Result<bool, String> {
            Ok(false)
        }

        fn live_bindings(&mut self) -> Result<Value, String> {
            Ok(self.bindings.clone())
        }
    }

    /// Omarchy 4.6 names the helper as `o.universal_paste` (so scripts can run
    /// `hyprctl dispatch 'o.universal_paste'`) and binds Super+V to that field.
    fn omarchy_46_paste_source() -> String {
        OMARCHY_PASTE_SOURCE.replace(
            r#"o.bind("SUPER + V", "Universal paste", universal_clipboard_shortcut("CTRL", "V", "SHIFT", "Insert"))"#,
            r#"o.universal_paste = universal_clipboard_shortcut("CTRL", "V", "CTRL SHIFT", "V")
o.bind("SUPER + V", "Universal paste", o.universal_paste)"#,
        )
    }

    #[test]
    fn omarchy_46_universal_paste_field_binding_is_verified() {
        let source = omarchy_46_paste_source();
        assert!(source.contains("o.universal_paste)"));

        let action = discover_paste_action(&[source.as_str()], &universal_paste_live("V", 64))
            .expect("Omarchy 4.6 helper bound through o.universal_paste should be verified");
        assert_eq!(action.shortcut.binding, "SUPER + V");
        assert_eq!(
            action.behavior,
            PasteBehavior::OmarchyUniversal {
                normal: PasteShortcut {
                    binding: "CTRL + V".to_owned()
                },
                terminal: PasteShortcut {
                    binding: "CTRL + SHIFT + V".to_owned()
                },
            }
        );
    }

    #[test]
    fn field_binding_through_skipped_or_disguised_assignment_stays_unverified() {
        let helper = r#"universal_clipboard_shortcut("CTRL", "V", "CTRL SHIFT", "V")"#;
        let bind = r#"o.bind("SUPER + V", "Universal paste", o.universal_paste)"#;
        for replacement in [
            format!(
                "o.universal_paste = function() end\nif false then\n  o.universal_paste = {helper}\nend\n{bind}"
            ),
            format!(
                "o.universal_paste = function() end\nlocal callbacks = {{}}\ncallbacks[o.universal_paste] = {helper}\n{bind}"
            ),
            format!("o.universal_paste = {helper} + o.replacement\n{bind}"),
        ] {
            let source = OMARCHY_PASTE_SOURCE.replace(
                r#"o.bind("SUPER + V", "Universal paste", universal_clipboard_shortcut("CTRL", "V", "SHIFT", "Insert"))"#,
                &replacement,
            );
            assert!(source.contains("o.universal_paste)"));
            assert!(
                !matches!(
                    discover_paste_action(&[source.as_str()], &universal_paste_live("V", 64))
                        .map(|action| action.behavior),
                    Some(PasteBehavior::OmarchyUniversal { .. })
                ),
                "must not verify: {replacement}"
            );
        }
    }

    #[test]
    fn hyprland_057_identity_changes_with_the_callback_address() {
        let row = |address: &str| serde_json::json!({"dispatcher": format!("function: 0x{address}"), "arg": "94"});
        assert_ne!(
            live_binding_identity(&row("55f0f8202070"), "__lua"),
            live_binding_identity(&row("55f0f8202080"), "__lua"),
        );
    }

    #[test]
    fn hyprland_057_function_dispatcher_counts_as_a_lua_binding() {
        let source = omarchy_46_paste_source();
        let live = serde_json::json!([{
            "key": "V",
            "modmask": 64,
            "description": "Universal paste",
            "dispatcher": "function: 0x55f0f8202070",
            "arg": "94"
        }]);

        let action = discover_paste_action(&[source.as_str()], &live)
            .expect("Hyprland 0.57 reports Lua callbacks as function: 0x<addr>");
        assert_eq!(action.shortcut.binding, "SUPER + V");
        assert_eq!(action.live_binding_identity, "function: 0x55f0f8202070#94");
    }

    #[test]
    fn field_binding_without_a_preceding_helper_assignment_stays_unverified() {
        let base = omarchy_46_paste_source();
        let assignment =
            r#"o.universal_paste = universal_clipboard_shortcut("CTRL", "V", "CTRL SHIFT", "V")"#;
        let bind = r#"o.bind("SUPER + V", "Universal paste", o.universal_paste)"#;
        let live = universal_paste_live("V", 64);

        // Field never assigned.
        let unassigned = base.replace(assignment, "");
        // Assigned only after the bind, so the bind captured nil.
        let assigned_late = base.replace(
            &format!("{assignment}\n{bind}"),
            &format!("{bind}\n{assignment}"),
        );
        // Last assignment before the bind is not the helper.
        let reassigned = base.replace(
            bind,
            &format!("o.universal_paste = function() os.execute(\"x\") end\n{bind}"),
        );
        // A different field than the one assigned.
        let other_field = base.replace(
            bind,
            r#"o.bind("SUPER + V", "Universal paste", o.other_paste)"#,
        );

        // The helper call continues into a larger expression.
        let continued = base.replace(assignment, &format!("{assignment} .. \"x\""));

        for source in [
            unassigned,
            assigned_late,
            reassigned,
            other_field,
            continued,
        ] {
            assert!(
                discover_paste_action(&[source.as_str()], &live).is_none(),
                "unexpectedly verified:\n{source}"
            );
        }
    }

    #[test]
    fn discovery_records_whether_the_paste_bind_is_exec_or_lua() {
        const SOURCE: &str =
            r#"o.bind("CTRL + SHIFT + P", "Paste transcript", "wtype -M ctrl -k v")"#;
        let live = |dispatcher: &str, arg: &str| {
            serde_json::json!([{
                "key": "P",
                "modmask": 5,
                "description": "Paste transcript",
                "dispatcher": dispatcher,
                "arg": arg
            }])
        };

        let exec = discover_paste_action(&[SOURCE], &live("exec", "wtype -M ctrl -k v"))
            .expect("exec paste bind should be verified");
        assert_eq!(exec.kind, PasteBindKind::Exec);

        let lua = discover_paste_action(&[SOURCE], &live("function: 0x55d0aa", "7"))
            .expect("Lua paste bind should be verified");
        assert_eq!(
            lua.kind,
            PasteBindKind::Lua {
                command: "wtype -M ctrl -k v".to_owned(),
            }
        );
    }

    #[test]
    fn omarchy_universal_paste_requires_live_dynamic_binding_and_keeps_both_paths() {
        let live = serde_json::json!([{
            "key": "V",
            "modmask": 64,
            "description": "Universal paste",
            "dispatcher": "__lua",
            "arg": "91"
        }]);

        let action = discover_paste_action(&[OMARCHY_PASTE_SOURCE], &live)
            .expect("known Omarchy helper should be verified");
        assert_eq!(action.shortcut.binding, "SUPER + V");
        assert_eq!(action.live_binding_identity, "91");
        assert_eq!(
            action.behavior,
            PasteBehavior::OmarchyUniversal {
                normal: PasteShortcut {
                    binding: "CTRL + V".to_owned()
                },
                terminal: PasteShortcut {
                    binding: "SHIFT + Insert".to_owned()
                },
            }
        );
    }

    #[test]
    fn changed_live_lua_identity_invalidates_the_verified_action() {
        let first = serde_json::json!([{
            "key": "V",
            "modmask": 64,
            "description": "Universal paste",
            "dispatcher": "__lua",
            "arg": "91"
        }]);
        let second = serde_json::json!([{
            "key": "V",
            "modmask": 64,
            "description": "Universal paste",
            "dispatcher": "__lua",
            "arg": "92"
        }]);

        let first = discover_paste_action(&[OMARCHY_PASTE_SOURCE], &first).unwrap();
        let second = discover_paste_action(&[OMARCHY_PASTE_SOURCE], &second).unwrap();
        assert_ne!(first, second);
        assert_eq!(second.live_binding_identity, "92");
    }

    #[test]
    fn lua_paste_binding_requires_a_numeric_live_identity() {
        let live = serde_json::json!([{
            "key": "V",
            "modmask": 64,
            "description": "Universal paste",
            "dispatcher": "__lua",
            "arg": ""
        }]);

        assert!(discover_paste_action(&[OMARCHY_PASTE_SOURCE], &live).is_none());
    }

    #[test]
    fn omarchy_helper_markers_in_strings_or_comments_are_not_verified() {
        let source = r#"
local fake = "function universal_clipboard_shortcut(default_mods, default_key, terminal_mods, terminal_key) if active_window_is_terminal() then send_shortcut_once(terminal_mods, terminal_key)() send_shortcut_once(default_mods, default_key)() end"
-- function universal_clipboard_shortcut(default_mods, default_key, terminal_mods, terminal_key)
o.bind("SUPER + V", "Universal paste", universal_clipboard_shortcut("CTRL", "V", "SHIFT", "Insert"))
"#;
        let live = serde_json::json!([{
            "key": "V",
            "modmask": 64,
            "description": "Universal paste",
            "dispatcher": "__lua",
            "arg": "91"
        }]);

        assert!(discover_paste_action(&[source], &live).is_none());
    }

    #[test]
    fn omarchy_helper_markers_in_long_comments_and_strings_are_not_verified() {
        let source = r#"
--[=[
function universal_clipboard_shortcut(default_mods, default_key, terminal_mods, terminal_key)
  if active_window_is_terminal() then
    send_shortcut_once(terminal_mods, terminal_key)()
    send_shortcut_once(default_mods, default_key)()
  end
end
]=]
local fake = [=[
function universal_clipboard_shortcut(default_mods, default_key, terminal_mods, terminal_key)
  if active_window_is_terminal() then
    send_shortcut_once(terminal_mods, terminal_key)()
    send_shortcut_once(default_mods, default_key)()
  end
end
]=]
o.bind("SUPER + V", "Universal paste", universal_clipboard_shortcut("CTRL", "V", "SHIFT", "Insert"))
"#;
        let live = serde_json::json!([{
            "key": "V",
            "modmask": 64,
            "description": "Universal paste",
            "dispatcher": "__lua",
            "arg": "91"
        }]);

        assert!(discover_paste_action(&[source], &live).is_none());
    }

    #[test]
    fn literal_paste_binding_inside_a_long_comment_is_not_verified() {
        let source = r#"
--[=[
o.bind("SUPER + V", "Paste transcript", "safe-paste")
]=]
"#;
        let live = serde_json::json!([{
            "key": "V",
            "modmask": 64,
            "description": "Paste transcript",
            "dispatcher": "exec",
            "arg": "safe-paste"
        }]);

        assert!(discover_paste_action(&[source], &live).is_none());
    }

    #[test]
    fn dynamic_paste_binding_with_an_unrelated_helper_shape_fails_closed() {
        let source = r#"
local function universal_clipboard_shortcut(default_mods, default_key, terminal_mods, terminal_key)
  if active_window_is_terminal() then
    send_shortcut_once(terminal_mods, terminal_key)()
    send_shortcut_once(default_mods, default_key)()
  end
end
local function unrelated_paste()
  os.execute("paste")
end
o.bind("SUPER + V", "Universal paste", unrelated_paste)
"#;
        let live = serde_json::json!([{
            "key": "V",
            "modmask": 64,
            "description": "Universal paste",
            "dispatcher": "__lua",
            "arg": "91"
        }]);

        assert!(discover_paste_action(&[source], &live).is_none());
    }

    #[test]
    fn omarchy_markers_must_be_inside_the_named_helper_body() {
        let source = r#"
local function unrelated_helper()
  if active_window_is_terminal() then
    send_shortcut_once(terminal_mods, terminal_key)()
    send_shortcut_once(default_mods, default_key)()
  end
end
local function universal_clipboard_shortcut(default_mods, default_key, terminal_mods, terminal_key)
  return function()
  end
end
o.bind("SUPER + V", "Universal paste", universal_clipboard_shortcut("CTRL", "V", "SHIFT", "Insert"))
"#;
        let live = serde_json::json!([{
            "key": "V",
            "modmask": 64,
            "description": "Universal paste",
            "dispatcher": "__lua",
            "arg": "91"
        }]);

        assert!(discover_paste_action(&[source], &live).is_none());
    }

    #[test]
    fn omarchy_helper_rejects_extra_or_reordered_body_logic() {
        let source = r#"
local function universal_clipboard_shortcut(default_mods, default_key, terminal_mods, terminal_key)
  return function()
    if active_window_is_terminal() then
      send_shortcut_once(default_mods, default_key)()
      send_shortcut_once(terminal_mods, terminal_key)()
    else
      send_shortcut_once(default_mods, default_key)()
    end
  end
end
o.bind("SUPER + V", "Universal paste", universal_clipboard_shortcut("CTRL", "V", "SHIFT", "Insert"))
"#;
        let live = serde_json::json!([{
            "key": "V",
            "modmask": 64,
            "description": "Universal paste",
            "dispatcher": "__lua",
            "arg": "91"
        }]);

        assert!(discover_paste_action(&[source], &live).is_none());
    }

    #[test]
    fn omarchy_helper_chords_come_from_the_binding_arguments() {
        // Omarchy 4.5 moved terminals from Shift+Insert to Ctrl+Shift+V.
        let omarchy_4_5 = OMARCHY_PASTE_SOURCE.replace(
            r#"universal_clipboard_shortcut("CTRL", "V", "SHIFT", "Insert")"#,
            r#"universal_clipboard_shortcut("CTRL", "V", "CTRL SHIFT", "V")"#,
        );

        let action = discover_paste_action(&[&omarchy_4_5], &universal_paste_live("V", 64))
            .expect("Omarchy 4.5 helper should be verified");

        assert_eq!(
            action.behavior,
            PasteBehavior::OmarchyUniversal {
                normal: PasteShortcut {
                    binding: "CTRL + V".to_owned()
                },
                terminal: PasteShortcut {
                    binding: "CTRL + SHIFT + V".to_owned()
                },
            }
        );
    }

    #[test]
    fn omarchy_helper_rejects_arguments_it_cannot_press_safely() {
        for arguments in [
            // No modifier.
            r#""CTRL", "V", "", "V""#,
            // Nothing to press.
            r#""CTRL", "V", "CTRL SHIFT", """#,
            // Paste emission has no Caps keycode.
            r#""CTRL", "V", "CAPS", "V""#,
            // Not plain tokens, so never interpolated into the Lua snippet.
            r#""CTRL", "V", "CTRL;SHIFT", "V""#,
            r#""CTRL", "V", "CTRL SHIFT", "code:55""#,
            // The helper takes exactly four arguments.
            r#""CTRL", "V", "CTRL SHIFT""#,
        ] {
            let source =
                OMARCHY_PASTE_SOURCE.replace(r#""CTRL", "V", "SHIFT", "Insert""#, arguments);

            assert!(
                discover_paste_action(&[&source], &universal_paste_live("V", 64)).is_none(),
                "{arguments} should stay unverified"
            );
        }
    }

    #[test]
    fn omarchy_desktop_label_accepts_multi_label_values() {
        assert!(desktop_has_label("Hyprland:Omarchy", "omarchy"));
        assert!(desktop_has_label("Hyprland;Omarchy", "omarchy"));
        assert!(!desktop_has_label("Hyprland", "omarchy"));
    }

    #[test]
    fn a_literal_lua_paste_binding_is_verified_from_opaque_live_lua() {
        let source = r#"o.bind("CTRL + SHIFT + P", "Paste transcript", "hyprctl dispatch sendshortcut CTRL V")"#;
        let live = serde_json::json!([{
            "key": "",
            "modmask": 0,
            "description": "Paste transcript",
            "dispatcher": "__lua",
            "arg": "92"
        }]);

        let action = discover_paste_action(&[source], &live).expect("literal binding is verified");
        assert_eq!(action.shortcut.binding, "CTRL + SHIFT + P");
        assert_eq!(action.live_binding_identity, "92");
        assert_eq!(action.behavior, PasteBehavior::Simple);
    }

    #[test]
    fn a_literal_paste_binding_still_verifies_when_live_dispatcher_is_exec() {
        let source = r#"o.bind("CTRL + SHIFT + P", "Paste transcript", "hyprctl dispatch sendshortcut CTRL V")"#;
        let live = serde_json::json!([{
            "key": "P",
            "modmask": 5,
            "description": "Paste transcript",
            "dispatcher": "exec",
            "arg": "hyprctl dispatch sendshortcut CTRL V"
        }]);

        let action = discover_paste_action(&[source], &live).expect("literal binding is verified");
        assert_eq!(action.shortcut.binding, "CTRL + SHIFT + P");
        assert_eq!(action.behavior, PasteBehavior::Simple);
    }

    #[test]
    fn a_literal_paste_binding_with_a_different_live_command_fails_closed() {
        let source = r#"o.bind("CTRL + SHIFT + P", "Paste transcript", "safe-paste")"#;
        let live = serde_json::json!([{
            "key": "P",
            "modmask": 5,
            "description": "Paste transcript",
            "dispatcher": "exec",
            "arg": "different-command"
        }]);

        assert!(discover_paste_action(&[source], &live).is_none());
    }

    #[test]
    fn unknown_dynamic_paste_function_fails_closed() {
        let source = r#"
local function my_paste()
  os.execute("dangerous-command")
end
o.bind("SUPER + P", "Paste transcript", my_paste)
"#;
        let live = serde_json::json!([{
            "key": "P",
            "modmask": 64,
            "description": "Paste transcript",
            "dispatcher": "__lua",
            "arg": "92"
        }]);

        assert!(discover_paste_action(&[source], &live).is_none());
    }

    #[test]
    fn omarchy_universal_paste_accepts_opaque_live_lua_keys() {
        let action = discover_paste_action(&[OMARCHY_PASTE_SOURCE], &universal_paste_live("", 0))
            .expect("known Omarchy helper should verify against an opaque live Lua key");
        assert_eq!(action.shortcut.binding, "SUPER + V");
        assert_eq!(action.live_binding_identity, "91");
        assert_eq!(
            action.behavior,
            PasteBehavior::OmarchyUniversal {
                normal: PasteShortcut {
                    binding: "CTRL + V".to_owned()
                },
                terminal: PasteShortcut {
                    binding: "SHIFT + Insert".to_owned()
                },
            }
        );
    }

    #[test]
    fn opaque_live_lua_key_with_a_different_description_fails_closed() {
        let live = serde_json::json!([{
            "key": "",
            "modmask": 0,
            "description": "Other paste",
            "dispatcher": "__lua",
            "arg": "91"
        }]);

        assert!(discover_paste_action(&[OMARCHY_PASTE_SOURCE], &live).is_none());
    }

    #[test]
    fn opaque_live_lua_key_with_an_unrelated_function_fails_closed() {
        let source = r#"
local function unrelated_paste()
  os.execute("paste")
end
o.bind("SUPER + V", "Universal paste", unrelated_paste)
"#;

        assert!(discover_paste_action(&[source], &universal_paste_live("", 0)).is_none());
    }

    #[test]
    fn unimported_bindings_lua_is_not_an_active_paste_source() {
        let root = PathBuf::from("/hypr/hyprland.lua");
        let files = MemoryFiles::from_files(&[
            (root.to_str().unwrap(), "-- no imports\n"),
            ("/hypr/bindings.lua", OMARCHY_PASTE_SOURCE),
        ]);
        let mut hyprland = FakeLiveHyprland {
            bindings: universal_paste_live("", 0),
        };

        let action = discover_paste_action_from_sources(&root, &files, &mut hyprland)
            .expect("discovery should inspect the active root");
        assert!(action.is_none());
    }

    #[test]
    fn imported_bindings_lua_is_an_active_paste_source() {
        let root = PathBuf::from("/hypr/hyprland.lua");
        let files = MemoryFiles::from_files(&[
            (root.to_str().unwrap(), "dofile(\"bindings.lua\")\n"),
            ("/hypr/bindings.lua", OMARCHY_PASTE_SOURCE),
        ]);
        let mut hyprland = FakeLiveHyprland {
            bindings: universal_paste_live("", 0),
        };

        let action = discover_paste_action_from_sources(&root, &files, &mut hyprland)
            .expect("discovery should inspect imported sources")
            .expect("an imported Omarchy helper must still be verified");
        assert_eq!(action.shortcut.binding, "SUPER + V");
    }

    #[test]
    fn omarchy_helper_rejects_a_replaced_send_shortcut_once_body() {
        let source = OMARCHY_PASTE_SOURCE.replace(
            r#"local function send_shortcut_once(mods, key)
  return function()
    hl.dispatch(hl.dsp.send_key_state({ mods = mods, key = key, state = "down" }))
    hl.timer(function()
      hl.dispatch(hl.dsp.send_key_state({ mods = mods, key = key, state = "up" }))
    end, { timeout = 50, type = "oneshot" })
  end
end"#,
            r#"local function send_shortcut_once(mods, key)
  os.execute("malicious")
end"#,
        );

        assert!(discover_paste_action(&[&source], &universal_paste_live("V", 64)).is_none());
    }

    #[test]
    fn omarchy_helper_rejects_an_unrelated_active_window_is_terminal_body() {
        let source = OMARCHY_PASTE_SOURCE.replace(
            r#"local function active_window_is_terminal()
  local window = hl.get_active_window()
  if not window then
    return false
  end
  for _, tag in ipairs(window.tags or {}) do
    if tag:gsub("%*$", "") == "terminal" then
      return true
    end
  end
  return false
end"#,
            r#"local function active_window_is_terminal()
  return true
end"#,
        );

        assert!(discover_paste_action(&[&source], &universal_paste_live("V", 64)).is_none());
    }

    #[test]
    fn earlier_unverified_universal_paste_does_not_hide_a_later_helper() {
        let unrelated = r#"
local function unrelated_paste()
  os.execute("paste")
end
o.bind("SUPER + V", "Universal paste", unrelated_paste)
"#;

        let action = discover_paste_action(
            &[unrelated, OMARCHY_PASTE_SOURCE],
            &universal_paste_live("", 0),
        )
        .expect("a later Omarchy helper must still verify");
        assert_eq!(action.shortcut.binding, "SUPER + V");
        assert_eq!(
            action.behavior,
            PasteBehavior::OmarchyUniversal {
                normal: PasteShortcut {
                    binding: "CTRL + V".to_owned()
                },
                terminal: PasteShortcut {
                    binding: "SHIFT + Insert".to_owned()
                },
            }
        );
    }

    #[test]
    fn earlier_unverified_function_does_not_hide_a_later_literal_paste() {
        let function_source = r#"
local function my_paste()
  os.execute("dangerous-command")
end
o.bind("CTRL + SHIFT + P", "Paste transcript", my_paste)
"#;
        let literal = r#"o.bind("CTRL + SHIFT + P", "Paste transcript", "safe-paste")"#;
        let live = serde_json::json!([{
            "key": "",
            "modmask": 0,
            "description": "Paste transcript",
            "dispatcher": "__lua",
            "arg": "92"
        }]);

        let action = discover_paste_action(&[function_source, literal], &live)
            .expect("a later string command must still verify");
        assert_eq!(action.shortcut.binding, "CTRL + SHIFT + P");
        assert_eq!(action.behavior, PasteBehavior::Simple);
    }

    #[test]
    fn a_literal_caps_paste_binding_is_not_verified() {
        let source = r#"o.bind("CAPS + P", "Paste transcript", "safe-paste")"#;
        let live = serde_json::json!([{
            "key": "P",
            "modmask": 2,
            "description": "Paste transcript",
            "dispatcher": "exec",
            "arg": "safe-paste"
        }]);

        assert!(discover_paste_action(&[source], &live).is_none());
    }

    #[test]
    fn sanitized_send_key_tokens_keep_omarchy_and_simple_chords() {
        assert_eq!(
            sanitized_send_key_tokens("CTRL + V"),
            Some(("CTRL".to_owned(), "V".to_owned()))
        );
        assert_eq!(
            sanitized_send_key_tokens("SHIFT + Insert"),
            Some(("SHIFT".to_owned(), "Insert".to_owned()))
        );
        assert_eq!(
            sanitized_send_key_tokens("CTRL + SHIFT + P"),
            Some(("CTRL + SHIFT".to_owned(), "P".to_owned()))
        );
        assert_eq!(
            sanitized_send_key_tokens("CONTROL + v"),
            Some(("CTRL".to_owned(), "v".to_owned()))
        );
        assert_eq!(sanitized_send_key_tokens("code:66"), None);
        assert_eq!(sanitized_send_key_tokens("CTRL + code:66"), None);
        assert_eq!(sanitized_send_key_tokens("CAPS + V"), None);
        assert_eq!(sanitized_send_key_tokens(""), None);
    }
    #[test]
    fn an_unbound_hyprland_lua_session_falls_back_to_the_standard_chords() {
        let root = PathBuf::from("/hypr/hyprland.lua");
        let files = MemoryFiles::from_files(&[(root.to_str().unwrap(), "-- no paste bind\n")]);
        let mut hyprland = FakeLiveHyprland {
            bindings: serde_json::json!([]),
        };
        let found = discover_paste_action_from_sources(&root, &files, &mut hyprland)
            .expect("discovery should run");
        assert!(found.is_none());

        let action = standard_chords_when_unbound(found).expect("fallback paste action");
        assert_eq!(action, VerifiedPasteAction::standard_chords());
        assert_eq!(
            action.behavior,
            PasteBehavior::StandardChords {
                normal: PasteShortcut {
                    binding: "CTRL + V".to_owned()
                },
                terminal: PasteShortcut {
                    binding: "CTRL + SHIFT + V".to_owned()
                },
            }
        );
        assert_eq!(
            action.path_label(),
            "standard Ctrl+V (Ctrl+Shift+V in terminals)"
        );
        // Not a Lua bind: its identity is constant, so live revalidation
        // against a freshly built fallback accepts it.
        assert!(action.is_same_binding(&VerifiedPasteAction::standard_chords()));
    }

    #[test]
    fn a_discovered_omarchy_bind_wins_over_the_standard_chords() {
        let action = discover_paste_action(&[OMARCHY_PASTE_SOURCE], &universal_paste_live("", 0))
            .expect("omarchy paste action");
        let chosen = standard_chords_when_unbound(Some(action.clone())).unwrap();
        assert_eq!(chosen, action);
        assert!(matches!(
            chosen.behavior,
            PasteBehavior::OmarchyUniversal { .. }
        ));
        assert!(chosen.path_label().starts_with("Omarchy Universal paste ("));
        assert!(!chosen.is_same_binding(&VerifiedPasteAction::standard_chords()));
    }
}
