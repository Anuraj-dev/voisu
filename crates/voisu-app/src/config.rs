//! Minimal persisted daemon configuration.
//!
//! Today this holds the Deepgram Provider switch, Delivery mode, Writing Mode,
//! Developer Prompt Rendering policy, Tone, and ASR mode. It is persisted as TOML at
//! `$XDG_CONFIG_HOME/voisu/config.toml` (default `~/.config/voisu/config.toml`).
//! `asr_mode` is re-read at Start/Replay admission under the shared config lock.
//! Other keys may still be snapshotted at daemon start.
//!
//! Environment-configured options also live here: the local formatting
//! rollback switch (`VOISU_ENABLE_DPR`, on when unset), the cloud formatter
//! gate (`VOISU_ENABLE_QWEN_FORMAT`, off when unset) and the transcription
//! language (`VOISU_TRANSCRIPTION_LANGUAGE`, read by
//! [`transcription_language`] at each Recording boundary and shared by the
//! Groq and Deepgram request builders). Intent Reconstruction follows
//! Writing Mode ([`intent_reconstruction_enabled`]);
//! `VOISU_ENABLE_INTENT_RECONSTRUCTION` is only a Smart-mode force-off.
//!
//! The Deepgram default is **ON**: a fresh install runs the reconciled
//! dual-Provider path for the best jargon accuracy, and the user opts into the
//! fast Groq-only path with `voisu deepgram off` (or the
//! `VOISU_DISABLE_DEEPGRAM` env override). Writing Mode defaults to **Smart**
//! on a fresh install; unreadable files and unknown values fail closed to
//! Literal. Rendering Policy defaults to **Adaptive**; unreadable files and
//! unknown values fail closed to **Natural** (local-only safest). Tone
//! defaults to **Formal**, and unreadable files and unknown values also
//! resolve to Formal. The file is
//! deliberately hand-parsed — a few small root keys do not justify a full TOML
//! dependency, and the parser tolerates comments, blank lines, surrounding
//! whitespace, and unrelated keys so a hand-edited file degrades to a defined
//! default rather than erroring.
//!
//! **Snapshot rule (DPR):** `rendering_policy` is intended to be snapshotted at
//! Recording start. Mid-utterance config flips must not affect in-flight work.
//! Pure resolution tests cover the snapshot contract here; full daemon wire is
//! DPR-T5. Persisting the policy does **not** change Smart Writing outcomes.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Re-export for CLI and callers that already import config modes.
pub use voisu_core::{AsrMode, CloudModel, RenderingPolicy, Tone};

/// The single configuration key: whether the Deepgram Provider is enabled.
const DEEPGRAM_ENABLED_KEY: &str = "deepgram_enabled";

/// The root configuration key selecting how a final Transcript is delivered.
const DELIVERY_MODE_KEY: &str = "delivery_mode";

/// The root configuration key selecting Smart vs Literal Writing Mode.
const WRITING_MODE_KEY: &str = "writing_mode";

/// The root configuration key selecting Developer Prompt Rendering policy.
const RENDERING_POLICY_KEY: &str = "rendering_policy";

/// The root configuration key selecting Formal or Informal Tone.
const TONE_KEY: &str = "tone";

/// The root configuration key selecting Cloud or Local ASR.
pub(crate) const ASR_MODE_KEY: &str = "asr_mode";

/// Bare and quoted spellings of [`ASR_MODE_KEY`]. Escaped keys are not decoded
/// and must not be treated as this key.
pub(crate) fn is_asr_mode_key(key: &str) -> bool {
    key == ASR_MODE_KEY || key == "\"asr_mode\"" || key == "'asr_mode'"
}

/// Rollback switch for the DPR pipeline (local formatting). Unset leaves it on
/// ([`DEFAULT_DPR_ENABLED`]); `1` or `true` keep it on; `0`, `false`, or any
/// other present value roll back to Smart Writing.
pub const ENABLE_DPR_ENV: &str = "VOISU_ENABLE_DPR";

/// Explicit rollout gate for the small-edit formatting job. Off by default so
/// Tickets 1–2 can ship without enabling Qwen formatting. Only `1` or `true`
/// switch the formatting cloud contract off #139 derivation.
pub const ENABLE_QWEN_FORMAT_ENV: &str = "VOISU_ENABLE_QWEN_FORMAT";
/// Emergency Smart-mode rollback for Intent Reconstruction. Unset leaves IR
/// on when Writing Mode is Smart. Only `1` or `true` keep it on; any other
/// present value force-off. Literal Writing Mode disables IR regardless.
pub const ENABLE_INTENT_RECONSTRUCTION_ENV: &str = "VOISU_ENABLE_INTENT_RECONSTRUCTION";

/// Environment override selecting the transcription language requested from
/// every active transcription Provider: Groq's `language` request field and
/// Deepgram's streaming `language` query parameter both receive exactly this
/// value, resolved once per Recording boundary. Values are normalized to
/// lowercase and validated permissively (see
/// [`resolve_transcription_language`]); unset keeps the historic
/// [`crate::system::DEFAULT_TRANSCRIPTION_LANGUAGE`] behavior with no
/// diagnostic, and an invalid value fails closed to that default with a
/// local diagnostic rather than a per-provider guess.
pub const TRANSCRIPTION_LANGUAGE_ENV: &str = "VOISU_TRANSCRIPTION_LANGUAGE";

/// Longest language tag accepted from [`TRANSCRIPTION_LANGUAGE_ENV`]. Every
/// common BCP-47 form (`en`, `en-US`, `zh-Hans-CN`, `yue-Hant-HK`, `es-419`)
/// and Deepgram's `multi` fit well inside 16 ASCII bytes; anything longer is
/// not a language code and is refused.
pub const MAX_LANGUAGE_TAG_BYTES: usize = 16;

/// How Voisu delivers a final Transcript. Both modes first put the
/// Transcript on the clipboard.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DeliveryMode {
    /// Paste the Transcript into the focused window.
    #[default]
    Paste,
    /// Leave the Transcript on the clipboard for the user to paste.
    Copy,
}

impl DeliveryMode {
    /// The hand-authored TOML value persisted for this mode.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Paste => "paste",
            Self::Copy => "copy",
        }
    }
}

/// A persisted `delivery_mode` value. Older releases stored `type`,
/// `clipboard`, and `guarded`; they load as data and are rewritten only on
/// the next Delivery change. `type` and `guarded` both pasted. `clipboard`
/// meant "press the Hyprland paste shortcut" on Hyprland but "copy only"
/// elsewhere, so its meaning depends on the session of the process asking:
/// only the running service's answer is authoritative for it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoredDelivery {
    /// The user chose `paste` or `copy` under the current names.
    Mode(DeliveryMode),
    /// `type` or `guarded`.
    LegacyPaste,
    /// `clipboard`.
    LegacyClipboard,
}

impl From<DeliveryMode> for StoredDelivery {
    fn from(mode: DeliveryMode) -> Self {
        Self::Mode(mode)
    }
}

/// How Voisu turns a Validated Transcript into a Rendered Transcript.
///
/// `Smart` applies Formatting and optional Minimal Grammar Correction, and
/// enables Intent Reconstruction when Source Transcripts disagree.
/// `Literal` preserves spoken wording while still honoring explicit formatting
/// commands, and leaves Intent Reconstruction off. The type is `Copy` so a
/// Recording can snapshot the resolved mode before work begins and keep that
/// snapshot stable through Delivery.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WritingMode {
    /// Apply local Formatting and, when eligible, Minimal Grammar Correction.
    #[default]
    Smart,
    /// Preserve wording; only explicit formatting commands change the text.
    Literal,
}

impl WritingMode {
    /// The word users see and type (`voisu writing clean|exact`), also the
    /// TOML value persisted for this mode. Earlier releases stored
    /// `smart`/`literal`; those still load.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Smart => "clean",
            Self::Literal => "exact",
        }
    }
}

/// The word users see and type for a Rendering Policy
/// (`voisu layout plain|auto|sections`), also the TOML value persisted for
/// it. [`RenderingPolicy::as_str`] stays the internal name the formatting
/// pipeline and cloud request use; earlier releases stored that name, and it
/// still loads.
pub fn layout_name(policy: RenderingPolicy) -> &'static str {
    match policy {
        RenderingPolicy::Natural => "plain",
        RenderingPolicy::Adaptive => "auto",
        RenderingPolicy::Structured => "sections",
    }
}

/// Parses a layout word typed by the user. Only the current words are
/// accepted on the command line.
pub fn parse_layout(value: &str) -> Option<RenderingPolicy> {
    match value {
        "plain" => Some(RenderingPolicy::Natural),
        "auto" => Some(RenderingPolicy::Adaptive),
        "sections" => Some(RenderingPolicy::Structured),
        _ => None,
    }
}

/// Outcome of loading `writing_mode` from a config source. Distinct from a
/// plain `Option` so missing (Smart default) and fail-closed (Literal) never
/// collapse into the same path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WritingModeLoad {
    /// File missing, or readable file with no root-scope `writing_mode` key.
    Missing,
    /// Unreadable file, or a present root key with an unrecognised value.
    FailClosed,
    /// A recognised `smart` or `literal` value.
    Known(WritingMode),
}

/// Outcome of loading `rendering_policy` from a config source. Distinct from a
/// plain `Option` so missing (Adaptive default) and fail-closed (Natural)
/// never collapse into the same path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RenderingPolicyLoad {
    /// File missing, or readable file with no root-scope `rendering_policy` key.
    Missing,
    /// Unreadable file, or a present root key with an unrecognised value.
    FailClosed,
    /// A recognised `natural`, `adaptive`, or `structured` value.
    Known(RenderingPolicy),
}

/// Presence disables the Deepgram Provider regardless of the persisted file,
/// mirroring `VOISU_DISABLE_DIRECT_DELIVERY`/`VOISU_DISABLE_SHORTCUTS`.
const DISABLE_DEEPGRAM_ENV: &str = "VOISU_DISABLE_DEEPGRAM";

/// Deepgram is ON by default, so a fresh install runs the reconciled
/// dual-Provider path for the best jargon accuracy until the user runs
/// `voisu deepgram off`.
pub const DEFAULT_DEEPGRAM_ENABLED: bool = true;

/// Writing Mode defaults to Smart so a fresh install gets Formatting (and
/// optional Minimal Grammar when eligible). Unreadable or invalid config fails
/// closed to Literal instead — see `resolve_writing_mode`.
pub const DEFAULT_WRITING_MODE: WritingMode = WritingMode::Smart;

/// Rendering Policy defaults to Adaptive (constants JSON / #144). Unreadable
/// or invalid config fails closed to Natural (local-only safest) — see
/// `resolve_rendering_policy`.
pub const DEFAULT_RENDERING_POLICY: RenderingPolicy = voisu_core::DEFAULT_RENDERING_POLICY;

/// Local formatting (the DPR pipeline with no cloud formatter) is the shipped
/// path; [`ENABLE_DPR_ENV`] set to `0` or `false` rolls back to Smart Writing.
pub const DEFAULT_DPR_ENABLED: bool = true;

/// Qwen small-edit formatting stays off until a test host sets
/// [`ENABLE_QWEN_FORMAT_ENV`] to `1` or `true`. Independent of
/// [`DEFAULT_DPR_ENABLED`]: silence/outro and validate-before-format can
/// ship while this remains false.
pub const DEFAULT_QWEN_FORMAT_ENABLED: bool = false;

/// Whether the Deepgram Provider is enabled for Recordings.
///
/// The env override `DISABLE_DEEPGRAM_ENV` wins over the persisted file: when
/// it is set, Deepgram is disabled regardless of the file. Otherwise the
/// persisted `config.toml` decides, defaulting to [`DEFAULT_DEEPGRAM_ENABLED`]
/// (ON) when the file is absent, unreadable, or does not carry the key.
pub fn deepgram_enabled() -> bool {
    resolve(
        std::env::var_os(DISABLE_DEEPGRAM_ENV).is_some(),
        read_setting(&config_path()),
    )
}

/// Persists the Deepgram toggle, creating the `voisu` config directory if
/// needed, and returns the path written so the CLI can report it.
pub fn set_deepgram_enabled(enabled: bool) -> Result<PathBuf, String> {
    set_deepgram_enabled_at(&config_path(), enabled)
}

/// Path-scoped Deepgram setter so concurrent lock tests do not touch process env.
pub(crate) fn set_deepgram_enabled_at(path: &Path, enabled: bool) -> Result<PathBuf, String> {
    let _lock = ConfigLock::acquire(path)?;
    write_setting(path, enabled)?;
    Ok(path.to_path_buf())
}

/// The configured Delivery mode. Missing, unreadable, and unrecognised values
/// all degrade to [`DeliveryMode::Paste`].
pub fn delivery_mode() -> DeliveryMode {
    resolve_delivery_mode(
        read_delivery_mode(&config_path()),
        legacy_clipboard_had_paste_shortcut,
    )
}

/// The Delivery value in the config file, without resolving what it means in
/// this process's session. `None` when missing, unreadable, or unrecognised.
pub fn stored_delivery() -> Option<StoredDelivery> {
    read_delivery_mode(&config_path())
}

/// Whether a legacy `clipboard` value was pasting: true only in a Hyprland
/// session with a verified paste shortcut. Discovery runs `hyprctl`, so the
/// answer is cached for the life of the process.
fn legacy_clipboard_had_paste_shortcut() -> bool {
    static PASTES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *PASTES.get_or_init(|| {
        crate::hyprland_bindings::hyprland_press_path_available()
            && crate::hyprland_bindings::discover_live_bound_paste_action().is_some()
    })
}

/// Persists the Delivery mode, creating the `voisu` config directory if needed,
/// and returns the path written so the CLI can report it.
pub fn set_delivery_mode(mode: DeliveryMode) -> Result<PathBuf, String> {
    let path = config_path();
    let _lock = ConfigLock::acquire(&path)?;
    write_delivery_mode(&path, mode)?;
    Ok(path)
}

/// The configured Writing Mode.
///
/// A missing file or missing key resolves to [`DEFAULT_WRITING_MODE`] (Smart).
/// An unreadable file or a present but unrecognised value fails closed to
/// [`WritingMode::Literal`]. There is no environment override in v1.
pub fn writing_mode() -> WritingMode {
    resolve_writing_mode(read_writing_mode(&config_path()))
}

/// Persists the Writing Mode, creating the `voisu` config directory if needed,
/// and returns the path written so the CLI can report it.
pub fn set_writing_mode(mode: WritingMode) -> Result<PathBuf, String> {
    let path = config_path();
    let _lock = ConfigLock::acquire(&path)?;
    write_writing_mode(&path, mode)?;
    Ok(path)
}

/// The configured Developer Prompt Rendering policy.
///
/// A missing file or missing key resolves to [`DEFAULT_RENDERING_POLICY`]
/// (Adaptive). An unreadable file or a present but unrecognised value fails
/// closed to [`RenderingPolicy::Natural`]. There is no environment override
/// in v1. Callers that process a Recording should snapshot this value at
/// Recording start so mid-utterance config flips do not affect in-flight work.
pub fn rendering_policy() -> RenderingPolicy {
    resolve_rendering_policy(read_rendering_policy(&config_path()))
}

/// The configured Tone. A missing file or key, an unreadable file, and an
/// unrecognised value all resolve to [`Tone::Formal`], so informal output
/// only ever follows an explicit `voisu tone informal`. Callers snapshot this
/// at Recording start, like [`rendering_policy`].
pub fn tone() -> Tone {
    read_tone(&config_path()).unwrap_or_default()
}

/// Whether the Developer Prompt Rendering pipeline is active for this daemon
/// process. On unless [`ENABLE_DPR_ENV`] rolls it back. This is deliberately
/// not inferred from `rendering_policy`: policy can be configured while the
/// rollback switch is set.
pub fn dpr_enabled() -> bool {
    resolve_dpr_enabled(std::env::var(ENABLE_DPR_ENV).ok().as_deref())
}

/// Unset is the packaged default (on); a present value must say `1`/`true`.
fn resolve_dpr_enabled(value: Option<&str>) -> bool {
    value.map_or(DEFAULT_DPR_ENABLED, parse_dpr_enablement)
}

/// Whether the small-edit formatting contract is active. Independent of
/// [`dpr_enabled`]: DPR can run on the existing #139 derivation path while
/// this formatter remains off. Unset, `0`, `false`, or any value other than
/// `1`/`true` is the instant rollback switch ([`ENABLE_QWEN_FORMAT_ENV`]).
pub fn qwen_format_enabled() -> bool {
    resolve_qwen_format_enabled(std::env::var(ENABLE_QWEN_FORMAT_ENV).ok().as_deref())
}

/// Whether Intent Reconstruction may run for this daemon process.
///
/// Smart Writing Mode enables it; Literal disables it. The env var is not a
/// user switch — it only force-off Smart (`0` / `false` / any value other
/// than `1`/`true`). Unset + Smart is the packaged default (on).
pub fn intent_reconstruction_enabled() -> bool {
    resolve_intent_reconstruction(
        writing_mode(),
        std::env::var(ENABLE_INTENT_RECONSTRUCTION_ENV)
            .ok()
            .as_deref(),
    )
}

/// Pure IR gate: Writing Mode is the user switch; env is Smart-only rollback.
fn resolve_intent_reconstruction(mode: WritingMode, env: Option<&str>) -> bool {
    mode == WritingMode::Smart && env.map(parse_dpr_enablement).unwrap_or(true)
}

fn parse_dpr_enablement(value: &str) -> bool {
    matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true")
}

/// Unset is the packaged default (off); only an explicit `1`/`true` turns the
/// cloud formatter on.
fn resolve_qwen_format_enabled(value: Option<&str>) -> bool {
    value.map_or(DEFAULT_QWEN_FORMAT_ENABLED, parse_dpr_enablement)
}

/// The transcription language this process requests from every transcription
/// Provider, resolved once per Recording boundary so the value the Groq and
/// Deepgram requests carry is exactly the value the Recording's language
/// declarations (and therefore EnglishEligibility) recorded. Unset keeps the
/// historic default with no diagnostic; an invalid value falls back to the
/// default with a local (stderr/journal) diagnostic.
pub fn transcription_language() -> String {
    let default = crate::system::DEFAULT_TRANSCRIPTION_LANGUAGE;
    let (language, diagnostic) = match std::env::var(TRANSCRIPTION_LANGUAGE_ENV) {
        Ok(value) => resolve_transcription_language(Some(&value)),
        Err(std::env::VarError::NotPresent) => resolve_transcription_language(None),
        Err(std::env::VarError::NotUnicode(_)) => (
            default.to_owned(),
            Some(format!(
                "{TRANSCRIPTION_LANGUAGE_ENV} is not valid Unicode; \
                 falling back to {default}"
            )),
        ),
    };
    if let Some(diagnostic) = diagnostic {
        // Local-only: the daemon journal or the invoking CLI's stderr.
        eprintln!("{diagnostic}");
    }
    language
}

/// Pure resolution of the configured transcription language so the fallback
/// rule is testable without touching the process environment. Returns the
/// language to request and an optional local diagnostic.
///
/// * `None` (the variable is unset) is exactly the historic behavior: the
///   default language, no diagnostic.
/// * A permissive language tag — a 2–8 letter primary subtag (ISO 639-1/-3,
///   or a provider code such as Deepgram's `multi`) followed by optional
///   1–8 character alphanumeric BCP-47-style subtags, case-normalized to
///   lowercase, total length capped at [`MAX_LANGUAGE_TAG_BYTES`] — is
///   forwarded to both providers verbatim.
/// * Anything else fails closed to the default with a diagnostic naming the
///   rejected value, so one typo can never desynchronize the two providers'
///   requests.
pub fn resolve_transcription_language(raw: Option<&str>) -> (String, Option<String>) {
    let default = crate::system::DEFAULT_TRANSCRIPTION_LANGUAGE;
    let Some(raw) = raw else {
        return (default.to_owned(), None);
    };
    let normalized = raw.trim().to_ascii_lowercase();
    if language_tag_is_allowed(&normalized) {
        return (normalized, None);
    }
    (
        default.to_owned(),
        Some(format!(
            "{TRANSCRIPTION_LANGUAGE_ENV}={raw:?} is not a usable language code \
             (lowercase letters, digits, and single hyphens, e.g. en, en-US, \
             es-419, multi); falling back to {default}"
        )),
    )
}

/// Whether `normalized` (already trimmed and lowercased) is a plausible
/// transcription language tag. The check is deliberately permissive — an
/// unknown but well-formed code is the provider's to reject visibly — but it
/// refuses values that cannot be a language code at all: wrong shape, a
/// leading/trailing/double hyphen, or anything past
/// [`MAX_LANGUAGE_TAG_BYTES`].
fn language_tag_is_allowed(normalized: &str) -> bool {
    if normalized.is_empty() || normalized.len() > MAX_LANGUAGE_TAG_BYTES {
        return false;
    }
    let mut subtags = normalized.split('-');
    let Some(primary) = subtags.next() else {
        return false;
    };
    (2..=8).contains(&primary.len())
        && primary.bytes().all(|byte| byte.is_ascii_lowercase())
        && subtags.all(|subtag| {
            (1..=8).contains(&subtag.len())
                && subtag
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

/// Persists the Rendering Policy, creating the `voisu` config directory if
/// needed, and returns the path written so the CLI can report it.
pub fn set_rendering_policy(policy: RenderingPolicy) -> Result<PathBuf, String> {
    let path = config_path();
    let _lock = ConfigLock::acquire(&path)?;
    write_rendering_policy(&path, policy)?;
    Ok(path)
}

/// Persists the Tone, creating the `voisu` config directory if needed, and
/// returns the path written so the CLI can report it.
pub fn set_tone(tone: Tone) -> Result<PathBuf, String> {
    let path = config_path();
    let _lock = ConfigLock::acquire(&path)?;
    write_tone(&path, tone)?;
    Ok(path)
}

/// An On/Off setting stored as a root key, `key = "on"` or `key = "off"`. Each
/// defaults to on when the key or the config file is missing. A value Voisu
/// cannot read keeps the update check off and the star prompt on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Switch {
    /// `update_check`: the daily automatic check for a newer release. Off
    /// leaves only `voisu update --check`, which the user asks for.
    UpdateCheck,
    /// `star_prompt`: the one-time GitHub star prompt. Off hides both the
    /// notification and the TUI Home line.
    StarPrompt,
}

impl Switch {
    fn key(self) -> &'static str {
        match self {
            Switch::UpdateCheck => "update_check",
            Switch::StarPrompt => "star_prompt",
        }
    }

    /// The value when the key is present but unrecognised, or the config
    /// cannot be read. The update check is a network opt-out, so a value the
    /// user may have meant as "no" keeps it off.
    fn when_unclear(self) -> bool {
        match self {
            Switch::UpdateCheck => false,
            Switch::StarPrompt => true,
        }
    }
}

/// `cloud_model`: which cloud pipeline transcribes under the Cloud engine.
/// Read at every Recording boundary, so a change applies to the next
/// Recording.
const CLOUD_MODEL_KEY: &str = "cloud_model";
const CLOUD_MODEL_COMMENT: &str = "# Cloud model: accurate (Groq and Deepgram, with Intent Reconstruction) or instant (Nari Labs alone, faster, misses more names). `voisu cloud-model`; the next Recording uses it.";
/// The settings `cloud_model` replaced, read while it is unset and removed,
/// with their comments, when it is written: `transcriber = "narilabs"` and
/// the earlier `narilabs = "on"` both mean Instant.
const LEGACY_TRANSCRIBER_KEY: &str = "transcriber";
const LEGACY_TRANSCRIBER_COMMENT: &str = "# Cloud transcriber: default (Groq and Deepgram), or narilabs or assemblyai alone for testing, with no Groq, Deepgram, or Intent Reconstruction. `voisu transcriber`; restart Voisu to apply.";
const LEGACY_NARILABS_KEY: &str = "narilabs";
const LEGACY_NARILABS_COMMENT: &str = "# Nari Labs alone (testing): no Groq, Deepgram, or Intent Reconstruction. `voisu narilabs on|off`; restart Voisu to apply.";

/// The configured Cloud model: `cloud_model`, else a legacy `transcriber` or
/// `narilabs` setting, else Accurate.
pub fn cloud_model() -> CloudModel {
    cloud_model_at(&config_path())
}

/// The Cloud model in `path`, from one read of the file, so a concurrent
/// write (always an atomic rename) is seen whole or not at all. `cloud_model`
/// wins; without it, a legacy `transcriber = "narilabs"` or `narilabs = "on"`
/// (or `true`) means Instant. Anything else, an unknown value, or no readable
/// config is Accurate.
pub(crate) fn cloud_model_at(path: &Path) -> CloudModel {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return CloudModel::Accurate;
    };
    let lines = toml_lines(&contents);
    if let Some(value) = root_value(&lines, CLOUD_MODEL_KEY) {
        return CloudModel::parse(unquoted(value)).unwrap_or_default();
    }
    if let Some(value) = root_value(&lines, LEGACY_TRANSCRIBER_KEY) {
        return if unquoted(value).trim().eq_ignore_ascii_case("narilabs") {
            CloudModel::Instant
        } else {
            CloudModel::Accurate
        };
    }
    match root_value(&lines, LEGACY_NARILABS_KEY).map(|value| unquoted(value).to_ascii_lowercase())
    {
        Some(value) if value == "on" || value == "true" => CloudModel::Instant,
        _ => CloudModel::Accurate,
    }
}

/// Persists the Cloud model and returns the path written.
pub fn set_cloud_model(model: CloudModel) -> Result<PathBuf, String> {
    set_cloud_model_at(&config_path(), model)
}

/// Writes `cloud_model = "..."` with its comment under the config lock,
/// removing the legacy `transcriber` and `narilabs` settings and their
/// comments. Every other line, in the root table or any other, is kept.
pub(crate) fn set_cloud_model_at(path: &Path, model: CloudModel) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("config path has no parent: {}", path.display()))?;
    let _lock = ConfigLock::acquire(path)?;
    let existing = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(format!(
                "cannot read existing config {} before writing: {error}",
                path.display()
            ));
        }
    };
    write_atomic(
        path,
        parent,
        &rewrite_root_setting(
            &existing,
            CLOUD_MODEL_KEY,
            &format!("\"{}\"", model.as_str()),
            CLOUD_MODEL_COMMENT,
            &[LEGACY_TRANSCRIBER_KEY, LEGACY_NARILABS_KEY],
            &[LEGACY_TRANSCRIBER_COMMENT, LEGACY_NARILABS_COMMENT],
        ),
    )?;
    Ok(path.to_path_buf())
}

/// What one config line is, read the way a TOML parser would: a `#` or `[`
/// inside a string, and the lines of a multi-line array or string, are part
/// of a value, not a comment, a table header, or a new key.
#[derive(Debug, PartialEq)]
enum TomlLine<'a> {
    /// Blank, comment-only, or not a statement Voisu understands.
    Trivia,
    /// A `[table]` or `[[array]]` header.
    Header,
    /// The first line of `key = value`. `value` is that line's value text,
    /// trimmed, without a trailing comment.
    Key { key: &'a str, value: &'a str },
    /// A later line of a value that spans lines.
    Continuation,
}

/// Where the scan is between lines: inside a multi-line string, or inside
/// this many open `[`/`{`.
#[derive(Clone, Copy, Default)]
struct TomlScan {
    string: Option<&'static str>,
    depth: usize,
}

impl TomlScan {
    fn in_value(self) -> bool {
        self.string.is_some() || self.depth > 0
    }

    /// Advances over `text`, a value or part of one. Returns where a comment
    /// starts, if one does.
    fn advance(&mut self, text: &str) -> Option<usize> {
        let bytes = text.as_bytes();
        let mut at = 0;
        while at < bytes.len() {
            if let Some(close) = self.string {
                if close == "\"\"\"" && bytes[at] == b'\\' {
                    at += 2;
                } else if bytes[at..].starts_with(close.as_bytes()) {
                    self.string = None;
                    at += close.len();
                } else {
                    at += 1;
                }
                continue;
            }
            match bytes[at] {
                b'#' => return Some(at),
                b'"' if bytes[at..].starts_with(b"\"\"\"") => {
                    self.string = Some("\"\"\"");
                    at += 3;
                }
                b'\'' if bytes[at..].starts_with(b"'''") => {
                    self.string = Some("'''");
                    at += 3;
                }
                quote @ (b'"' | b'\'') => {
                    // A one-line string; basic strings have escapes.
                    at += 1;
                    while at < bytes.len() && bytes[at] != quote {
                        at += if quote == b'"' && bytes[at] == b'\\' {
                            2
                        } else {
                            1
                        };
                    }
                    at += 1;
                }
                b'[' | b'{' => {
                    self.depth += 1;
                    at += 1;
                }
                b']' | b'}' => {
                    self.depth = self.depth.saturating_sub(1);
                    at += 1;
                }
                _ => at += 1,
            }
        }
        None
    }
}

/// Classifies every line of `contents`; see [`TomlLine`].
fn toml_lines(contents: &str) -> Vec<(&str, TomlLine<'_>)> {
    let mut scan = TomlScan::default();
    contents
        .lines()
        .map(|line| {
            if scan.in_value() {
                scan.advance(line);
                return (line, TomlLine::Continuation);
            }
            let trimmed = line.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                return (line, TomlLine::Trivia);
            }
            if trimmed.starts_with('[') {
                return (line, TomlLine::Header);
            }
            let Some(equals) = key_end(trimmed) else {
                return (line, TomlLine::Trivia);
            };
            let value = &trimmed[equals + 1..];
            let value = match scan.advance(value) {
                Some(comment) => &value[..comment],
                None => value,
            };
            (
                line,
                TomlLine::Key {
                    key: trimmed[..equals].trim(),
                    value: value.trim(),
                },
            )
        })
        .collect()
}

/// The byte offset of the `=` ending a statement's key, skipping any `=`
/// inside a quoted key.
fn key_end(statement: &str) -> Option<usize> {
    let mut quote = None;
    for (at, byte) in statement.bytes().enumerate() {
        match (quote, byte) {
            (None, b'"' | b'\'') => quote = Some(byte),
            (Some(open), _) if byte == open => quote = None,
            (None, b'=') => return Some(at),
            (None, b'#') => return None,
            _ => {}
        }
    }
    None
}

/// The value of the root table's `key`, if the config sets it.
fn root_value<'a>(lines: &[(&'a str, TomlLine<'a>)], key: &str) -> Option<&'a str> {
    lines
        .iter()
        .take_while(|(_, kind)| *kind != TomlLine::Header)
        .find_map(|(_, kind)| match kind {
            TomlLine::Key { key: name, value } if names_key(name, key) => Some(*value),
            _ => None,
        })
}

/// A string value's contents, or the value as written when it is not quoted.
fn unquoted(value: &str) -> &str {
    quoted_string(value).unwrap_or(value)
}

/// `existing` with the root `key` set to `value` (already a TOML literal),
/// `comment` directly above it, at the end of the root table. Any earlier
/// `key`, every root statement named in `removed_keys` (all its lines), and
/// root comment lines equal to `comment` or one of `removed_comments` go.
/// Every other line is kept as it was.
fn rewrite_root_setting(
    existing: &str,
    key: &str,
    value: &str,
    comment: &str,
    removed_keys: &[&str],
    removed_comments: &[&str],
) -> String {
    let mut lines: Vec<&str> = Vec::new();
    let mut root_end = None;
    let mut dropping = false;
    for (line, kind) in toml_lines(existing) {
        let in_root = root_end.is_none();
        let keep = match kind {
            TomlLine::Header => {
                root_end.get_or_insert(lines.len());
                dropping = false;
                true
            }
            TomlLine::Key { key: name, .. } => {
                dropping = in_root
                    && std::iter::once(key)
                        .chain(removed_keys.iter().copied())
                        .any(|removed| names_key(name, removed));
                !dropping
            }
            TomlLine::Continuation => !dropping,
            TomlLine::Trivia => {
                dropping = false;
                let text = line.trim();
                !(in_root
                    && std::iter::once(comment)
                        .chain(removed_comments.iter().copied())
                        .any(|removed| text == removed))
            }
        };
        if keep {
            lines.push(line);
        }
    }
    let mut insert_at = root_end.unwrap_or(lines.len());
    while insert_at > 0 && lines[insert_at - 1].trim().is_empty() {
        insert_at -= 1;
    }
    let setting = format!("{key} = {value}");
    lines.insert(insert_at, &setting);
    lines.insert(insert_at, comment);
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// Whether `switch` is on in the user's config.
pub fn switch(switch: Switch) -> bool {
    switch_at(&config_path(), switch)
}

/// Persists `switch`, keeping every other line, and returns the path written.
pub fn set_switch(switch: Switch, on: bool) -> Result<PathBuf, String> {
    set_switch_at(&config_path(), switch, on)
}

pub(crate) fn switch_at(path: &Path, switch: Switch) -> bool {
    match std::fs::read_to_string(path) {
        Ok(contents) => match parse_switch(&contents, switch.key()) {
            Some(on) => on,
            None if has_root_key(&contents, switch.key()) => switch.when_unclear(),
            None => true,
        },
        Err(error) if error.kind() == ErrorKind::NotFound => true,
        Err(_) => switch.when_unclear(),
    }
}

/// `local_idle_unload`: how long an idle Local worker keeps its model loaded.
const LOCAL_IDLE_UNLOAD_KEY: &str = "local_idle_unload";
/// Never (Raja, 2026-11-19): a whisper.cpp model takes about 13 s to reload,
/// which a Recording after an unload waits for. A loaded model holds about
/// 1 GB (small.en: 663 MiB VRAM + ~340 MiB RAM), so unloading is an opt-in.
pub const DEFAULT_LOCAL_IDLE_UNLOAD: Option<Duration> = None;
/// Shorter would reload on nearly every Recording.
pub const MIN_LOCAL_IDLE_UNLOAD: Duration = Duration::from_secs(30);
pub const MAX_LOCAL_IDLE_UNLOAD: Duration = Duration::from_secs(86_400);

/// How long an idle Local worker stays loaded before it is unloaded to free
/// RAM/VRAM; `None` keeps it loaded. Missing, unreadable or out-of-range
/// values keep the default.
pub fn local_idle_unload() -> Option<Duration> {
    local_idle_unload_at(&config_path())
}

/// Persists the Local idle unload (`None` = never), keeping every other line.
pub fn set_local_idle_unload(after: Option<Duration>) -> Result<PathBuf, String> {
    set_local_idle_unload_at(&config_path(), after)
}

/// How the CLI and the TUI name an idle-unload setting: `never`,
/// `after 5 min` for whole minutes, otherwise `after 90 s`.
#[must_use]
pub fn local_idle_unload_label(after: Option<Duration>) -> String {
    match after.map(|after| after.as_secs()) {
        None => "never".to_owned(),
        Some(3600) => "after 1 hour".to_owned(),
        Some(secs) if secs % 3600 == 0 => format!("after {} hours", secs / 3600),
        Some(secs) if secs % 60 == 0 => format!("after {} min", secs / 60),
        Some(secs) => format!("after {secs} s"),
    }
}

/// User input: `off`/`never`, or whole seconds from 30 to 86400.
pub fn parse_local_idle_unload(input: &str) -> Result<Option<Duration>, String> {
    idle_unload_value(input).ok_or_else(|| {
        format!(
            "expected off, never, or whole seconds from {} to {}",
            MIN_LOCAL_IDLE_UNLOAD.as_secs(),
            MAX_LOCAL_IDLE_UNLOAD.as_secs()
        )
    })
}

fn idle_unload_value(value: &str) -> Option<Option<Duration>> {
    let value = value.trim().to_ascii_lowercase();
    if matches!(value.as_str(), "off" | "never" | "false") {
        return Some(None);
    }
    let secs = Duration::from_secs(value.parse::<u64>().ok()?);
    (MIN_LOCAL_IDLE_UNLOAD..=MAX_LOCAL_IDLE_UNLOAD)
        .contains(&secs)
        .then_some(Some(secs))
}

pub(crate) fn local_idle_unload_at(path: &Path) -> Option<Duration> {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return DEFAULT_LOCAL_IDLE_UNLOAD;
    };
    contents
        .lines()
        .map(|line| strip_comment(line).trim())
        .take_while(|line| !line.starts_with('['))
        .find_map(|line| {
            let (name, value) = line.split_once('=')?;
            names_key(name, LOCAL_IDLE_UNLOAD_KEY).then_some(value)
        })
        .and_then(|value| idle_unload_value(value.trim().trim_matches(|c| c == '"' || c == '\'')))
        .unwrap_or(DEFAULT_LOCAL_IDLE_UNLOAD)
}

pub(crate) fn set_local_idle_unload_at(
    path: &Path,
    after: Option<Duration>,
) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("config path has no parent: {}", path.display()))?;
    let _lock = ConfigLock::acquire(path)?;
    let existing = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(format!(
                "cannot read existing config {} before writing: {error}",
                path.display()
            ));
        }
    };
    let value = after.map_or_else(|| "\"off\"".to_owned(), |after| after.as_secs().to_string());
    write_atomic(
        path,
        parent,
        &merge_root_value(&existing, LOCAL_IDLE_UNLOAD_KEY, &value),
    )?;
    Ok(path.to_path_buf())
}

/// `local_device`: where the whisper.cpp Local model runs.
const LOCAL_DEVICE_KEY: &str = "local_device";

/// Where the whisper.cpp Local model runs. Neither GPU choice falls back to
/// the CPU silently: CPU decoding is several times slower, so it is only
/// ever the user's explicit choice.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LocalDevice {
    /// The best GPU (discrete first), or a clear error naming `cpu`.
    #[default]
    Auto,
    /// A GPU, or an error.
    Gpu,
    /// The CPU.
    Cpu,
}

impl LocalDevice {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Gpu, Self::Cpu];

    /// The config value and CLI word.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Gpu => "gpu",
            Self::Cpu => "cpu",
        }
    }

    /// The worker manifest's device: `auto` and `gpu` both ask for a GPU.
    #[must_use]
    pub fn manifest_device(self) -> &'static str {
        match self {
            Self::Auto | Self::Gpu => "gpu",
            Self::Cpu => "cpu",
        }
    }

    fn from_value(value: &str) -> Option<Self> {
        let value = value.trim().to_ascii_lowercase();
        Self::ALL
            .into_iter()
            .find(|device| device.as_str() == value)
    }
}

/// The Local device setting. Missing, unreadable or unknown values keep
/// `auto`.
pub fn local_device() -> LocalDevice {
    local_device_at(&config_path())
}

/// Persists the Local device, keeping every other line.
pub fn set_local_device(device: LocalDevice) -> Result<PathBuf, String> {
    set_local_device_at(&config_path(), device)
}

/// User input: `auto`, `gpu` or `cpu`.
pub fn parse_local_device(input: &str) -> Result<LocalDevice, String> {
    LocalDevice::from_value(input).ok_or_else(|| "expected auto, gpu or cpu".to_owned())
}

/// A `local_device` value the config sets but Voisu does not know, which
/// therefore runs as `auto` (a GPU, never the CPU). Doctor and
/// `voisu local-device` warn about it.
pub fn unknown_local_device() -> Option<String> {
    unknown_local_device_at(&config_path())
}

pub(crate) fn local_device_at(path: &Path) -> LocalDevice {
    raw_local_device_at(path)
        .and_then(|value| LocalDevice::from_value(&value))
        .unwrap_or_default()
}

pub(crate) fn unknown_local_device_at(path: &Path) -> Option<String> {
    raw_local_device_at(path).filter(|value| LocalDevice::from_value(value).is_none())
}

fn raw_local_device_at(path: &Path) -> Option<String> {
    raw_root_string_at(path, LOCAL_DEVICE_KEY)
}

/// The root table's `key` as an unquoted string, if the config sets it.
fn raw_root_string_at(path: &Path, key: &str) -> Option<String> {
    let contents = std::fs::read_to_string(path).ok()?;
    contents
        .lines()
        .map(|line| strip_comment(line).trim())
        .take_while(|line| !line.starts_with('['))
        .find_map(|line| {
            let (name, value) = line.split_once('=')?;
            names_key(name, key).then_some(value)
        })
        .map(|value| {
            value
                .trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .to_owned()
        })
}

pub(crate) fn set_local_device_at(path: &Path, device: LocalDevice) -> Result<PathBuf, String> {
    set_root_string_at(path, LOCAL_DEVICE_KEY, device.as_str())
}

/// `local_model`: which Local model tier runs.
const LOCAL_MODEL_KEY: &str = "local_model";

/// Which Local model tier the user asked for, shared with Windows. `auto`
/// picks Accurate on a GPU and Fast on the CPU; see
/// [`crate::local_model::LocalTier::resolve`].
pub use voisu_core::local_tier::LocalModel;

/// The Local model setting. Missing, unreadable or unknown values keep
/// `auto`.
pub fn local_model() -> LocalModel {
    local_model_at(&config_path())
}

/// Persists the Local model tier, keeping every other line.
pub fn set_local_model(model: LocalModel) -> Result<PathBuf, String> {
    set_local_model_at(&config_path(), model)
}

/// User input: `auto`, `accurate` or `fast`.
pub fn parse_local_model(input: &str) -> Result<LocalModel, String> {
    LocalModel::from_value(input).ok_or_else(|| "expected auto, accurate or fast".to_owned())
}

/// A `local_model` value the config sets but Voisu does not know, which
/// therefore runs as `auto`. Doctor and `voisu local-model` warn about it.
pub fn unknown_local_model() -> Option<String> {
    unknown_local_model_at(&config_path())
}

pub(crate) fn local_model_at(path: &Path) -> LocalModel {
    raw_root_string_at(path, LOCAL_MODEL_KEY)
        .and_then(|value| LocalModel::from_value(&value))
        .unwrap_or_default()
}

pub(crate) fn unknown_local_model_at(path: &Path) -> Option<String> {
    raw_root_string_at(path, LOCAL_MODEL_KEY)
        .filter(|value| LocalModel::from_value(value).is_none())
}

pub(crate) fn set_local_model_at(path: &Path, model: LocalModel) -> Result<PathBuf, String> {
    set_root_string_at(path, LOCAL_MODEL_KEY, model.as_str())
}

/// `overlay_position`: where the Linux Overlay sits on screen.
const OVERLAY_POSITION_KEY: &str = "overlay_position";

/// Where the Linux Overlay pill sits: the pill's centre as fractions of the
/// output it shows on, `x` from the left edge and `y` from the top, each in
/// `0..=1`. It is stored in thousandths, so it round-trips through the config
/// exactly and compares exactly. The overlay clamps it so the whole pill stays
/// on the output (see [`crate::overlay::placement`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OverlayPosition {
    x: u16,
    y: u16,
}

/// Thousandths in one whole output.
const OVERLAY_POSITION_SCALE: u16 = 1000;

impl OverlayPosition {
    /// Bottom centre, a little higher than the old `bottom` preset: the pill's
    /// centre sits about 39 px above the bottom of a 1080 px output, clear of
    /// a desktop's bottom panel.
    pub const DEFAULT: Self = Self { x: 500, y: 964 };
    const TOP: Self = Self { x: 500, y: 26 };
    const BOTTOM: Self = Self { x: 500, y: 974 };

    /// The old preset words, kept so a config or a habit from before free
    /// placement still works. Each maps to where that preset put the 120x32
    /// pill on a 1920x1080 output: 12 px from the top or bottom, 24 px from a
    /// side.
    const PRESETS: [(&'static str, Self); 6] = [
        ("top", Self::TOP),
        ("bottom", Self::BOTTOM),
        ("top-left", Self { x: 44, y: 26 }),
        ("top-right", Self { x: 956, y: 26 }),
        ("bottom-left", Self { x: 44, y: 974 }),
        ("bottom-right", Self { x: 956, y: 974 }),
    ];

    /// A position from fractions of the output, rounded to thousandths. `None`
    /// unless both are finite and within `0..=1`.
    #[must_use]
    pub fn from_fractions(x: f64, y: f64) -> Option<Self> {
        let thousandths = |value: f64| {
            (value.is_finite() && (0.0..=1.0).contains(&value))
                .then(|| (value * f64::from(OVERLAY_POSITION_SCALE)).round() as u16)
        };
        Some(Self {
            x: thousandths(x)?,
            y: thousandths(y)?,
        })
    }

    /// The pill centre's distance from the left edge, as a fraction of the
    /// output's width.
    #[must_use]
    pub fn x(self) -> f64 {
        f64::from(self.x) / f64::from(OVERLAY_POSITION_SCALE)
    }

    /// The pill centre's distance from the top edge, as a fraction of the
    /// output's height.
    #[must_use]
    pub fn y(self) -> f64 {
        f64::from(self.y) / f64::from(OVERLAY_POSITION_SCALE)
    }

    /// Parses the persisted or typed value: `x,y` fractions such as
    /// `0.500,0.964`, or one of the old preset words. Strict: no spaces, no
    /// sign or exponent, at most three decimals, both within `0..=1`. Anything
    /// else is `None`; readers fall back to [`OverlayPosition::DEFAULT`].
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        if let Some((_, preset)) = Self::PRESETS.iter().find(|(word, _)| *word == value) {
            return Some(*preset);
        }
        let (x, y) = value.split_once(',')?;
        Some(Self {
            x: parse_thousandths(x)?,
            y: parse_thousandths(y)?,
        })
    }
}

impl Default for OverlayPosition {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// `x,y` with three decimals each: the config value and what the CLI prints.
impl std::fmt::Display for OverlayPosition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:.3},{:.3}", self.x(), self.y())
    }
}

/// `0`, `1`, or `0.` / `1.` followed by one to three digits, as thousandths.
/// Over one (`1.001`) is refused.
fn parse_thousandths(value: &str) -> Option<u16> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if value.ends_with('.')
        || fraction.len() > 3
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let whole: u16 = match whole {
        "0" => 0,
        "1" => 1,
        _ => return None,
    };
    let digits = format!("{fraction:0<3}");
    let thousandths = whole * OVERLAY_POSITION_SCALE + digits.parse::<u16>().ok()?;
    (thousandths <= OVERLAY_POSITION_SCALE).then_some(thousandths)
}

/// The Overlay position. Missing, unreadable or unrecognised values keep
/// [`OverlayPosition::DEFAULT`].
pub fn overlay_position() -> OverlayPosition {
    overlay_position_at(&config_path())
}

/// Persists the Overlay position, keeping every other line.
pub fn set_overlay_position(position: OverlayPosition) -> Result<PathBuf, String> {
    set_overlay_position_at(&config_path(), position)
}

/// Stricter than the other root keys: the value must be a TOML string, quoted
/// on both ends, spelling a position exactly (see [`OverlayPosition::parse`]).
/// Anything else (a bare value, an unterminated quote, odd casing or padding)
/// reads as the default, so a hand-edit never lands the pill somewhere
/// unintended.
pub(crate) fn overlay_position_at(path: &Path) -> OverlayPosition {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return OverlayPosition::default();
    };
    contents
        .lines()
        .map(|line| strip_comment(line).trim())
        .take_while(|line| !line.starts_with('['))
        .find_map(|line| {
            let (name, value) = line.split_once('=')?;
            names_key(name, OVERLAY_POSITION_KEY).then_some(value.trim())
        })
        .and_then(quoted_string)
        .and_then(OverlayPosition::parse)
        .unwrap_or_default()
}

/// The inside of a TOML basic (`"…"`) or literal (`'…'`) string, only when both
/// quotes are there.
fn quoted_string(value: &str) -> Option<&str> {
    let inner = value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| {
            value
                .strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
        })?;
    Some(inner)
}

pub(crate) fn set_overlay_position_at(
    path: &Path,
    position: OverlayPosition,
) -> Result<PathBuf, String> {
    set_root_string_at(path, OVERLAY_POSITION_KEY, &position.to_string())
}

/// Writes `key = "value"` into the root table, keeping every other line.
fn set_root_string_at(path: &Path, key: &str, value: &str) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("config path has no parent: {}", path.display()))?;
    let _lock = ConfigLock::acquire(path)?;
    let existing = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(format!(
                "cannot read existing config {} before writing: {error}",
                path.display()
            ));
        }
    };
    write_atomic(
        path,
        parent,
        &merge_root_value(&existing, key, &format!("\"{value}\"")),
    )?;
    Ok(path.to_path_buf())
}

/// Whether the root table sets `key` at all, whatever its value.
fn has_root_key(contents: &str, key: &str) -> bool {
    contents
        .lines()
        .map(|line| strip_comment(line).trim())
        .take_while(|line| !line.starts_with('['))
        .any(|line| {
            line.split_once('=')
                .is_some_and(|(name, _)| names_key(name, key))
        })
}

/// Whether a TOML key `name` is `key`, bare or quoted (`"key"`, `'key'`).
fn names_key(name: &str, key: &str) -> bool {
    let name = name.trim();
    let unquoted = ['"', '\'']
        .iter()
        .find_map(|quote| name.strip_prefix(*quote)?.strip_suffix(*quote));
    unquoted.unwrap_or(name) == key
}

pub(crate) fn set_switch_at(path: &Path, switch: Switch, on: bool) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("config path has no parent: {}", path.display()))?;
    let _lock = ConfigLock::acquire(path)?;
    let existing = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(format!(
                "cannot read existing config {} before writing: {error}",
                path.display()
            ));
        }
    };
    write_atomic(path, parent, &merge_switch(&existing, switch.key(), on))?;
    Ok(path.to_path_buf())
}

/// The root-scope `key`: `"on"`/`"off"` in either quote style, or a bare
/// `true`/`false`, in any letter case. `None` when missing or unrecognised.
fn parse_switch(contents: &str, key: &str) -> Option<bool> {
    for line in contents.lines() {
        let line = strip_comment(line).trim();
        if line.starts_with('[') {
            return None;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if !names_key(name, key) {
            continue;
        }
        let value = value
            .trim()
            .trim_matches(|c| c == '"' || c == '\'')
            .to_ascii_lowercase();
        return match value.as_str() {
            "on" | "true" => Some(true),
            "off" | "false" => Some(false),
            _ => None,
        };
    }
    None
}

/// `existing` with the root `key` replaced by one `key = "on|off"` line at the
/// end of the root table. Every other line is kept as it was.
fn merge_switch(existing: &str, key: &str, on: bool) -> String {
    merge_root_value(existing, key, if on { "\"on\"" } else { "\"off\"" })
}

/// `existing` with the root `key` replaced by one `key = value` line at the
/// end of the root table; `value` is already a TOML literal.
fn merge_root_value(existing: &str, key: &str, value: &str) -> String {
    merge_root_value_with_comment(existing, key, value, None)
}

/// [`merge_root_value`], with `comment` (and any earlier copy of it in the
/// root table) placed directly above the key.
fn merge_root_value_with_comment(
    existing: &str,
    key: &str,
    value: &str,
    comment: Option<&str>,
) -> String {
    let mut lines: Vec<&str> = Vec::new();
    let mut root_end = None;
    for line in existing.lines() {
        let trimmed = strip_comment(line).trim();
        if root_end.is_none() && trimmed.starts_with('[') {
            root_end = Some(lines.len());
        }
        let is_root_key = root_end.is_none()
            && (trimmed
                .split_once('=')
                .is_some_and(|(name, _)| names_key(name, key))
                || comment.is_some_and(|comment| line.trim() == comment));
        if !is_root_key {
            lines.push(line);
        }
    }
    let mut insert_at = root_end.unwrap_or(lines.len());
    while insert_at > 0 && lines[insert_at - 1].trim().is_empty() {
        insert_at -= 1;
    }
    let setting = format!("{key} = {value}");
    lines.insert(insert_at, &setting);
    if let Some(comment) = comment {
        lines.insert(insert_at, comment);
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// Resolves the effective setting from the env override and the persisted value.
/// Pure so the precedence rule is testable without touching the process
/// environment or the filesystem.
fn resolve(disable_env_present: bool, persisted: Option<bool>) -> bool {
    if disable_env_present {
        return false;
    }
    persisted.unwrap_or(DEFAULT_DEEPGRAM_ENABLED)
}

/// Resolves a persisted Delivery mode, defaulting to Paste when no recognised
/// root-scope value is present. A legacy `clipboard` keeps pasting only where
/// it used to: with a verified Hyprland paste shortcut.
fn resolve_delivery_mode(
    persisted: Option<StoredDelivery>,
    legacy_clipboard_pastes: impl FnOnce() -> bool,
) -> DeliveryMode {
    match persisted {
        None => DeliveryMode::default(),
        Some(StoredDelivery::Mode(mode)) => mode,
        Some(StoredDelivery::LegacyPaste) => DeliveryMode::Paste,
        Some(StoredDelivery::LegacyClipboard) if legacy_clipboard_pastes() => DeliveryMode::Paste,
        Some(StoredDelivery::LegacyClipboard) => DeliveryMode::Copy,
    }
}

/// Pure Writing Mode resolution. Missing → Smart; fail-closed → Literal;
/// known value → that mode. No environment override participates.
fn resolve_writing_mode(loaded: WritingModeLoad) -> WritingMode {
    match loaded {
        WritingModeLoad::Missing => DEFAULT_WRITING_MODE,
        WritingModeLoad::FailClosed => WritingMode::Literal,
        WritingModeLoad::Known(mode) => mode,
    }
}

/// Pure Rendering Policy resolution. Missing → Adaptive; fail-closed →
/// Natural; known value → that policy. No environment override participates.
fn resolve_rendering_policy(loaded: RenderingPolicyLoad) -> RenderingPolicy {
    match loaded {
        RenderingPolicyLoad::Missing => DEFAULT_RENDERING_POLICY,
        RenderingPolicyLoad::FailClosed => RenderingPolicy::Natural,
        RenderingPolicyLoad::Known(policy) => policy,
    }
}

/// The `voisu` config directory: `$XDG_CONFIG_HOME/voisu`, falling back to
/// `~/.config/voisu`. Shared by the config file and the credential fallback
/// file so both honour the same XDG resolution.
pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("voisu")
}

/// The resolved config path: `$XDG_CONFIG_HOME/voisu/config.toml`, falling back
/// to `~/.config/voisu/config.toml`. Mirrors the user dictionary resolution.
pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

/// Exclusive interprocess lock covering every config setter's read/validate/
/// change/write. Held on a stable sibling `config.toml.lock`.
pub(crate) struct ConfigLock {
    _file: File,
}

impl ConfigLock {
    pub(crate) fn acquire(config_path: &Path) -> Result<Self, String> {
        let (file, lock_path) = open_config_lock(config_path)?;
        // SAFETY: a valid owned fd is passed to flock; return value is checked.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!(
                "cannot lock config {}: {}",
                lock_path.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self { _file: file })
    }

    /// Exclusive lock with a deadline so admission cannot stall forever on flock.
    pub(crate) fn acquire_bounded(config_path: &Path, deadline: Duration) -> Result<Self, String> {
        let (file, lock_path) = open_config_lock(config_path)?;
        let started = Instant::now();
        loop {
            // SAFETY: a valid owned fd is passed to flock; return value is checked.
            let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if locked == 0 {
                return Ok(Self { _file: file });
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != ErrorKind::WouldBlock && error.raw_os_error() != Some(libc::EAGAIN) {
                return Err(format!(
                    "cannot lock config {}: {error}",
                    lock_path.display()
                ));
            }
            let remaining = deadline
                .checked_sub(started.elapsed())
                .filter(|remaining| !remaining.is_zero())
                .ok_or_else(|| {
                    format!(
                        "cannot lock config {}: deadline elapsed",
                        lock_path.display()
                    )
                })?;
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    }
}

fn open_config_lock(config_path: &Path) -> Result<(File, PathBuf), String> {
    let parent = config_path
        .parent()
        .ok_or_else(|| format!("config path has no parent: {}", config_path.display()))?;
    std::fs::create_dir_all(parent).map_err(|error| {
        format!(
            "cannot create config directory {}: {error}",
            parent.display()
        )
    })?;
    let lock_path = config_lock_path(config_path);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|error| format!("cannot open config lock {}: {error}", lock_path.display()))?;
    Ok((file, lock_path))
}

impl Drop for ConfigLock {
    fn drop(&mut self) {
        // SAFETY: the fd is still open and owned until this struct drops.
        unsafe {
            libc::flock(self._file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn config_lock_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(std::ffi::OsString::from)
        .unwrap_or_else(|| std::ffi::OsString::from("config.toml"));
    name.push(".lock");
    path.with_file_name(name)
}

/// Reads the persisted Deepgram setting. A missing file yields `None` (the
/// caller applies the default); a genuine read failure surfaces a local
/// diagnostic and also yields `None` rather than masquerading as a set value.
fn read_setting(path: &Path) -> Option<bool> {
    match std::fs::read_to_string(path) {
        Ok(contents) => parse_deepgram_enabled(&contents),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => {
            eprintln!(
                "voisu: ignoring unreadable config at {}: {error}",
                path.display()
            );
            None
        }
    }
}

/// Reads the persisted Delivery mode, applying the same failure handling as
/// the Deepgram switch.
fn read_delivery_mode(path: &Path) -> Option<StoredDelivery> {
    match std::fs::read_to_string(path) {
        Ok(contents) => parse_delivery_mode(&contents),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => {
            eprintln!(
                "voisu: ignoring unreadable config at {}: {error}",
                path.display()
            );
            None
        }
    }
}

/// Reads the persisted Writing Mode. A missing file is [`WritingModeLoad::Missing`]
/// (Smart default). A genuine read failure emits a bounded diagnostic and
/// returns [`WritingModeLoad::FailClosed`] (Literal).
fn read_writing_mode(path: &Path) -> WritingModeLoad {
    match std::fs::read_to_string(path) {
        Ok(contents) => parse_writing_mode(&contents),
        Err(error) if error.kind() == ErrorKind::NotFound => WritingModeLoad::Missing,
        Err(error) => {
            eprintln!(
                "voisu: ignoring unreadable config at {}: {error}",
                path.display()
            );
            WritingModeLoad::FailClosed
        }
    }
}

/// Reads the persisted Rendering Policy. A missing file is
/// [`RenderingPolicyLoad::Missing`] (Adaptive default). A genuine read failure
/// emits a bounded diagnostic and returns [`RenderingPolicyLoad::FailClosed`]
/// (Natural).
fn read_rendering_policy(path: &Path) -> RenderingPolicyLoad {
    match std::fs::read_to_string(path) {
        Ok(contents) => parse_rendering_policy(&contents),
        Err(error) if error.kind() == ErrorKind::NotFound => RenderingPolicyLoad::Missing,
        Err(error) => {
            eprintln!(
                "voisu: ignoring unreadable config at {}: {error}",
                path.display()
            );
            RenderingPolicyLoad::FailClosed
        }
    }
}

/// Parses the root-scope `deepgram_enabled` boolean from a minimal TOML
/// document. Comments (`#`), blank lines, surrounding whitespace, and unrelated
/// keys are ignored. Only the root table is honored: once a `[table]` (or
/// `[[array]]`) header is seen the key belongs to that table, never the root
/// toggle, so `[other]\ndeepgram_enabled = false` is ignored and the root
/// setting still decides (falling back to the default when absent). A
/// missing key or an unrecognised value yields `None` so the caller falls back
/// to the default instead of failing on a hand-edited file.
fn parse_deepgram_enabled(contents: &str) -> Option<bool> {
    for line in contents.lines() {
        let line = strip_comment(line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            // A table header: root-scope keys are done, so the toggle is either
            // already returned above or absent from the root.
            return None;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != DEEPGRAM_ENABLED_KEY {
            continue;
        }
        return match value.trim() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        };
    }
    None
}

/// Parses the root-scope `delivery_mode` string from the minimal TOML document.
/// Its tolerance and table scoping deliberately mirror [`parse_deepgram_enabled`].
fn parse_delivery_mode(contents: &str) -> Option<StoredDelivery> {
    for line in contents.lines() {
        let line = strip_comment(line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            return None;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != DELIVERY_MODE_KEY {
            continue;
        }
        // Both TOML string forms are accepted so a hand-edited single-quoted
        // literal string is honored rather than silently defaulting.
        return match value.trim() {
            "\"paste\"" | "'paste'" => Some(DeliveryMode::Paste.into()),
            "\"copy\"" | "'copy'" => Some(DeliveryMode::Copy.into()),
            // Earlier releases: `type` and `guarded` both pasted.
            "\"type\"" | "'type'" | "\"guarded\"" | "'guarded'" => {
                Some(StoredDelivery::LegacyPaste)
            }
            "\"clipboard\"" | "'clipboard'" => Some(StoredDelivery::LegacyClipboard),
            _ => None,
        };
    }
    None
}

/// Parses the root-scope `writing_mode` string. Missing key →
/// [`WritingModeLoad::Missing`]; present but unrecognised →
/// [`WritingModeLoad::FailClosed`]; `smart`/`literal` → Known. Tolerance and
/// table scoping mirror [`parse_delivery_mode`].
fn parse_writing_mode(contents: &str) -> WritingModeLoad {
    for line in contents.lines() {
        let line = strip_comment(line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            // A table header ends root scope; the key is absent from the root.
            return WritingModeLoad::Missing;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != WRITING_MODE_KEY {
            continue;
        }
        // Both TOML string forms are accepted so a hand-edited single-quoted
        // literal string is honored rather than fail-closing to Literal.
        return match value.trim() {
            "\"clean\"" | "'clean'" | "\"smart\"" | "'smart'" => {
                WritingModeLoad::Known(WritingMode::Smart)
            }
            "\"exact\"" | "'exact'" | "\"literal\"" | "'literal'" => {
                WritingModeLoad::Known(WritingMode::Literal)
            }
            _ => WritingModeLoad::FailClosed,
        };
    }
    WritingModeLoad::Missing
}

/// Parses the root-scope `rendering_policy` string. Missing key →
/// [`RenderingPolicyLoad::Missing`]; present but unrecognised →
/// [`RenderingPolicyLoad::FailClosed`] plus a bounded, value-free diagnostic;
/// `plain`/`auto`/`sections` (or the earlier `natural`/`adaptive`/`structured`)
/// → Known. Tolerance and table scoping
/// mirror [`parse_writing_mode`].
fn parse_rendering_policy(contents: &str) -> RenderingPolicyLoad {
    for line in contents.lines() {
        let line = strip_comment(line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            return RenderingPolicyLoad::Missing;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != RENDERING_POLICY_KEY {
            continue;
        }
        // Both TOML string forms are accepted so a hand-edited single-quoted
        // literal string is honored rather than fail-closing to Natural.
        let value = value.trim();
        let unquoted = value
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .or_else(|| {
                value
                    .strip_prefix('\'')
                    .and_then(|rest| rest.strip_suffix('\''))
            });
        // Current layout words, or the internal names earlier releases stored.
        return match unquoted
            .and_then(|word| parse_layout(word).or_else(|| RenderingPolicy::parse(word)))
        {
            Some(policy) => RenderingPolicyLoad::Known(policy),
            // Spec §12 / DAG T0: unknown or corrupt present value fails closed
            // to Natural with one bounded diagnostic (no raw config dump).
            _ => {
                eprintln!("voisu: unrecognized rendering_policy in config; using the plain layout");
                RenderingPolicyLoad::FailClosed
            }
        };
    }
    RenderingPolicyLoad::Missing
}

/// Reads the persisted Tone. `None` (Formal) when the file is missing, has no
/// root `tone` key, cannot be read, or holds an unrecognised value.
fn read_tone(path: &Path) -> Option<Tone> {
    match std::fs::read_to_string(path) {
        Ok(contents) => parse_tone(&contents),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => {
            eprintln!(
                "voisu: ignoring unreadable config at {}: {error}",
                path.display()
            );
            None
        }
    }
}

/// Parses the root-scope `tone` string. Tolerance and table scoping mirror
/// [`parse_rendering_policy`]; an unrecognised value fails closed to Formal
/// with a bounded, value-free diagnostic.
fn parse_tone(contents: &str) -> Option<Tone> {
    for line in contents.lines() {
        let line = strip_comment(line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            return None;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != TONE_KEY {
            continue;
        }
        let value = value.trim();
        let tone = value
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .or_else(|| {
                value
                    .strip_prefix('\'')
                    .and_then(|rest| rest.strip_suffix('\''))
            })
            .and_then(Tone::parse);
        if tone.is_none() {
            eprintln!("voisu: unrecognized tone in config; using formal");
        }
        return tone;
    }
    None
}

/// Returns `line` with any comment removed. Supported values are simple
/// booleans or fixed quoted strings, so a `#` anywhere begins a comment.
fn strip_comment(line: &str) -> &str {
    line.split('#').next().unwrap_or(line)
}

/// The managed comment lines emitted above the root settings. Stripped when
/// merging so a rewrite never accumulates duplicate headers.
const MANAGED_LINES: [&str; 3] = [
    "# Voisu daemon configuration.",
    "# ASR mode is re-read at Start/Replay; other keys may be snapshotted at daemon start.",
    "# Managed by the `voisu deepgram`, `voisu delivery`, `voisu writing`, `voisu layout`, `voisu tone`, and `voisu engine` commands.",
];

/// Managed header lines emitted by earlier releases. Stripped alongside
/// [`MANAGED_LINES`] so upgrading an existing config never strands stale
/// headers above the rewritten block.
const LEGACY_MANAGED_LINES: [&str; 11] = [
    "# Whether the Deepgram Provider participates in a Recording.",
    "# Managed by `voisu deepgram on|off`; read once at daemon start.",
    // Pre-Writing-Mode managed body lines (delivery-only era).
    "# Recording Provider and Delivery settings; read once at daemon start.",
    "# Managed by the `voisu deepgram` and `voisu delivery` commands.",
    // Pre-Rendering-Policy managed body lines (writing-mode era).
    "# Recording Provider, Delivery, and Writing Mode settings; read once at daemon start.",
    "# Managed by the `voisu deepgram`, `voisu delivery`, and `voisu writing` commands.",
    // Pre-ASR-mode managed body lines (rendering-policy era).
    "# Recording Provider, Delivery, Writing Mode, and Rendering Policy settings; read once at daemon start.",
    "# Managed by the `voisu deepgram`, `voisu delivery`, `voisu writing`, and `voisu rendering` commands.",
    "# Recording Provider, Delivery, Writing Mode, Rendering Policy, and ASR mode settings; read once at daemon start.",
    // Pre-plain-words managed body line (`rendering` / `mode` command era).
    "# Managed by the `voisu deepgram`, `voisu delivery`, `voisu writing`, `voisu rendering`, and `voisu mode` commands.",
    // Pre-Tone managed body line.
    "# Managed by the `voisu deepgram`, `voisu delivery`, `voisu writing`, `voisu layout`, and `voisu engine` commands.",
];

/// Persists the toggle, creating the parent `voisu` directory if needed and
/// preserving any unrelated content already in the file. The write is atomic: a
/// same-directory temp file is fully written then renamed into place, so an
/// interrupted write never leaves a partially written config.
fn write_setting(path: &Path, enabled: bool) -> Result<(), String> {
    write_config(path, Some(enabled), None, None, None, None, None)
}

/// Persists the Delivery mode without discarding the other managed root keys.
fn write_delivery_mode(path: &Path, mode: DeliveryMode) -> Result<(), String> {
    write_config(path, None, Some(mode), None, None, None, None)
}

/// Persists the Writing Mode without discarding the other managed root keys.
fn write_writing_mode(path: &Path, mode: WritingMode) -> Result<(), String> {
    write_config(path, None, None, Some(mode), None, None, None)
}

/// Persists the Rendering Policy without discarding the other managed root keys.
fn write_rendering_policy(path: &Path, policy: RenderingPolicy) -> Result<(), String> {
    write_config(path, None, None, None, Some(policy), None, None)
}

/// Persists the Tone without discarding the other managed root keys.
fn write_tone(path: &Path, tone: Tone) -> Result<(), String> {
    write_config(path, None, None, None, None, None, Some(tone))
}

/// Persists ASR mode. Caller must already hold [`ConfigLock`].
pub(crate) fn write_asr_mode_unlocked(path: &Path, mode: AsrMode) -> Result<(), String> {
    write_config(path, None, None, None, None, Some(mode), None)
}

/// Rewrites managed root settings while preserving every other line. Only the
/// settings supplied by the caller are replaced; the other managed keys remain
/// in the preserved body, so the public setters never discard one another.
fn write_config(
    path: &Path,
    deepgram_enabled: Option<bool>,
    delivery_mode: Option<DeliveryMode>,
    writing_mode: Option<WritingMode>,
    rendering_policy: Option<RenderingPolicy>,
    asr_mode: Option<AsrMode>,
    tone: Option<Tone>,
) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("config path has no parent: {}", path.display()))?;
    std::fs::create_dir_all(parent).map_err(|error| {
        format!(
            "cannot create config directory {}: {error}",
            parent.display()
        )
    })?;
    // Only a genuinely absent file starts from empty. A permission error or
    // invalid UTF-8 must abort the write untouched — treating it as empty would
    // let the atomic replace destroy content the merge promised to preserve.
    let existing = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(format!(
                "cannot read existing config {} before writing: {error}",
                path.display()
            ));
        }
    };
    write_atomic(
        path,
        parent,
        &merge_content(
            &existing,
            deepgram_enabled,
            delivery_mode,
            writing_mode,
            rendering_policy,
            asr_mode,
            tone,
        ),
    )
}

/// Writes `contents` to `path` atomically via a same-directory temp file and a
/// rename, so a reader never observes a torn file and a crash mid-write leaves
/// the previous config intact.
fn write_atomic(path: &Path, parent: &Path, contents: &str) -> Result<(), String> {
    let mut file = tempfile::Builder::new()
        .prefix(".config.toml.")
        .tempfile_in(parent)
        .map_err(|error| format!("cannot stage config write in {}: {error}", parent.display()))?;
    file.write_all(contents.as_bytes())
        .and_then(|()| file.as_file().sync_all())
        .map_err(|error| format!("cannot write config {}: {error}", path.display()))?;
    file.persist(path)
        .map_err(|error| format!("cannot persist config {}: {}", path.display(), error.error))?;
    // Rename made the new file visible. Sync the directory entry before ack;
    // a failure here is indeterminate, not proof the old file is intact.
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| {
            format!(
                "indeterminate: config replaced at {} but file sync failed: {error}",
                path.display()
            )
        })?;
    File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(|error| {
            format!(
                "indeterminate: config replaced at {} but directory sync failed: {error}",
                path.display()
            )
        })?;
    Ok(())
}

/// Produces the new file body: the managed root setting, followed by every
/// unrelated line preserved verbatim. The root keys being replaced and managed
/// header comments are dropped so the result never duplicates them; the other
/// root keys and keys under a `[table]` are preserved untouched.
fn merge_content(
    existing: &str,
    deepgram_enabled: Option<bool>,
    delivery_mode: Option<DeliveryMode>,
    writing_mode: Option<WritingMode>,
    rendering_policy: Option<RenderingPolicy>,
    asr_mode: Option<AsrMode>,
    tone: Option<Tone>,
) -> String {
    let mut in_root = true;
    let mut preserved: Vec<&str> = Vec::new();
    for line in existing.lines() {
        let trimmed = strip_comment(line).trim();
        if trimmed.starts_with('[') {
            in_root = false;
        }
        let is_managed_comment =
            MANAGED_LINES.contains(&line.trim()) || LEGACY_MANAGED_LINES.contains(&line.trim());
        let is_root_deepgram_enabled = deepgram_enabled.is_some()
            && in_root
            && trimmed
                .split_once('=')
                .is_some_and(|(key, _)| key.trim() == DEEPGRAM_ENABLED_KEY);
        let is_root_delivery_mode = delivery_mode.is_some()
            && in_root
            && trimmed
                .split_once('=')
                .is_some_and(|(key, _)| key.trim() == DELIVERY_MODE_KEY);
        let is_root_writing_mode = writing_mode.is_some()
            && in_root
            && trimmed
                .split_once('=')
                .is_some_and(|(key, _)| key.trim() == WRITING_MODE_KEY);
        let is_root_rendering_policy = rendering_policy.is_some()
            && in_root
            && trimmed
                .split_once('=')
                .is_some_and(|(key, _)| key.trim() == RENDERING_POLICY_KEY);
        let is_root_asr_mode = asr_mode.is_some()
            && in_root
            && trimmed
                .split_once('=')
                .is_some_and(|(key, _)| is_asr_mode_key(key.trim()));
        let is_root_tone = tone.is_some()
            && in_root
            && trimmed
                .split_once('=')
                .is_some_and(|(key, _)| key.trim() == TONE_KEY);
        if is_managed_comment
            || is_root_tone
            || is_root_deepgram_enabled
            || is_root_delivery_mode
            || is_root_writing_mode
            || is_root_rendering_policy
            || is_root_asr_mode
        {
            continue;
        }
        preserved.push(line);
    }
    let mut out = render(
        deepgram_enabled,
        delivery_mode,
        writing_mode,
        rendering_policy,
        asr_mode,
        tone,
    );
    let body = preserved.join("\n");
    let body = body.trim_matches('\n');
    if !body.is_empty() {
        out.push('\n');
        out.push_str(body);
        out.push('\n');
    }
    out
}

/// Renders the managed block: the header comments and the supplied root keys.
fn render(
    deepgram_enabled: Option<bool>,
    delivery_mode: Option<DeliveryMode>,
    writing_mode: Option<WritingMode>,
    rendering_policy: Option<RenderingPolicy>,
    asr_mode: Option<AsrMode>,
    tone: Option<Tone>,
) -> String {
    let mut out = String::new();
    for line in MANAGED_LINES {
        out.push_str(line);
        out.push('\n');
    }
    if let Some(enabled) = deepgram_enabled {
        out.push_str(&format!("{DEEPGRAM_ENABLED_KEY} = {enabled}\n"));
    }
    if let Some(mode) = delivery_mode {
        out.push_str(&format!("{DELIVERY_MODE_KEY} = \"{}\"\n", mode.as_str()));
    }
    if let Some(mode) = writing_mode {
        out.push_str(&format!("{WRITING_MODE_KEY} = \"{}\"\n", mode.as_str()));
    }
    if let Some(policy) = rendering_policy {
        out.push_str(&format!(
            "{RENDERING_POLICY_KEY} = \"{}\"\n",
            layout_name(policy)
        ));
    }
    if let Some(mode) = asr_mode {
        out.push_str(&format!("{ASR_MODE_KEY} = \"{}\"\n", mode.as_str()));
    }
    if let Some(tone) = tone {
        out.push_str(&format!("{TONE_KEY} = \"{}\"\n", tone.as_str()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_on_when_nothing_is_persisted() {
        assert!(resolve(false, None));
    }

    // ─── Slice B6: the transcription language surface ────────────────────────

    #[test]
    fn an_unset_transcription_language_is_exactly_the_historic_default() {
        let (language, diagnostic) = resolve_transcription_language(None);
        assert_eq!(
            language,
            crate::system::DEFAULT_TRANSCRIPTION_LANGUAGE,
            "unset must keep today's behavior"
        );
        assert!(
            diagnostic.is_none(),
            "the unset default is silent: {diagnostic:?}"
        );
    }

    #[test]
    fn a_valid_transcription_language_is_forwarded_to_both_providers() {
        // The same resolved value feeds the Groq language request field and the
        // Deepgram streaming query param, so one validated code is what both
        // requests carry.
        for (raw, expected) in [
            ("en", "en"),
            ("de", "de"),
            ("en-US", "en-us"),
            ("es-419", "es-419"),
            ("zh-Hans-CN", "zh-hans-cn"),
            ("multi", "multi"),
            ("  pt-BR  ", "pt-br"),
        ] {
            let (language, diagnostic) = resolve_transcription_language(Some(raw));
            assert_eq!(language, expected, "raw {raw:?} must resolve to {expected}");
            assert!(
                diagnostic.is_none(),
                "valid {raw:?} is silent: {diagnostic:?}"
            );
        }
    }

    #[test]
    fn a_transcription_language_is_case_normalized_before_use() {
        for raw in ["EN", "En-Us", "MULTI", "ES-419"] {
            let (language, diagnostic) = resolve_transcription_language(Some(raw));
            assert_eq!(language, raw.to_ascii_lowercase(), "raw {raw:?}");
            assert!(diagnostic.is_none(), "case folding is not an error");
        }
    }

    #[test]
    fn an_invalid_transcription_language_falls_back_to_the_default_with_a_diagnostic() {
        for raw in [
            "",
            "   ",
            "e",                                             // too short to be a primary subtag
            "multi language", // a space is not a language tag character
            "en_US",          // BCP-47 uses hyphens
            "en--US",         // empty subtag
            "-en",            // leading hyphen
            "en-",            // trailing hyphen
            "en.US",          // wrong separator
            "1234",           // the primary subtag must be alphabetic
            "ün-code",        // ASCII only
            "x".repeat(MAX_LANGUAGE_TAG_BYTES + 1).as_str(), // length-capped
        ] {
            let (language, diagnostic) = resolve_transcription_language(Some(raw));
            assert_eq!(
                language,
                crate::system::DEFAULT_TRANSCRIPTION_LANGUAGE,
                "invalid {raw:?} must fall back to the default"
            );
            let diagnostic =
                diagnostic.unwrap_or_else(|| panic!("invalid {raw:?} needs a diagnostic"));
            assert!(
                diagnostic.contains(TRANSCRIPTION_LANGUAGE_ENV),
                "the diagnostic must name the variable: {diagnostic}"
            );
        }
    }

    #[test]
    fn the_language_cap_leaves_common_tags_usable() {
        // Every documented provider form fits the cap; only longer junk is
        // refused. A tag exactly at the cap validates; one byte more does not.
        assert!(language_tag_is_allowed("yue-hant-hk"));
        assert!(language_tag_is_allowed("zh-hans-cn"));
        assert!(language_tag_is_allowed("abcdefgh-1234567"));
        assert!(!language_tag_is_allowed("abcdefgh-12345678"));
    }

    #[test]
    fn a_persisted_value_is_honoured_in_both_directions() {
        assert!(resolve(false, Some(true)));
        assert!(!resolve(false, Some(false)));
    }

    #[test]
    fn the_disable_env_override_wins_over_an_enabled_file() {
        assert!(!resolve(true, Some(true)));
        assert!(!resolve(true, None));
    }

    #[test]
    fn a_missing_config_file_reads_as_none() {
        assert_eq!(
            read_setting(Path::new("/nonexistent/voisu/config.toml")),
            None
        );
    }

    #[test]
    fn writing_then_reading_round_trips_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");
        write_setting(&path, true).unwrap();
        // A second daemon start re-reads the same file (a "restart").
        assert_eq!(read_setting(&path), Some(true));
        write_setting(&path, false).unwrap();
        assert_eq!(read_setting(&path), Some(false));
    }

    #[test]
    fn setting_each_root_key_preserves_the_other_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");

        write_setting(&path, false).unwrap();
        write_delivery_mode(&path, DeliveryMode::Copy).unwrap();

        assert_eq!(read_setting(&path), Some(false));
        assert_eq!(read_delivery_mode(&path), Some(DeliveryMode::Copy.into()));
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            contents.matches(DEEPGRAM_ENABLED_KEY).count(),
            1,
            "{contents}"
        );
        assert_eq!(contents.matches(DELIVERY_MODE_KEY).count(), 1, "{contents}");
    }

    #[test]
    fn setting_any_of_the_three_root_keys_preserves_the_other_two() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");

        write_setting(&path, false).unwrap();
        write_delivery_mode(&path, DeliveryMode::Copy).unwrap();
        write_writing_mode(&path, WritingMode::Literal).unwrap();

        // Rewrite each key once more; the other two must survive every write.
        write_setting(&path, true).unwrap();
        assert_eq!(read_setting(&path), Some(true));
        assert_eq!(read_delivery_mode(&path), Some(DeliveryMode::Copy.into()));
        assert_eq!(
            read_writing_mode(&path),
            WritingModeLoad::Known(WritingMode::Literal)
        );

        write_delivery_mode(&path, DeliveryMode::Paste).unwrap();
        assert_eq!(read_setting(&path), Some(true));
        assert_eq!(read_delivery_mode(&path), Some(DeliveryMode::Paste.into()));
        assert_eq!(
            read_writing_mode(&path),
            WritingModeLoad::Known(WritingMode::Literal)
        );

        write_writing_mode(&path, WritingMode::Smart).unwrap();
        assert_eq!(read_setting(&path), Some(true));
        assert_eq!(read_delivery_mode(&path), Some(DeliveryMode::Paste.into()));
        assert_eq!(
            read_writing_mode(&path),
            WritingModeLoad::Known(WritingMode::Smart)
        );

        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            contents.matches(DEEPGRAM_ENABLED_KEY).count(),
            1,
            "{contents}"
        );
        assert_eq!(contents.matches(DELIVERY_MODE_KEY).count(), 1, "{contents}");
        assert_eq!(contents.matches(WRITING_MODE_KEY).count(), 1, "{contents}");
    }

    #[test]
    fn writing_creates_the_missing_config_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");
        assert!(!path.parent().unwrap().exists());
        write_setting(&path, true).unwrap();
        assert!(path.exists());
    }

    #[test]
    fn parsing_tolerates_comments_whitespace_and_unrelated_keys() {
        let contents = "\
# a header comment

  deepgram_enabled = true   # inline comment
other_key = 5
";
        assert_eq!(parse_deepgram_enabled(contents), Some(true));
    }

    #[test]
    fn a_missing_key_parses_as_none() {
        assert_eq!(parse_deepgram_enabled("other_key = true\n"), None);
    }

    #[test]
    fn a_malformed_value_parses_as_none_so_the_default_applies() {
        assert_eq!(parse_deepgram_enabled("deepgram_enabled = maybe\n"), None);
    }

    #[test]
    fn delivery_modes_parse_and_unknown_or_missing_values_default_to_paste() {
        let resolve =
            |contents: &str| resolve_delivery_mode(parse_delivery_mode(contents), || false);
        assert_eq!(resolve("delivery_mode = \"paste\"\n"), DeliveryMode::Paste);
        assert_eq!(resolve("delivery_mode = \"copy\"\n"), DeliveryMode::Copy);
        assert_eq!(resolve("delivery_mode = \"future\"\n"), DeliveryMode::Paste);
        assert_eq!(parse_delivery_mode("other_key = true\n"), None);
        assert_eq!(resolve_delivery_mode(None, || false), DeliveryMode::Paste);
    }

    #[test]
    fn single_quoted_delivery_modes_are_honored() {
        assert_eq!(
            parse_delivery_mode("delivery_mode = 'copy'\n"),
            Some(DeliveryMode::Copy.into())
        );
        assert_eq!(
            parse_delivery_mode("delivery_mode = 'clipboard'\n"),
            Some(StoredDelivery::LegacyClipboard)
        );
    }

    #[test]
    fn earlier_release_delivery_values_load_as_paste_or_copy() {
        for old in ["type", "guarded"] {
            assert_eq!(
                parse_delivery_mode(&format!("delivery_mode = \"{old}\"\n")),
                Some(StoredDelivery::LegacyPaste),
                "{old} is not an explicit choice under the current names"
            );
        }
        for old in ["type", "guarded"] {
            let contents = format!("delivery_mode = \"{old}\"\n");
            assert_eq!(
                resolve_delivery_mode(parse_delivery_mode(&contents), || unreachable!()),
                DeliveryMode::Paste,
                "{old}"
            );
        }
        let clipboard = "delivery_mode = \"clipboard\"\n";
        // Hyprland with a verified paste shortcut kept pasting under `clipboard`.
        assert_eq!(
            resolve_delivery_mode(parse_delivery_mode(clipboard), || true),
            DeliveryMode::Paste
        );
        // Everywhere else `clipboard` only copied.
        assert_eq!(
            resolve_delivery_mode(parse_delivery_mode(clipboard), || false),
            DeliveryMode::Copy
        );
    }

    #[test]
    fn an_earlier_release_value_is_rewritten_only_on_the_next_delivery_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "delivery_mode = \"clipboard\"\n").unwrap();

        write_writing_mode(&path, WritingMode::Literal).unwrap();
        assert_eq!(
            read_delivery_mode(&path),
            Some(StoredDelivery::LegacyClipboard)
        );

        write_delivery_mode(&path, DeliveryMode::Copy).unwrap();
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("delivery_mode = \"copy\""), "{contents}");
        assert!(!contents.contains("clipboard"), "{contents}");
    }

    #[test]
    fn rewriting_a_config_from_an_earlier_release_drops_its_stale_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let legacy = "# Voisu daemon configuration.\n\
            # Whether the Deepgram Provider participates in a Recording.\n\
            # Managed by `voisu deepgram on|off`; read once at daemon start.\n\
            deepgram_enabled = false\n";
        std::fs::write(&path, legacy).unwrap();

        write_delivery_mode(&path, DeliveryMode::Copy).unwrap();

        let contents = std::fs::read_to_string(&path).unwrap();
        for line in LEGACY_MANAGED_LINES {
            assert!(!contents.contains(line), "{contents}");
        }
        assert_eq!(read_setting(&path), Some(false));
        assert_eq!(read_delivery_mode(&path), Some(DeliveryMode::Copy.into()));
    }

    #[test]
    fn a_rendered_file_round_trips_through_the_parser() {
        assert_eq!(
            parse_deepgram_enabled(&render(Some(true), None, None, None, None, None)),
            Some(true)
        );
        assert_eq!(
            parse_deepgram_enabled(&render(Some(false), None, None, None, None, None)),
            Some(false)
        );
        assert_eq!(
            parse_writing_mode(&render(
                None,
                None,
                Some(WritingMode::Literal),
                None,
                None,
                None
            )),
            WritingModeLoad::Known(WritingMode::Literal)
        );
        assert_eq!(
            parse_writing_mode(&render(
                None,
                None,
                Some(WritingMode::Smart),
                None,
                None,
                None
            )),
            WritingModeLoad::Known(WritingMode::Smart)
        );
        assert_eq!(
            parse_rendering_policy(&render(
                None,
                None,
                None,
                Some(RenderingPolicy::Structured),
                None,
                None,
            )),
            RenderingPolicyLoad::Known(RenderingPolicy::Structured)
        );
        assert_eq!(
            parse_rendering_policy(&render(
                None,
                None,
                None,
                Some(RenderingPolicy::Adaptive),
                None,
                None,
            )),
            RenderingPolicyLoad::Known(RenderingPolicy::Adaptive)
        );
    }

    #[test]
    fn writing_mode_defaults_to_smart_when_nothing_is_persisted() {
        assert_eq!(DEFAULT_WRITING_MODE, WritingMode::Smart);
        assert_eq!(WritingMode::default(), WritingMode::Smart);
        assert_eq!(
            resolve_writing_mode(WritingModeLoad::Missing),
            WritingMode::Smart
        );
        assert_eq!(
            resolve_writing_mode(parse_writing_mode("other_key = true\n")),
            WritingMode::Smart
        );
        assert_eq!(
            read_writing_mode(Path::new("/nonexistent/voisu/config.toml")),
            WritingModeLoad::Missing
        );
    }

    #[test]
    fn writing_modes_parse_and_invalid_values_fail_closed_to_literal() {
        assert_eq!(
            parse_writing_mode("writing_mode = \"smart\"\n"),
            WritingModeLoad::Known(WritingMode::Smart)
        );
        assert_eq!(
            parse_writing_mode("writing_mode = \"literal\"\n"),
            WritingModeLoad::Known(WritingMode::Literal)
        );
        // The words written since plain-words.
        assert_eq!(
            parse_writing_mode("writing_mode = \"clean\"\n"),
            WritingModeLoad::Known(WritingMode::Smart)
        );
        assert_eq!(
            parse_writing_mode("writing_mode = 'exact'\n"),
            WritingModeLoad::Known(WritingMode::Literal)
        );
        assert_eq!(
            resolve_writing_mode(parse_writing_mode("writing_mode = \"future\"\n")),
            WritingMode::Literal
        );
        assert_eq!(
            resolve_writing_mode(parse_writing_mode("writing_mode = maybe\n")),
            WritingMode::Literal
        );
        assert_eq!(
            resolve_writing_mode(WritingModeLoad::FailClosed),
            WritingMode::Literal
        );
        assert_eq!(
            resolve_writing_mode(WritingModeLoad::Known(WritingMode::Smart)),
            WritingMode::Smart
        );
        assert_eq!(
            resolve_writing_mode(WritingModeLoad::Known(WritingMode::Literal)),
            WritingMode::Literal
        );
    }

    #[test]
    fn single_quoted_writing_modes_are_honored() {
        assert_eq!(
            parse_writing_mode("writing_mode = 'smart'\n"),
            WritingModeLoad::Known(WritingMode::Smart)
        );
        assert_eq!(
            parse_writing_mode("writing_mode = 'literal'\n"),
            WritingModeLoad::Known(WritingMode::Literal)
        );
    }

    #[test]
    fn an_unreadable_config_fails_closed_to_literal_for_writing_mode() {
        // Invalid UTF-8 is not NotFound: the reader emits a diagnostic and
        // fail-closes to Literal rather than inventing the Smart default.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, [0xff, 0xfe, 0x00, 0x42]).unwrap();
        assert_eq!(read_writing_mode(&path), WritingModeLoad::FailClosed);
        assert_eq!(
            resolve_writing_mode(read_writing_mode(&path)),
            WritingMode::Literal
        );
    }

    #[test]
    fn writing_then_reading_writing_mode_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");
        write_writing_mode(&path, WritingMode::Literal).unwrap();
        assert_eq!(
            read_writing_mode(&path),
            WritingModeLoad::Known(WritingMode::Literal)
        );
        write_writing_mode(&path, WritingMode::Smart).unwrap();
        assert_eq!(
            read_writing_mode(&path),
            WritingModeLoad::Known(WritingMode::Smart)
        );
    }

    #[test]
    fn a_table_scoped_writing_mode_is_not_read_as_the_root_setting() {
        assert_eq!(
            parse_writing_mode("[other]\nwriting_mode = \"literal\"\n"),
            WritingModeLoad::Missing
        );
        assert_eq!(
            resolve_writing_mode(parse_writing_mode("[other]\nwriting_mode = \"literal\"\n")),
            WritingMode::Smart
        );
    }

    #[test]
    fn a_root_writing_mode_before_a_table_is_honoured() {
        assert_eq!(
            parse_writing_mode("writing_mode = \"literal\"\n[other]\nx = 1\n"),
            WritingModeLoad::Known(WritingMode::Literal)
        );
    }

    #[test]
    fn writing_mode_is_copy_and_stable_as_a_recording_snapshot() {
        // A Recording snapshots Writing Mode before work begins; the value is
        // Copy so later config changes cannot mutate the held snapshot.
        let snapshot = WritingMode::Literal;
        let held_during_recording = snapshot;
        // Simulated mid-recording "config change" cannot rewrite the local.
        let _later_config = WritingMode::Smart;
        assert_eq!(held_during_recording, WritingMode::Literal);
        assert_eq!(snapshot, WritingMode::Literal);
        assert_eq!(held_during_recording, snapshot);
    }

    #[test]
    fn rendering_policy_defaults_to_adaptive_when_nothing_is_persisted() {
        assert_eq!(DEFAULT_RENDERING_POLICY, RenderingPolicy::Adaptive);
        assert_eq!(RenderingPolicy::default(), RenderingPolicy::Adaptive);
        assert_eq!(
            resolve_rendering_policy(RenderingPolicyLoad::Missing),
            RenderingPolicy::Adaptive
        );
        assert_eq!(
            resolve_rendering_policy(parse_rendering_policy("other_key = true\n")),
            RenderingPolicy::Adaptive
        );
        assert_eq!(
            read_rendering_policy(Path::new("/nonexistent/voisu/config.toml")),
            RenderingPolicyLoad::Missing
        );
    }

    #[test]
    fn dpr_gate_defaults_on_and_zero_or_false_roll_it_back() {
        const { assert!(DEFAULT_DPR_ENABLED) };
        assert!(
            resolve_dpr_enabled(None),
            "unset must leave local formatting on"
        );
        // A present value must say on; a mangled one fails to the rollback.
        for rollback in ["0", "false", " FALSE ", "", "yes", "garbage"] {
            assert!(
                !resolve_dpr_enabled(Some(rollback)),
                "{rollback:?} must roll local formatting back"
            );
        }
        for on in ["1", "true", " TRUE "] {
            assert!(resolve_dpr_enabled(Some(on)), "{on:?} must keep it on");
        }
    }

    #[test]
    fn qwen_format_gate_defaults_off_and_shares_the_explicit_true_parser() {
        const { assert!(!DEFAULT_QWEN_FORMAT_ENABLED) };
        assert_eq!(ENABLE_QWEN_FORMAT_ENV, "VOISU_ENABLE_QWEN_FORMAT");
        assert!(!resolve_qwen_format_enabled(None));
        for value in ["", "0", "false", "yes", "qwen", "garbage"] {
            assert!(
                !parse_dpr_enablement(value),
                "qwen format must stay off for {value:?}"
            );
        }
        for value in ["1", "true", " TRUE "] {
            assert!(parse_dpr_enablement(value), "expected enablement: {value}");
        }
    }

    #[test]
    fn qwen_format_gate_is_independent_of_the_dpr_pipeline_gate() {
        assert_ne!(ENABLE_DPR_ENV, ENABLE_QWEN_FORMAT_ENV);
        assert_eq!(ENABLE_DPR_ENV, "VOISU_ENABLE_DPR");
        assert_eq!(ENABLE_QWEN_FORMAT_ENV, "VOISU_ENABLE_QWEN_FORMAT");

        let parse_gates = |dpr: Option<&str>, qwen: Option<&str>| {
            (resolve_dpr_enabled(dpr), resolve_qwen_format_enabled(qwen))
        };

        assert_eq!(parse_gates(Some("1"), None), (true, false));
        assert_eq!(parse_gates(None, Some("true")), (true, true));
        assert_eq!(parse_gates(Some("0"), Some("true")), (false, true));
        assert_eq!(parse_gates(Some("1"), Some("0")), (true, false));
        assert_eq!(parse_gates(None, None), (true, false));
        assert_eq!(parse_gates(Some("1"), Some("true")), (true, true));
    }

    #[test]
    fn intent_reconstruction_follows_writing_mode_and_env_is_smart_only_rollback() {
        assert_eq!(
            ENABLE_INTENT_RECONSTRUCTION_ENV,
            "VOISU_ENABLE_INTENT_RECONSTRUCTION"
        );
        assert_ne!(ENABLE_INTENT_RECONSTRUCTION_ENV, ENABLE_DPR_ENV);
        assert_ne!(ENABLE_INTENT_RECONSTRUCTION_ENV, ENABLE_QWEN_FORMAT_ENV);

        assert!(resolve_intent_reconstruction(WritingMode::Smart, None));
        assert!(resolve_intent_reconstruction(WritingMode::Smart, Some("1")));
        assert!(resolve_intent_reconstruction(
            WritingMode::Smart,
            Some("true")
        ));
        assert!(!resolve_intent_reconstruction(
            WritingMode::Smart,
            Some("0")
        ));
        assert!(!resolve_intent_reconstruction(
            WritingMode::Smart,
            Some("false")
        ));
        assert!(!resolve_intent_reconstruction(
            WritingMode::Smart,
            Some("garbage")
        ));

        for env in [None, Some("1"), Some("true"), Some("0"), Some("false")] {
            assert!(
                !resolve_intent_reconstruction(WritingMode::Literal, env),
                "Literal must disable Intent Reconstruction for env {env:?}"
            );
        }
    }

    #[test]
    fn qwen_format_env_name_is_the_public_rollback_switch() {
        assert_eq!(ENABLE_QWEN_FORMAT_ENV, "VOISU_ENABLE_QWEN_FORMAT");
        for rollback in ["", "0", "false", "FALSE", "off", "2", "yes"] {
            assert!(
                !parse_dpr_enablement(rollback),
                "rollback value {rollback:?} must disable the formatter"
            );
        }
    }

    #[test]
    fn rendering_policies_parse_and_invalid_values_fail_closed_to_natural() {
        assert_eq!(
            parse_rendering_policy("rendering_policy = \"natural\"\n"),
            RenderingPolicyLoad::Known(RenderingPolicy::Natural)
        );
        assert_eq!(
            parse_rendering_policy("rendering_policy = \"adaptive\"\n"),
            RenderingPolicyLoad::Known(RenderingPolicy::Adaptive)
        );
        assert_eq!(
            parse_rendering_policy("rendering_policy = \"structured\"\n"),
            RenderingPolicyLoad::Known(RenderingPolicy::Structured)
        );
        // The layout words written since plain-words load to the same policies.
        for policy in [
            RenderingPolicy::Natural,
            RenderingPolicy::Adaptive,
            RenderingPolicy::Structured,
        ] {
            let stored = format!("rendering_policy = '{}'\n", layout_name(policy));
            assert_eq!(
                parse_rendering_policy(&stored),
                RenderingPolicyLoad::Known(policy)
            );
            assert_eq!(parse_layout(layout_name(policy)), Some(policy));
        }
        assert_eq!(parse_layout("natural"), None, "no old words on the CLI");
        // Unknown present values emit a bounded diagnostic (stderr) and still
        // resolve to Natural — diagnostic content is not asserted.
        assert_eq!(
            parse_rendering_policy("rendering_policy = \"future\"\n"),
            RenderingPolicyLoad::FailClosed
        );
        assert_eq!(
            resolve_rendering_policy(parse_rendering_policy("rendering_policy = \"future\"\n")),
            RenderingPolicy::Natural
        );
        assert_eq!(
            resolve_rendering_policy(parse_rendering_policy("rendering_policy = maybe\n")),
            RenderingPolicy::Natural
        );
        assert_eq!(
            resolve_rendering_policy(RenderingPolicyLoad::FailClosed),
            RenderingPolicy::Natural
        );
        assert_eq!(
            resolve_rendering_policy(RenderingPolicyLoad::Known(RenderingPolicy::Structured)),
            RenderingPolicy::Structured
        );
    }

    #[test]
    fn fail_closed_rendering_policy_always_resolves_to_natural() {
        // Spec §12 / DAG T0: FailClosed (unreadable or unknown value) → Natural.
        // Bounded diagnostic is emitted on the load path; resolution is what we assert.
        assert_eq!(
            resolve_rendering_policy(RenderingPolicyLoad::FailClosed),
            RenderingPolicy::Natural
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "rendering_policy = \"not-a-policy\"\n").unwrap();
        assert_eq!(
            read_rendering_policy(&path),
            RenderingPolicyLoad::FailClosed
        );
        assert_eq!(
            resolve_rendering_policy(read_rendering_policy(&path)),
            RenderingPolicy::Natural
        );
    }

    #[test]
    fn single_quoted_rendering_policies_are_honored() {
        assert_eq!(
            parse_rendering_policy("rendering_policy = 'natural'\n"),
            RenderingPolicyLoad::Known(RenderingPolicy::Natural)
        );
        assert_eq!(
            parse_rendering_policy("rendering_policy = 'structured'\n"),
            RenderingPolicyLoad::Known(RenderingPolicy::Structured)
        );
    }

    #[test]
    fn an_unreadable_config_fails_closed_to_natural_for_rendering_policy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, [0xff, 0xfe, 0x00, 0x42]).unwrap();
        assert_eq!(
            read_rendering_policy(&path),
            RenderingPolicyLoad::FailClosed
        );
        assert_eq!(
            resolve_rendering_policy(read_rendering_policy(&path)),
            RenderingPolicy::Natural
        );
    }

    #[test]
    fn writing_then_reading_rendering_policy_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");
        write_rendering_policy(&path, RenderingPolicy::Natural).unwrap();
        assert_eq!(
            read_rendering_policy(&path),
            RenderingPolicyLoad::Known(RenderingPolicy::Natural)
        );
        write_rendering_policy(&path, RenderingPolicy::Structured).unwrap();
        assert_eq!(
            read_rendering_policy(&path),
            RenderingPolicyLoad::Known(RenderingPolicy::Structured)
        );
        write_rendering_policy(&path, RenderingPolicy::Adaptive).unwrap();
        assert_eq!(
            read_rendering_policy(&path),
            RenderingPolicyLoad::Known(RenderingPolicy::Adaptive)
        );
    }

    #[test]
    fn a_table_scoped_rendering_policy_is_not_read_as_the_root_setting() {
        assert_eq!(
            parse_rendering_policy("[other]\nrendering_policy = \"natural\"\n"),
            RenderingPolicyLoad::Missing
        );
        assert_eq!(
            resolve_rendering_policy(parse_rendering_policy(
                "[other]\nrendering_policy = \"natural\"\n"
            )),
            RenderingPolicy::Adaptive
        );
    }

    #[test]
    fn a_root_rendering_policy_before_a_table_is_honoured() {
        assert_eq!(
            parse_rendering_policy("rendering_policy = \"natural\"\n[other]\nx = 1\n"),
            RenderingPolicyLoad::Known(RenderingPolicy::Natural)
        );
    }

    #[test]
    fn rendering_policy_snapshot_stays_stable_when_config_file_changes() {
        // Real resolution: snapshot Natural from disk, rewrite config to
        // Structured, held snapshot must stay Natural while a fresh resolve
        // returns Structured (daemon wire of the snapshot is T5).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");
        write_rendering_policy(&path, RenderingPolicy::Natural).unwrap();

        let snapshot = resolve_rendering_policy(read_rendering_policy(&path));
        assert_eq!(snapshot, RenderingPolicy::Natural);

        write_rendering_policy(&path, RenderingPolicy::Structured).unwrap();

        let held_during_recording = snapshot;
        assert_eq!(held_during_recording, RenderingPolicy::Natural);
        assert_eq!(
            resolve_rendering_policy(read_rendering_policy(&path)),
            RenderingPolicy::Structured
        );
        assert_eq!(
            read_rendering_policy(&path),
            RenderingPolicyLoad::Known(RenderingPolicy::Structured)
        );
    }

    #[test]
    fn setting_rendering_policy_preserves_the_other_root_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");

        write_setting(&path, false).unwrap();
        write_delivery_mode(&path, DeliveryMode::Copy).unwrap();
        write_writing_mode(&path, WritingMode::Literal).unwrap();
        write_rendering_policy(&path, RenderingPolicy::Structured).unwrap();

        write_rendering_policy(&path, RenderingPolicy::Natural).unwrap();
        assert_eq!(read_setting(&path), Some(false));
        assert_eq!(read_delivery_mode(&path), Some(DeliveryMode::Copy.into()));
        assert_eq!(
            read_writing_mode(&path),
            WritingModeLoad::Known(WritingMode::Literal)
        );
        assert_eq!(
            read_rendering_policy(&path),
            RenderingPolicyLoad::Known(RenderingPolicy::Natural)
        );

        write_setting(&path, true).unwrap();
        assert_eq!(read_setting(&path), Some(true));
        assert_eq!(
            read_rendering_policy(&path),
            RenderingPolicyLoad::Known(RenderingPolicy::Natural)
        );

        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            contents.matches(DEEPGRAM_ENABLED_KEY).count(),
            1,
            "{contents}"
        );
        assert_eq!(contents.matches(DELIVERY_MODE_KEY).count(), 1, "{contents}");
        assert_eq!(contents.matches(WRITING_MODE_KEY).count(), 1, "{contents}");
        assert_eq!(
            contents.matches(RENDERING_POLICY_KEY).count(),
            1,
            "{contents}"
        );
    }

    #[test]
    fn writing_asr_mode_replaces_quoted_and_bare_keys() {
        let existing = "\"asr_mode\" = \"local\"\n'asr_mode' = \"local\"\ncustom = 1\n";
        let out = merge_content(existing, None, None, None, None, Some(AsrMode::Cloud), None);
        assert_eq!(out.matches("asr_mode").count(), 1, "{out}");
        assert!(out.contains("asr_mode = \"cloud\""), "{out}");
        assert!(!out.contains("\"asr_mode\""), "{out}");
        assert!(!out.contains("'asr_mode'"), "{out}");
        assert!(out.contains("custom = 1"), "{out}");
    }

    #[test]
    fn a_toggle_under_a_table_is_not_read_as_the_root_setting() {
        // Real TOML scopes this key to `[other]`, so it must NOT be read as the
        // root toggle: a table-scoped key never decides the Provider.
        assert_eq!(
            parse_deepgram_enabled("[other]\ndeepgram_enabled = true\n"),
            None
        );
    }

    #[test]
    fn a_root_toggle_before_a_table_is_honoured() {
        assert_eq!(
            parse_deepgram_enabled("deepgram_enabled = true\n[other]\nx = 1\n"),
            Some(true)
        );
    }

    #[test]
    fn a_duplicate_root_toggle_takes_the_first_value() {
        assert_eq!(
            parse_deepgram_enabled("deepgram_enabled = false\ndeepgram_enabled = true\n"),
            Some(false)
        );
    }

    #[test]
    fn writing_preserves_unrelated_content_and_rewrites_the_toggle_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# a user's own note\ndeepgram_enabled = true\n[keyterms]\nboost = 5\n",
        )
        .unwrap();
        write_setting(&path, false).unwrap();
        let contents = std::fs::read_to_string(&path).unwrap();
        // The toggle now reads false, exactly once, at the root.
        assert_eq!(read_setting(&path), Some(false));
        assert_eq!(
            contents.matches("deepgram_enabled").count(),
            1,
            "{contents}"
        );
        // Unrelated content survives untouched.
        assert!(contents.contains("# a user's own note"), "{contents}");
        assert!(contents.contains("[keyterms]"), "{contents}");
        assert!(contents.contains("boost = 5"), "{contents}");
    }

    #[test]
    fn writing_over_an_unreadable_file_fails_without_destroying_it() {
        // Invalid UTF-8 must not read as an absent file: treating it as empty
        // would let the atomic replace overwrite the original with only the
        // managed block, destroying the content the merge promised to preserve.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = [0xff, 0xfe, 0x00, 0x42];
        std::fs::write(&path, original).unwrap();
        assert!(
            write_setting(&path, true).is_err(),
            "an unreadable existing config must abort the write"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            original,
            "the original bytes are left untouched"
        );
    }

    #[test]
    fn repeated_writes_do_not_accumulate_managed_headers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        write_setting(&path, true).unwrap();
        write_setting(&path, false).unwrap();
        write_setting(&path, true).unwrap();
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            contents.matches(MANAGED_LINES[0]).count(),
            1,
            "the managed header appears exactly once: {contents}"
        );
        assert_eq!(read_setting(&path), Some(true));
    }

    #[test]
    fn tone_is_formal_when_missing_unreadable_or_unrecognised() {
        assert_eq!(Tone::default(), Tone::Formal);
        assert_eq!(parse_tone(""), None);
        assert_eq!(parse_tone("other_key = true\n"), None);
        assert_eq!(parse_tone("[other]\ntone = \"informal\"\n"), None);
        assert_eq!(parse_tone("tone = \"casual\"\n"), None);
        assert_eq!(parse_tone("tone = informal\n"), None);
        assert_eq!(parse_tone("tone = \"Informal\"\n"), None);
        assert_eq!(read_tone(Path::new("/nonexistent/voisu/config.toml")), None);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, [0xff, 0xfe, 0x00, 0x42]).unwrap();
        assert_eq!(read_tone(&path), None);
        assert_eq!(read_tone(&path).unwrap_or_default(), Tone::Formal);
    }

    #[test]
    fn tone_values_parse_in_either_quote_style() {
        assert_eq!(parse_tone("tone = \"informal\"\n"), Some(Tone::Informal));
        assert_eq!(parse_tone("tone = 'informal'\n"), Some(Tone::Informal));
        assert_eq!(parse_tone("tone = \"formal\" # chat\n"), Some(Tone::Formal));
        assert_eq!(
            parse_tone("tone = \"informal\"\n[other]\ntone = \"formal\"\n"),
            Some(Tone::Informal)
        );
    }

    #[test]
    fn writing_then_reading_tone_round_trips_and_keeps_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");
        write_writing_mode(&path, WritingMode::Literal).unwrap();
        write_rendering_policy(&path, RenderingPolicy::Structured).unwrap();

        write_tone(&path, Tone::Informal).unwrap();
        assert_eq!(read_tone(&path), Some(Tone::Informal));
        write_tone(&path, Tone::Formal).unwrap();
        assert_eq!(read_tone(&path), Some(Tone::Formal));
        write_tone(&path, Tone::Informal).unwrap();
        write_setting(&path, false).unwrap();

        assert_eq!(read_tone(&path), Some(Tone::Informal));
        assert_eq!(
            read_writing_mode(&path),
            WritingModeLoad::Known(WritingMode::Literal)
        );
        assert_eq!(
            read_rendering_policy(&path),
            RenderingPolicyLoad::Known(RenderingPolicy::Structured)
        );
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(contents.matches("tone =").count(), 1, "{contents}");
        assert_eq!(contents.matches(MANAGED_LINES[2]).count(), 1, "{contents}");
    }

    #[test]
    fn a_switch_is_on_until_set_off_and_keeps_every_other_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");
        assert!(switch_at(&path, Switch::UpdateCheck));
        write_tone(&path, Tone::Informal).unwrap();
        std::fs::write(
            &path,
            format!(
                "{}\n[other]\nupdate_check = \"on\"\n",
                std::fs::read_to_string(&path).unwrap()
            ),
        )
        .unwrap();

        set_switch_at(&path, Switch::UpdateCheck, false).unwrap();
        assert!(!switch_at(&path, Switch::UpdateCheck));
        set_switch_at(&path, Switch::UpdateCheck, true).unwrap();
        set_switch_at(&path, Switch::UpdateCheck, false).unwrap();
        assert!(!switch_at(&path, Switch::UpdateCheck));
        write_setting(&path, false).unwrap();

        assert!(!switch_at(&path, Switch::UpdateCheck));
        assert_eq!(read_tone(&path), Some(Tone::Informal));
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(contents.matches("update_check =").count(), 2, "{contents}");
        assert!(
            contents.contains("[other]\nupdate_check = \"on\""),
            "{contents}"
        );
    }

    #[test]
    fn an_unclear_update_check_stays_off_but_an_unclear_star_prompt_stays_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for value in ["\"no\"", "0", "\"disabled\""] {
            std::fs::write(
                &path,
                format!("update_check = {value}\nstar_prompt = {value}\n"),
            )
            .unwrap();
            assert!(!switch_at(&path, Switch::UpdateCheck), "{value}");
            assert!(switch_at(&path, Switch::StarPrompt), "{value}");
        }
        std::fs::write(&path, "update_check =\n").unwrap();
        assert!(!switch_at(&path, Switch::UpdateCheck));
        // A quoted key is the same key, and writing replaces it.
        std::fs::write(&path, "\"update_check\" = \"off\"\n").unwrap();
        assert!(!switch_at(&path, Switch::UpdateCheck));
        set_switch_at(&path, Switch::UpdateCheck, true).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "update_check = \"on\"\n"
        );
        // Another key, or the key in another table, is missing from the root.
        for contents in [
            "update_check_x = \"no\"\n",
            "[other]\nupdate_check = \"no\"\n",
        ] {
            std::fs::write(&path, contents).unwrap();
            assert!(switch_at(&path, Switch::UpdateCheck), "{contents}");
        }

        // A config Voisu cannot read: a directory where the file should be.
        let unreadable = dir.path().join("dir.toml");
        std::fs::create_dir(&unreadable).unwrap();
        assert!(!switch_at(&unreadable, Switch::UpdateCheck));
        assert!(switch_at(&unreadable, Switch::StarPrompt));
    }

    #[test]
    fn cloud_model_defaults_to_accurate_and_reads_the_legacy_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");
        // No file, then a file without the key: Accurate.
        assert_eq!(cloud_model_at(&path), CloudModel::Accurate);
        write_tone(&path, Tone::Informal).unwrap();
        assert_eq!(cloud_model_at(&path), CloudModel::Accurate);

        let other = dir.path().join("other.toml");
        for (contents, expected) in [
            ("cloud_model = \"instant\"\n", CloudModel::Instant),
            ("cloud_model = 'Instant' # fast\n", CloudModel::Instant),
            ("cloud_model = \"accurate\"\n", CloudModel::Accurate),
            ("cloud_model = \"maybe\"\n", CloudModel::Accurate),
            // The `transcriber` setting: only Nari Labs means Instant.
            ("transcriber = \"narilabs\"\n", CloudModel::Instant),
            ("transcriber = 'NariLabs'\n", CloudModel::Instant),
            ("transcriber = \"assemblyai\"\n", CloudModel::Accurate),
            ("transcriber = \"default\"\n", CloudModel::Accurate),
            // The on/off setting before it, in each spelling Voisu wrote or read.
            ("narilabs = \"on\"\n", CloudModel::Instant),
            ("narilabs = true\n", CloudModel::Instant),
            ("narilabs = \"off\"\n", CloudModel::Accurate),
            ("narilabs = \"maybe\"\n", CloudModel::Accurate),
            // `cloud_model` wins over both legacy keys, and `transcriber`
            // over `narilabs`.
            (
                "narilabs = \"on\"\ntranscriber = \"narilabs\"\ncloud_model = \"accurate\"\n",
                CloudModel::Accurate,
            ),
            (
                "narilabs = \"on\"\ntranscriber = \"default\"\n",
                CloudModel::Accurate,
            ),
            // Only the root table counts.
            ("[other]\ncloud_model = \"instant\"\n", CloudModel::Accurate),
            // A line inside a multi-line string or array is not a setting.
            (
                "notes = \"\"\"\ncloud_model = \"instant\"\n\"\"\"\n",
                CloudModel::Accurate,
            ),
            (
                "list = [\n  \"x\",\n]\ncloud_model = \"instant\"\n",
                CloudModel::Instant,
            ),
        ] {
            std::fs::write(&other, contents).unwrap();
            assert_eq!(cloud_model_at(&other), expected, "{contents}");
        }

        // A config Voisu cannot read: a directory where the file should be.
        let unreadable = dir.path().join("dir.toml");
        std::fs::create_dir(&unreadable).unwrap();
        assert_eq!(cloud_model_at(&unreadable), CloudModel::Accurate);
    }

    #[test]
    fn writing_cloud_model_replaces_the_legacy_settings_and_keeps_every_other_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");
        // A fresh config.
        set_cloud_model_at(&path, CloudModel::Instant).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{CLOUD_MODEL_COMMENT}\ncloud_model = \"instant\"\n")
        );

        // Both legacy settings and their comments go; a multi-line value
        // whose lines look like settings, a `#` inside a string, another
        // table's `narilabs`, and every other line stay.
        let legacy = format!(
            "tone = \"informal\"\n\
             {LEGACY_NARILABS_COMMENT}\n\
             narilabs = \"on\"\n\
             notes = \"\"\"\n\
             transcriber = \"narilabs\"\n\
             [not-a-table]\n\
             \"\"\"\n\
             {LEGACY_TRANSCRIBER_COMMENT}\n\
             transcriber = [\n  \"narilabs\",\n]\n\
             label = \"a # b\" # kept\n\
             \n\
             [local]\n\
             narilabs = 1\n"
        );
        std::fs::write(&path, &legacy).unwrap();
        // `transcriber` wins over `narilabs`, and an array is not "narilabs".
        assert_eq!(cloud_model_at(&path), CloudModel::Accurate);
        set_cloud_model_at(&path, CloudModel::Accurate).unwrap();
        set_cloud_model_at(&path, CloudModel::Instant).unwrap();
        assert_eq!(cloud_model_at(&path), CloudModel::Instant);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!(
                "tone = \"informal\"\n\
                 notes = \"\"\"\n\
                 transcriber = \"narilabs\"\n\
                 [not-a-table]\n\
                 \"\"\"\n\
                 label = \"a # b\" # kept\n\
                 {CLOUD_MODEL_COMMENT}\n\
                 cloud_model = \"instant\"\n\
                 \n\
                 [local]\n\
                 narilabs = 1\n"
            )
        );
        assert_eq!(read_tone(&path), Some(Tone::Informal));
        set_cloud_model_at(&path, CloudModel::Accurate).unwrap();
        assert_eq!(cloud_model_at(&path), CloudModel::Accurate);
        // It never touches the switches.
        assert!(switch_at(&path, Switch::UpdateCheck));
        assert!(switch_at(&path, Switch::StarPrompt));
    }

    #[test]
    fn toml_lines_follow_strings_arrays_and_comments() {
        let contents = "a = 'x#y' # c\nb = [ # open\n  \"]\",\n]\n# note\n[t]\nc = \"\\\"#\"\n";
        assert_eq!(
            toml_lines(contents)
                .into_iter()
                .map(|(_, kind)| kind)
                .collect::<Vec<_>>(),
            vec![
                TomlLine::Key {
                    key: "a",
                    value: "'x#y'"
                },
                TomlLine::Key {
                    key: "b",
                    value: "["
                },
                TomlLine::Continuation,
                TomlLine::Continuation,
                TomlLine::Trivia,
                TomlLine::Header,
                TomlLine::Key {
                    key: "c",
                    value: "\"\\\"#\""
                },
            ]
        );
    }

    #[test]
    fn switch_values_parse_in_both_spellings_and_unknown_is_none() {
        for (contents, expected) in [
            ("update_check = \"off\"", Some(false)),
            ("update_check = 'on'", Some(true)),
            ("update_check = false # off", Some(false)),
            ("update_check = \"Off\"", Some(false)),
            ("update_check = False", Some(false)),
            ("update_check = \"maybe\"", None),
            ("[t]\nupdate_check = \"off\"", None),
        ] {
            assert_eq!(
                parse_switch(contents, "update_check"),
                expected,
                "{contents}"
            );
        }
    }

    #[test]
    fn local_idle_unload_defaults_to_never_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");
        assert_eq!(local_idle_unload_at(&path), DEFAULT_LOCAL_IDLE_UNLOAD);
        assert_eq!(DEFAULT_LOCAL_IDLE_UNLOAD, None);
        write_tone(&path, Tone::Informal).unwrap();
        set_local_idle_unload_at(&path, None).unwrap();
        assert_eq!(local_idle_unload_at(&path), None);
        set_local_idle_unload_at(&path, Some(Duration::from_secs(90))).unwrap();
        assert_eq!(local_idle_unload_at(&path), Some(Duration::from_secs(90)));
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            contents.matches("local_idle_unload =").count(),
            1,
            "{contents}"
        );
        assert!(contents.contains("local_idle_unload = 90\n"), "{contents}");
        assert_eq!(read_tone(&path), Some(Tone::Informal));
        for (value, expected) in [
            ("\"off\"", None),
            ("\"never\"", None),
            ("false", None),
            ("\"600\"", Some(Duration::from_secs(600))),
            // Out of range or unreadable keeps the default: memory is freed.
            ("5", DEFAULT_LOCAL_IDLE_UNLOAD),
            ("\"soon\"", DEFAULT_LOCAL_IDLE_UNLOAD),
        ] {
            std::fs::write(&path, format!("local_idle_unload = {value}\n")).unwrap();
            assert_eq!(local_idle_unload_at(&path), expected, "{value}");
        }
    }

    #[test]
    fn local_device_defaults_to_auto_round_trips_and_parses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");
        assert_eq!(local_device_at(&path), LocalDevice::Auto);
        write_tone(&path, Tone::Informal).unwrap();
        set_local_device_at(&path, LocalDevice::Cpu).unwrap();
        assert_eq!(local_device_at(&path), LocalDevice::Cpu);
        set_local_device_at(&path, LocalDevice::Gpu).unwrap();
        assert_eq!(local_device_at(&path), LocalDevice::Gpu);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(contents.matches("local_device =").count(), 1, "{contents}");
        assert!(contents.contains("local_device = \"gpu\"\n"), "{contents}");
        assert_eq!(read_tone(&path), Some(Tone::Informal));
        assert_eq!(unknown_local_device_at(&path), None);
        std::fs::write(&path, "local_device = \"vulkan\"\n").unwrap();
        assert_eq!(local_device_at(&path), LocalDevice::Auto);
        assert_eq!(unknown_local_device_at(&path).as_deref(), Some("vulkan"));
        std::fs::write(&path, "local_device = \" CPU \"\n").unwrap();
        assert_eq!(unknown_local_device_at(&path), None);

        assert_eq!(parse_local_device("CPU"), Ok(LocalDevice::Cpu));
        assert_eq!(parse_local_device(" auto "), Ok(LocalDevice::Auto));
        assert!(parse_local_device("cuda:0").is_err());
        // No silent CPU: both GPU choices ask the worker for a GPU.
        assert_eq!(LocalDevice::Auto.manifest_device(), "gpu");
        assert_eq!(LocalDevice::Gpu.manifest_device(), "gpu");
        assert_eq!(LocalDevice::Cpu.manifest_device(), "cpu");
    }

    #[test]
    fn local_model_defaults_to_auto_round_trips_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");
        assert_eq!(local_model_at(&path), LocalModel::Auto);
        set_local_device_at(&path, LocalDevice::Cpu).unwrap();
        set_local_model_at(&path, LocalModel::Fast).unwrap();
        assert_eq!(local_model_at(&path), LocalModel::Fast);
        set_local_model_at(&path, LocalModel::Accurate).unwrap();
        assert_eq!(local_model_at(&path), LocalModel::Accurate);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(contents.matches("local_model =").count(), 1, "{contents}");
        assert!(
            contents.contains("local_model = \"accurate\"\n"),
            "{contents}"
        );
        assert_eq!(local_device_at(&path), LocalDevice::Cpu);
        assert_eq!(unknown_local_model_at(&path), None);

        // Unknown values run as auto and are reported, never guessed.
        std::fs::write(&path, "local_model = \"turbo\"\n").unwrap();
        assert_eq!(local_model_at(&path), LocalModel::Auto);
        assert_eq!(unknown_local_model_at(&path).as_deref(), Some("turbo"));
        std::fs::write(&path, "local_model = \" FAST \"\n").unwrap();
        assert_eq!(local_model_at(&path), LocalModel::Fast);

        assert_eq!(parse_local_model("Accurate"), Ok(LocalModel::Accurate));
        assert_eq!(parse_local_model(" auto "), Ok(LocalModel::Auto));
        assert!(parse_local_model("small.en").is_err());
    }

    #[test]
    fn overlay_position_defaults_to_bottom_centre_round_trips_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voisu").join("config.toml");
        let at = |x, y| OverlayPosition::from_fractions(x, y).unwrap();
        assert_eq!(overlay_position_at(&path), OverlayPosition::DEFAULT);
        assert_eq!(OverlayPosition::DEFAULT, at(0.5, 0.964));

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "tone = \"informal\"\n").unwrap();
        for position in [at(0.25, 0.1), at(0.0, 1.0), at(1.0, 0.0), at(0.333, 0.667)] {
            set_overlay_position_at(&path, position).unwrap();
            assert_eq!(overlay_position_at(&path), position);
        }
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(contents.matches("overlay_position =").count(), 1);
        assert!(contents.contains("overlay_position = \"0.333,0.667\"\n"));
        assert!(contents.contains("tone = \"informal\""), "{contents}");

        // Malformed, out of range, padded or bare values, and table-scoped
        // keys, fall back to the default.
        for bad in [
            "overlay_position = \"middle\"\n",
            "overlay_position = \"0.5\"\n",
            "overlay_position = \"0.5,\"\n",
            "overlay_position = \"0.5,0.5,0.5\"\n",
            "overlay_position = \"1.5,0.5\"\n",
            "overlay_position = \"1.001,0.5\"\n",
            "overlay_position = \"-0.1,0.5\"\n",
            "overlay_position = \"0.5, 0.5\"\n",
            "overlay_position = \" 0.5,0.5\"\n",
            "overlay_position = \"0.5000,0.5\"\n",
            "overlay_position = \"0.,0.5\"\n",
            "overlay_position = \".5,0.5\"\n",
            "overlay_position = \"5e-1,0.5\"\n",
            "overlay_position = \"NaN,0.5\"\n",
            "overlay_position = 0.5,0.5\n",
            "overlay_position = \"0.5,0.5\n",
            "overlay_position = \"Bottom\"\n",
            "overlay_position = \"\"\n",
            "[other]\noverlay_position = \"0.2,0.2\"\n",
        ] {
            std::fs::write(&path, bad).unwrap();
            assert_eq!(
                overlay_position_at(&path),
                OverlayPosition::DEFAULT,
                "{bad}"
            );
        }
        std::fs::write(&path, "overlay_position = '0.1,0.9'\n").unwrap();
        assert_eq!(overlay_position_at(&path), at(0.1, 0.9));
        std::fs::write(&path, "overlay_position = \"1,0\" # corner\n").unwrap();
        assert_eq!(overlay_position_at(&path), at(1.0, 0.0));
    }

    #[test]
    fn old_overlay_presets_still_read_as_their_spots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for (word, x, y) in [
            ("top", 0.5, 0.026),
            ("bottom", 0.5, 0.974),
            ("top-left", 0.044, 0.026),
            ("top-right", 0.956, 0.026),
            ("bottom-left", 0.044, 0.974),
            ("bottom-right", 0.956, 0.974),
        ] {
            std::fs::write(&path, format!("overlay_position = \"{word}\"\n")).unwrap();
            assert_eq!(
                overlay_position_at(&path),
                OverlayPosition::from_fractions(x, y).unwrap(),
                "{word}"
            );
        }
        // A preset is rewritten as fractions the next time the spot is saved.
        let top = OverlayPosition::parse("top").unwrap();
        set_overlay_position_at(&path, top).unwrap();
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("overlay_position = \"0.500,0.026\"")
        );
    }

    #[test]
    fn overlay_fractions_must_be_finite_and_within_the_output() {
        assert_eq!(OverlayPosition::from_fractions(f64::NAN, 0.5), None);
        assert_eq!(OverlayPosition::from_fractions(0.5, f64::INFINITY), None);
        assert_eq!(OverlayPosition::from_fractions(-0.01, 0.5), None);
        assert_eq!(OverlayPosition::from_fractions(0.5, 1.01), None);
        let rounded = OverlayPosition::from_fractions(0.12345, 0.9996).unwrap();
        assert_eq!(rounded.to_string(), "0.123,1.000");
        assert_eq!(
            OverlayPosition::parse("0.5,0.25").unwrap().to_string(),
            "0.500,0.250"
        );
        assert_eq!(OverlayPosition::parse("1.000,0").unwrap().x(), 1.0);
    }

    #[test]
    fn local_idle_unload_input_accepts_off_or_whole_seconds_from_thirty() {
        assert_eq!(parse_local_idle_unload("off"), Ok(None));
        assert_eq!(parse_local_idle_unload("Never"), Ok(None));
        assert_eq!(
            parse_local_idle_unload("30"),
            Ok(Some(Duration::from_secs(30)))
        );
        assert_eq!(
            parse_local_idle_unload("86400"),
            Ok(Some(Duration::from_secs(86_400)))
        );
        for bad in ["29", "0", "-5", "86401", "5m", "", "on"] {
            assert!(parse_local_idle_unload(bad).is_err(), "{bad}");
        }
    }
}
