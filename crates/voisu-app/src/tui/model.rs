//! The interface's state and the pure function that changes it.
//!
//! [`update`] takes a message and the time and returns what should happen next.
//! It never touches the terminal, a socket or a file, so every behaviour here is
//! testable without any of them.

use std::fmt;
use std::time::Duration;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use voisu_core::{
    AsrMode, AsrModeStatus, Credential, DaemonState, NarilabsFailure, Provider, ProviderKeyStatus,
    ReadinessStatus,
};

// Aliased: `Tone` here is the interface's text styling from `look`.
use crate::config::Tone as WritingTone;
use crate::config::{DeliveryMode, RenderingPolicy, WritingMode};
pub use crate::doctor::DoctorFix as Fix;
use crate::doctor::DoctorRow;
use crate::local_model::LocalTier;
use crate::setup_consented::SetupDevice;
use crate::setup_flow::SETUP_INCOMPLETE;

use super::keys::{self, Action, Context};
pub use super::look::Tone;
use super::setup::{KEY_WORKS, Landed, Outcome, SetupAnswer, SetupEvent, SetupState};
use super::text;

/// Smallest size the interface can lay out.
pub const MIN_WIDTH: u16 = 60;
pub const MIN_HEIGHT: u16 = 16;
/// Below this height the blank chrome lines go, so Settings fits without scrolling.
const ROOMY_HEIGHT: u16 = 20;
/// Dictated keystrokes can keep arriving after the daemon reports Idle.
const GUARD_AFTER_MS: u64 = 1_000;
const TOAST_MS: u64 = 5_000;
/// Failed status replies in a row before the daemon is shown as unreadable.
const FAILED_POLLS_UNREADABLE: u8 = 3;
/// Longest line a prompt accepts. Real keys and dictionary terms are far shorter.
const PROMPT_LIMIT: usize = 4_096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Tab {
    Home,
    History,
    Dictionary,
    Settings,
}

impl Tab {
    pub const ALL: [Tab; 4] = [Tab::Home, Tab::Settings, Tab::Dictionary, Tab::History];

    pub fn title(self) -> &'static str {
        match self {
            Tab::Home => "Home",
            Tab::History => "History",
            Tab::Dictionary => "Dictionary",
            Tab::Settings => "Settings",
        }
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|tab| *tab == self).unwrap_or(0)
    }

    fn shifted(self, by: isize) -> Tab {
        let count = Self::ALL.len() as isize;
        Self::ALL[(self.index() as isize + by).rem_euclid(count) as usize]
    }
}

/// Both clocks: monotonic for durations, wall for "48s ago".
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Now {
    pub mono_ms: u64,
    pub wall_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonSnapshot {
    pub state: DaemonState,
    pub asr: Option<AsrModeStatus>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StatusPoll {
    Up(DaemonSnapshot),
    /// Nothing accepted the connection.
    Unavailable,
    /// A connection was made and the round trip failed, as a busy daemon can.
    Failed,
    /// The daemon speaks another protocol version: an old one after an update.
    Mismatch,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DaemonView {
    Unknown,
    Unavailable,
    /// Something answers but cannot be read. It may still be dictating.
    Unreadable,
    Up(DaemonSnapshot),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SettingsSnapshot {
    pub engine: AsrMode,
    /// Where the Delivery picker starts. Not what Voisu does while
    /// `legacy_delivery` is set.
    pub delivery: DeliveryMode,
    /// The config holds an older Voisu's `clipboard`, whose meaning depends on
    /// the session the service runs in.
    pub legacy_delivery: bool,
    pub writing: WritingMode,
    pub rendering: RenderingPolicy,
    pub tone: WritingTone,
    pub deepgram: bool,
    /// The Cloud model: Accurate (Groq and Deepgram) or Instant (Nari Labs).
    pub cloud_model: crate::config::CloudModel,
    /// How long an idle Local worker keeps its model loaded; `None` = never.
    pub local_idle_unload: Option<Duration>,
    /// Where the whisper.cpp Local model runs.
    pub local_device: crate::config::LocalDevice,
    /// Which Local model tier the user asked for.
    pub local_model: crate::config::LocalModel,
    /// Where the on-screen Overlay sits.
    pub overlay_position: crate::config::OverlayPosition,
    /// The tier installed now, if a whisper.cpp tier is. One Local model is
    /// installed at a time.
    pub installed_tier: Option<LocalTier>,
    pub update_check: bool,
    pub star_prompt: bool,
    /// The star prompt line shows on Home: threshold met, setting on, not
    /// answered, and not hidden by a close.
    pub star_line: bool,
    /// The one-time Instant introduction is due on Home: Cloud engine,
    /// Accurate model, never set up or dismissed.
    pub instant_notice: bool,
    /// Groq, or Deepgram while it is on, has a stored key, so Accurate can
    /// take over from a failing Instant. Read only while the model is Instant.
    pub accurate_keys: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HistoryItem {
    pub recorded_at_ms: u64,
    pub transcript: Option<String>,
    pub failure: Option<String>,
    pub providers: String,
    /// The Nari Labs error this Recording failed with, if it did.
    pub nari_failure: Option<voisu_core::NarilabsFailure>,
}

/// The one line below the Home rows. Only one shows at a time, the first of
/// these that applies; `Failure` and `InstantIntro` own `↵` and yield to a
/// hero fix, which owns it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HomeNotice {
    /// The latest Recording failed with a Nari Labs error. `↵` switches to
    /// Accurate when `can_switch`: its keys are stored (Groq, or Deepgram
    /// while it is on).
    Failure {
        failure: voisu_core::NarilabsFailure,
        can_switch: bool,
    },
    /// The one-time Instant introduction: `↵` sets it up, `x` dismisses it.
    InstantIntro,
    Update,
    Star,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Toast {
    pub kind: Tone,
    pub text: String,
    until_mono_ms: u64,
}

/// What must be reloaded once a change has landed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refresh {
    Settings,
    Doctor,
    Dictionary,
    Shortcut,
    /// The daemon reads this setting only when it starts.
    PendingRestart(SettingsRow),
}

/// The answer to a [`Job`]. Never contains a secret.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Reply {
    Status(StatusPoll),
    /// `true` when Setup still has to run.
    SetupNeeded(bool),
    Doctor(Vec<DoctorRow>),
    Settings(SettingsSnapshot),
    /// The Trigger Key's display value, or `None` when the daemon cannot say.
    Shortcut(Option<String>),
    History(Result<Vec<HistoryItem>, String>),
    Dictionary(Result<Vec<String>, String>),
    /// The newer release's `X.Y.Z`, or `None` when there is none or the
    /// check could not say.
    UpdateAvailable(Option<String>),
    Applied {
        kind: Tone,
        text: String,
        refresh: &'static [Refresh],
    },
    KeyChecked {
        kind: Tone,
        text: String,
    },
    /// Switching to Instant found no usable stored Nari Labs key: none, or one
    /// that failed its check (`Some`). The model opens the key prompt, naming
    /// that failure; nothing is committed yet.
    InstantNeedsKey(Option<NarilabsFailure>),
    ServiceDone {
        kind: Tone,
        text: String,
    },
    Setup(SetupEvent),
    /// The Local model `model` resolves to is not installed: `text` asks to
    /// download it.
    LocalModelConsent {
        model: crate::config::LocalModel,
        download: AgreedDownload,
        text: String,
    },
    /// A Local model change has finished, whether or not it downloaded.
    LocalModelDone {
        kind: Tone,
        text: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServiceVerb {
    Start,
    Restart,
}

/// The Local model download a consent named: the tier (its size is the
/// tier's pinned download) and the device it installs for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AgreedDownload {
    pub tier: LocalTier,
    pub device: SetupDevice,
}

/// Slow or blocking work for the worker threads.
pub enum Job {
    LoadSettings,
    Doctor,
    LoadHistory,
    LoadDictionary,
    LoadShortcut,
    /// The daily release check. It may wait on the network, so the worker
    /// gives it a thread of its own.
    CheckUpdate,
    SetDelivery(DeliveryMode),
    SetWriting(WritingMode),
    SetRendering(RenderingPolicy),
    SetTone(WritingTone),
    SetDeepgram(bool),
    SetLocalIdleUnload(Option<Duration>),
    SetLocalDevice(crate::config::LocalDevice),
    SetOverlayPosition(crate::config::OverlayPosition),
    /// Puts the on-screen pill in move mode and waits, possibly minutes, for
    /// ✓ or ✗; the worker gives it a thread of its own.
    MoveOverlay,
    /// Switches the Local model. Without `agreed`, a tier that is not
    /// installed only asks; with it, that download runs, and only if it is
    /// still the one the switch needs.
    SetLocalModel {
        model: crate::config::LocalModel,
        agreed: Option<AgreedDownload>,
    },
    SetUpdateCheck(bool),
    SetStarPrompt(bool),
    SetCloudModel(crate::config::CloudModel),
    /// Switches to Instant, but only once the stored Nari Labs key passes a
    /// live check. Without a stored key it replies [`Reply::InstantNeedsKey`].
    UseInstant,
    /// Checks a Nari Labs key, stores it, and only then switches to Instant.
    SaveInstantKey {
        credential: Credential,
    },
    /// Opens the repository page and ends the star nudge for good.
    Star,
    /// Closes the Home star line (30 days the first time, for good after).
    CloseStar,
    /// Records that the Instant introduction was answered, so Home never
    /// shows it again.
    DismissInstantNotice,
    SetEngine {
        mode: AsrMode,
        /// The daemon's own word that Local is Ready.
        local_ready: bool,
    },
    AddTerm(String),
    RemoveTerm(String),
    SaveKey {
        provider: Provider,
        credential: Credential,
    },
    Copy(String),
    Service(ServiceVerb),
}

impl Job {
    /// Whether this job can take seconds, and so must not delay quick ones.
    pub fn is_slow(&self) -> bool {
        matches!(
            self,
            Job::Doctor
                | Job::SaveKey { .. }
                | Job::UseInstant
                | Job::SaveInstantKey { .. }
                | Job::Service(_)
                | Job::Star
                | Job::SetLocalModel { .. }
        )
    }
}

/// Written by hand so a credential can never reach a log through `{:?}`.
impl fmt::Debug for Job {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Job::LoadSettings => f.write_str("LoadSettings"),
            Job::Doctor => f.write_str("Doctor"),
            Job::LoadHistory => f.write_str("LoadHistory"),
            Job::LoadDictionary => f.write_str("LoadDictionary"),
            Job::LoadShortcut => f.write_str("LoadShortcut"),
            Job::CheckUpdate => f.write_str("CheckUpdate"),
            Job::SetDelivery(mode) => write!(f, "SetDelivery({mode:?})"),
            Job::SetWriting(mode) => write!(f, "SetWriting({mode:?})"),
            Job::SetRendering(policy) => write!(f, "SetRendering({policy:?})"),
            Job::SetTone(tone) => write!(f, "SetTone({tone:?})"),
            Job::SetDeepgram(enabled) => write!(f, "SetDeepgram({enabled})"),
            Job::SetLocalIdleUnload(after) => write!(f, "SetLocalIdleUnload({after:?})"),
            Job::SetLocalDevice(device) => write!(f, "SetLocalDevice({device:?})"),
            Job::SetOverlayPosition(position) => write!(f, "SetOverlayPosition({position:?})"),
            Job::MoveOverlay => f.write_str("MoveOverlay"),
            Job::SetLocalModel { model, agreed } => {
                write!(f, "SetLocalModel({model:?}, agreed: {agreed:?})")
            }
            Job::SetUpdateCheck(on) => write!(f, "SetUpdateCheck({on})"),
            Job::SetStarPrompt(on) => write!(f, "SetStarPrompt({on})"),
            Job::SetCloudModel(model) => write!(f, "SetCloudModel({model:?})"),
            Job::UseInstant => f.write_str("UseInstant"),
            Job::SaveInstantKey { .. } => f.write_str("SaveInstantKey(<redacted>)"),
            Job::Star => f.write_str("Star"),
            Job::CloseStar => f.write_str("CloseStar"),
            Job::DismissInstantNotice => f.write_str("DismissInstantNotice"),
            Job::SetEngine { mode, local_ready } => write!(f, "SetEngine({mode:?}, {local_ready})"),
            Job::AddTerm(term) => write!(f, "AddTerm({term:?})"),
            Job::RemoveTerm(term) => write!(f, "RemoveTerm({term:?})"),
            Job::SaveKey { provider, .. } => write!(f, "SaveKey({provider:?}, <redacted>)"),
            Job::Copy(_) => f.write_str("Copy(<transcript>)"),
            Job::Service(verb) => write!(f, "Service({verb:?})"),
        }
    }
}

#[derive(Debug)]
pub enum Effect {
    Job(Job),
    /// Start the one setup flow on its own thread.
    StartSetup,
    /// Answer the question the flow is waiting on.
    Setup(SetupAnswer),
}

pub enum Msg {
    Key(KeyEvent),
    Paste(String),
    Resize(u16, u16),
    Tick,
    Reply(Reply),
}

/// One-line input. Debug is redacted: this may hold an API key.
#[derive(Default)]
pub struct PromptText(String);

impl PromptText {
    pub fn chars(&self) -> usize {
        self.0.chars().count()
    }

    /// The plain text, for prompts that are not masked.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// One keystroke. Returns whether the text changed.
    pub(super) fn edit(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Backspace => {
                self.0.pop();
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !ch.is_control()
                    && self.0.len() < PROMPT_LIMIT =>
            {
                self.0.push(ch);
            }
            _ => return false,
        }
        true
    }

    /// Pasted text, trimmed, up to the first line break.
    pub(super) fn paste(&mut self, pasted: &str) {
        for ch in pasted.trim().chars() {
            if ch.is_control() || self.0.len() >= PROMPT_LIMIT {
                break;
            }
            self.0.push(ch);
        }
    }
}

impl fmt::Debug for PromptText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PromptText(<{} chars>)", self.chars())
    }
}

#[derive(Debug)]
pub enum Prompt {
    AddTerm(PromptText),
    Key(Provider, PromptText),
    /// The Nari Labs key a switch to Instant waits on, and why the stored one
    /// failed, if it did. Saving a key that passes its check commits Instant.
    InstantKey(PromptText, Option<NarilabsFailure>),
    ConfirmRemove(String),
    /// Agree to download the Local model that `model` needs.
    ConfirmDownload {
        model: crate::config::LocalModel,
        download: AgreedDownload,
        text: String,
    },
    /// A setting's values, open under its row; `picked` is the highlighted one.
    Choice {
        row: SettingsRow,
        picked: usize,
    },
}

/// One value a setting can take, with one plain line about it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Choice {
    pub label: &'static str,
    pub line: &'static str,
}

const fn choice(label: &'static str, line: &'static str) -> Choice {
    Choice { label, line }
}

// Every word the TUI shows for a setting's values lives in this block, so a
// rename is one edit here. The config keeps its own TOML values.

/// The order each setting's values are offered in; `SettingsRow::choices`
/// lists them in this same order.
const ENGINES: [AsrMode; 2] = [AsrMode::Cloud, AsrMode::Local];
const DELIVERIES: [DeliveryMode; 2] = [DeliveryMode::Paste, DeliveryMode::Copy];
const WRITINGS: [WritingMode; 2] = [WritingMode::Smart, WritingMode::Literal];
const LAYOUTS: [RenderingPolicy; 3] = [
    RenderingPolicy::Natural,
    RenderingPolicy::Adaptive,
    RenderingPolicy::Structured,
];
const TONES: [WritingTone; 2] = [WritingTone::Formal, WritingTone::Informal];
const fn minutes(n: u64) -> Option<Duration> {
    Some(Duration::from_secs(n * 60))
}
const LOCAL_UNLOADS: [Option<Duration>; 3] = [None, minutes(30), minutes(60)];
const LOCAL_DEVICES: [crate::config::LocalDevice; 3] = crate::config::LocalDevice::ALL;
const LOCAL_MODELS: [crate::config::LocalModel; 3] = crate::config::LocalModel::ALL;

const ENGINE_CHOICES: [Choice; 2] = [
    choice("Cloud", "Fast and accurate. Needs internet."),
    choice("Local", "Private. Stays on this computer."),
];
const DELIVERY_CHOICES: [Choice; 2] = [
    choice("Paste", "Puts your words into your window."),
    choice("Copy", "Copies only; you press Ctrl+V."),
];
const WRITING_CHOICES: [Choice; 2] = [
    choice("Clean", "Fixes punctuation, grammar and misheard words."),
    choice("Exact", "Your words, exactly as spoken."),
];
const LAYOUT_CHOICES: [Choice; 3] = [
    choice("Plain", "Punctuation only."),
    choice("Auto", "Organizes when you speak in parts."),
    choice("Sections", "Adds headings."),
];
const TONE_CHOICES: [Choice; 2] = [
    choice("Formal", "Full words and a closing full stop."),
    choice("Informal", "Abbreviations like btw, no final full stop."),
];
const LOCAL_UNLOAD_CHOICES: [Choice; 3] = [
    choice("Never", "The default. Every Recording starts at once."),
    choice(
        "After 30 min",
        "Frees memory sooner; then waits about 15 s.",
    ),
    choice("After 1 hour", "Frees memory after a long break."),
];
const LOCAL_DEVICE_CHOICES: [Choice; 3] = [
    choice(
        "Auto",
        "Your best GPU. Without one, Local stops with an error.",
    ),
    choice("GPU", "A GPU only, never the CPU."),
    choice("CPU", "Works anywhere; several times slower."),
];
/// The Overlay row offers actions, not spots: the spot is wherever the pill
/// is dragged.
const OVERLAY_MOVE: usize = 0;
const OVERLAY_POSITION_CHOICES: [Choice; 2] = [
    choice(
        "Move",
        "Drag the pill on screen. ✓ or Enter saves, ✗ or Esc cancels.",
    ),
    choice("Reset", "Back to the bottom centre."),
];

const LOCAL_MODEL_CHOICES: [Choice; 3] = [
    choice("Auto", "Accurate on a GPU, Fast on the CPU."),
    choice(
        "Accurate",
        "distil-large-v3.5. Most accurate; best on a GPU.",
    ),
    choice("Fast", "small.en. A third of the size, quick on the CPU."),
];

pub fn local_model_label(model: crate::config::LocalModel) -> &'static str {
    LOCAL_MODEL_CHOICES[position(&LOCAL_MODELS, model)].label
}

pub fn overlay_position_label(spot: crate::config::OverlayPosition) -> &'static str {
    if spot == crate::config::OverlayPosition::DEFAULT {
        "Bottom centre"
    } else {
        "Custom"
    }
}

pub fn local_device_label(device: crate::config::LocalDevice) -> &'static str {
    LOCAL_DEVICE_CHOICES[position(&LOCAL_DEVICES, device)].label
}

pub fn engine_label(mode: AsrMode) -> &'static str {
    ENGINE_CHOICES[position(&ENGINES, mode)].label
}

pub fn delivery_label(mode: DeliveryMode) -> &'static str {
    DELIVERY_CHOICES[position(&DELIVERIES, mode)].label
}

/// What the Delivery setting does, stated only as far as this process can know.
pub fn delivery_value(settings: &SettingsSnapshot) -> &'static str {
    if settings.legacy_delivery {
        "Paste if it can, else Copy"
    } else {
        delivery_label(settings.delivery)
    }
}

pub fn writing_label(mode: WritingMode) -> &'static str {
    WRITING_CHOICES[position(&WRITINGS, mode)].label
}

pub fn layout_label(policy: RenderingPolicy) -> &'static str {
    LAYOUT_CHOICES[position(&LAYOUTS, policy)].label
}

pub fn tone_label(tone: WritingTone) -> &'static str {
    TONE_CHOICES[position(&TONES, tone)].label
}

/// `Never`, `After 5 min`, or a hand-set `After 90 s`.
pub fn local_unload_label(after: Option<Duration>) -> String {
    let label = crate::config::local_idle_unload_label(after);
    let mut chars = label.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// A provider key's check result in plain words.
fn key_word(value: &str) -> String {
    match value {
        "valid" => status_word(ProviderKeyStatus::Valid).to_owned(),
        "invalid" => status_word(ProviderKeyStatus::InvalidKey).to_owned(),
        "too many requests, try later" => status_word(ProviderKeyStatus::RateLimited).to_owned(),
        "out of credit" => status_word(ProviderKeyStatus::QuotaExhausted).to_owned(),
        "unreachable" => status_word(ProviderKeyStatus::Unreachable).to_owned(),
        other => text::capitalized(other),
    }
}

/// A live check's result, in the same words wherever a key is shown.
pub fn status_word(status: ProviderKeyStatus) -> &'static str {
    match status {
        ProviderKeyStatus::Valid => KEY_WORKS,
        ProviderKeyStatus::InvalidKey => "Rejected",
        ProviderKeyStatus::RateLimited => "Busy, try again soon",
        ProviderKeyStatus::QuotaExhausted => "Out of free use",
        ProviderKeyStatus::Unreachable => "Can't reach it",
    }
}

fn position<T: PartialEq>(values: &[T], value: T) -> usize {
    values
        .iter()
        .position(|candidate| *candidate == value)
        .unwrap_or(0)
}

/// One Home problem's fix: the one key rule 3 promises.
impl Fix {
    pub fn label(self) -> &'static str {
        match self {
            Fix::RunSetup => "Run setup",
            Fix::StartVoisu => "Start Voisu",
            Fix::RestartVoisu => "Restart Voisu",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Hero {
    Checking,
    /// Running but unreadable, as an old daemon is after an update.
    NeedsRestart,
    NotSetUp,
    NotRunning,
    Failing {
        label: String,
        value: Option<String>,
        action: Option<String>,
        fix: Option<Fix>,
    },
    Recording {
        seconds: u64,
    },
    Processing,
    Ready,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingsRow {
    Engine,
    Delivery,
    Writing,
    Rendering,
    Tone,
    Deepgram,
    GroqKey,
    DeepgramKey,
    CloudModel,
    NarilabsKey,
    TriggerKey,
    LocalUnload,
    LocalDevice,
    LocalModel,
    OverlayPosition,
    UpdateCheck,
    StarPrompt,
    RunSetup,
    Star,
}

/// A titled group of Settings rows. The title is a heading, never a row:
/// selection moves through [`SettingsRow::ALL`], which holds rows only.
#[derive(Debug)]
pub struct Section {
    pub title: &'static str,
    pub rows: &'static [SettingsRow],
}

/// The Settings tab, top to bottom. Every row is in exactly one section; this
/// table alone decides the order rows are drawn and moved through.
pub const SECTIONS: [Section; 5] = [
    Section {
        title: "Dictation",
        rows: &[
            SettingsRow::Engine,
            SettingsRow::TriggerKey,
            SettingsRow::Delivery,
            SettingsRow::OverlayPosition,
        ],
    },
    Section {
        title: "Transcript",
        rows: &[
            SettingsRow::Writing,
            SettingsRow::Rendering,
            SettingsRow::Tone,
        ],
    },
    Section {
        title: "Cloud",
        rows: &[
            SettingsRow::GroqKey,
            SettingsRow::DeepgramKey,
            SettingsRow::Deepgram,
            SettingsRow::NarilabsKey,
            SettingsRow::CloudModel,
        ],
    },
    Section {
        title: "Local",
        rows: &[
            SettingsRow::LocalModel,
            SettingsRow::LocalDevice,
            SettingsRow::LocalUnload,
        ],
    },
    Section {
        title: "Voisu",
        rows: &[
            SettingsRow::RunSetup,
            SettingsRow::UpdateCheck,
            SettingsRow::StarPrompt,
            SettingsRow::Star,
        ],
    },
];

impl SettingsRow {
    /// Every row in [`SECTIONS`] order, headings left out.
    pub const ALL: [SettingsRow; 19] = {
        let mut all = [SettingsRow::Engine; 19];
        let mut filled = 0;
        let mut section = 0;
        while section < SECTIONS.len() {
            let rows = SECTIONS[section].rows;
            let mut index = 0;
            while index < rows.len() {
                all[filled] = rows[index];
                filled += 1;
                index += 1;
            }
            section += 1;
        }
        assert!(filled == all.len(), "SECTIONS must hold every row");
        all
    };

    pub fn label(self) -> &'static str {
        match self {
            SettingsRow::Engine => "Engine",
            SettingsRow::Delivery => "Delivery",
            SettingsRow::Writing => "Writing",
            SettingsRow::Rendering => "Layout",
            SettingsRow::Tone => "Tone",
            SettingsRow::OverlayPosition => "Overlay",
            SettingsRow::Deepgram => "Deepgram",
            SettingsRow::GroqKey => "Groq key",
            SettingsRow::DeepgramKey => "Deepgram key",
            SettingsRow::CloudModel => "Cloud model",
            SettingsRow::NarilabsKey => "Nari Labs key",
            SettingsRow::TriggerKey => "Trigger Key",
            SettingsRow::LocalUnload => "Local unload",
            SettingsRow::LocalDevice => "Local device",
            SettingsRow::LocalModel => "Local model",
            SettingsRow::UpdateCheck => "Update check",
            SettingsRow::StarPrompt => "Star prompt",
            SettingsRow::RunSetup => "Run setup",
            SettingsRow::Star => "Star on GitHub",
        }
    }

    /// The values `↵` offers, or nothing for a row that is not a choice.
    pub fn choices(self) -> &'static [Choice] {
        match self {
            SettingsRow::Engine => &ENGINE_CHOICES,
            SettingsRow::Delivery => &DELIVERY_CHOICES,
            SettingsRow::Writing => &WRITING_CHOICES,
            SettingsRow::Rendering => &LAYOUT_CHOICES,
            SettingsRow::Tone => &TONE_CHOICES,
            SettingsRow::OverlayPosition => &OVERLAY_POSITION_CHOICES,
            SettingsRow::LocalUnload => &LOCAL_UNLOAD_CHOICES,
            SettingsRow::LocalDevice => &LOCAL_DEVICE_CHOICES,
            SettingsRow::LocalModel => &LOCAL_MODEL_CHOICES,
            _ => &[],
        }
    }

    fn enter_label(self) -> Option<&'static str> {
        match self {
            SettingsRow::TriggerKey => None,
            SettingsRow::GroqKey | SettingsRow::DeepgramKey | SettingsRow::NarilabsKey => {
                Some("enter key")
            }
            SettingsRow::RunSetup => Some("run setup"),
            SettingsRow::Star => Some("star"),
            _ => Some("change"),
        }
    }

    /// One plain line about what the setting does, kept short enough to fit
    /// two rows at the minimum width.
    pub fn description(self) -> &'static str {
        match self {
            SettingsRow::Engine => "Where your speech becomes text.",
            SettingsRow::Delivery => "How your words reach your window.",
            SettingsRow::Writing => "How much Voisu tidies your words.",
            SettingsRow::Rendering => "How your words are laid out.",
            SettingsRow::Tone => "How casual your words read.",
            SettingsRow::OverlayPosition => {
                "Where the on-screen pill sits. Move lets you drag it anywhere on screen."
            }
            SettingsRow::Deepgram => {
                "Uses Deepgram alongside Groq for better accuracy on technical \
                 words. Off uses Groq alone."
            }
            SettingsRow::GroqKey => {
                "Your Groq key. Press ↵ to enter a new one; it is checked before it is saved."
            }
            SettingsRow::DeepgramKey => {
                "Your Deepgram key. Press ↵ to enter a new one; it is checked before it is saved."
            }
            SettingsRow::CloudModel => {
                "Accurate uses Groq and Deepgram with Intent Reconstruction. Instant uses Nari Labs alone: faster, misses more names."
            }
            SettingsRow::NarilabsKey => {
                "Your Nari Labs key. Press ↵ to enter a new one; it is checked before it is saved."
            }
            SettingsRow::TriggerKey => {
                "The shortcut that starts and stops a Recording. You can't change it here."
            }
            SettingsRow::LocalUnload => {
                "Unloading frees about 1-2 GB of memory, but the next Recording waits about 15 s to reload."
            }
            SettingsRow::LocalDevice => {
                "Where the Local model runs. It applies the next time the model loads."
            }
            SettingsRow::LocalModel => {
                "Which Local model runs. One that isn't installed downloads only after you agree."
            }
            SettingsRow::UpdateCheck => {
                "Once a day, reads the newest version number from GitHub. No identifier or usage is sent."
            }
            SettingsRow::StarPrompt => "Lets Voisu ask for a GitHub star after a few days of use.",
            SettingsRow::RunSetup => {
                "Walks through your keys, Engine and Trigger Key again. Safe to re-run."
            }
            // Always here, whatever the nudge or the Star prompt setting say.
            SettingsRow::Star => crate::star_prompt::ENTRY,
        }
    }
}

pub struct App {
    pub tab: Tab,
    pub size: (u16, u16),
    pub now: Now,
    pub daemon: DaemonView,
    pub setup_needed: Option<bool>,
    pub doctor: Option<Vec<DoctorRow>>,
    doctor_in_flight: bool,
    doctor_stale: bool,
    pub settings: Option<SettingsSnapshot>,
    pub shortcut: Option<String>,
    /// A newer release's `X.Y.Z`, for the line on Home.
    pub update_available: Option<String>,
    pub history: Option<Vec<HistoryItem>>,
    pub history_error: Option<String>,
    pub history_selected: usize,
    pub detail_scroll: usize,
    pub terms: Option<Vec<String>>,
    pub terms_error: Option<String>,
    pub term_selected: usize,
    pub settings_selected: usize,
    pub checks_open: bool,
    pub checks_scroll: usize,
    pub prompt: Option<Prompt>,
    pub overlay: bool,
    pub toast: Option<Toast>,
    pub key_in_check: Option<Provider>,
    /// Failed Recordings up to this time are fixed: a Nari Labs key was saved
    /// or Instant was switched on after them, so Home stops reporting them.
    nari_fixed_ms: u64,
    pub service_busy: Option<ServiceVerb>,
    /// Whether the service call in flight, if it succeeds, starts a daemon that
    /// reads every setting afresh: a Restart, or a Start of a stopped daemon.
    fresh_daemon_on_success: bool,
    /// Settings changed since the daemon started, which it reads only then.
    pub restart_pending: Vec<SettingsRow>,
    /// The Local model tier downloading now. One download at a time.
    pub local_model_download: Option<LocalTier>,
    /// `q` was pressed once during a Local model download; the next quits.
    quit_armed: bool,
    pub should_quit: bool,
    /// The setup screens, over the tabs, while setup runs.
    pub setup: Option<SetupState>,
    /// What `voisu setup` exits with. Bare `voisu` always exits 0.
    pub setup_exit: Option<u8>,
    /// Setup has opened once by itself this session; Esc out of it stays out.
    setup_auto_opened: bool,
    failed_polls: u8,
    guard_until_mono_ms: u64,
    recording_since_mono_ms: Option<u64>,
    dirty: bool,
}

impl App {
    pub fn new(size: (u16, u16), now: Now) -> Self {
        Self {
            tab: Tab::Home,
            size,
            now,
            daemon: DaemonView::Unknown,
            setup_needed: None,
            doctor: None,
            doctor_in_flight: false,
            doctor_stale: false,
            settings: None,
            shortcut: None,
            update_available: None,
            history: None,
            history_error: None,
            history_selected: 0,
            detail_scroll: 0,
            terms: None,
            terms_error: None,
            term_selected: 0,
            settings_selected: 0,
            checks_open: false,
            checks_scroll: 0,
            prompt: None,
            overlay: false,
            toast: None,
            key_in_check: None,
            nari_fixed_ms: 0,
            service_busy: None,
            fresh_daemon_on_success: false,
            restart_pending: Vec::new(),
            local_model_download: None,
            quit_armed: false,
            should_quit: false,
            setup: None,
            setup_exit: None,
            setup_auto_opened: false,
            failed_polls: 0,
            guard_until_mono_ms: 0,
            recording_since_mono_ms: None,
            dirty: true,
        }
    }

    /// The first round of work. History and the Trigger Key wait for the first
    /// status poll, since both need a daemon. The release check runs once per
    /// session; its cache keeps it to once a day.
    pub fn start(&mut self) -> Vec<Effect> {
        let mut effects = vec![
            Effect::Job(Job::LoadSettings),
            Effect::Job(Job::LoadDictionary),
            Effect::Job(Job::CheckUpdate),
        ];
        self.request_doctor(&mut effects);
        effects
    }

    /// Whether anything visible changed since the last call.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    pub fn too_small(&self) -> bool {
        self.size.0 < MIN_WIDTH || self.size.1 < MIN_HEIGHT
    }

    pub fn roomy(&self) -> bool {
        self.size.1 >= ROOMY_HEIGHT
    }

    /// Rows available to the active tab's body.
    pub fn body_height(&self) -> usize {
        let chrome = if self.roomy() { 7 } else { 5 };
        (self.size.1 as usize).saturating_sub(chrome)
    }

    /// An unreadable daemon counts: it may be dictating into this terminal.
    fn daemon_active(&self) -> bool {
        match &self.daemon {
            DaemonView::Up(snapshot) => snapshot.state != DaemonState::Idle,
            DaemonView::Unreadable => true,
            DaemonView::Unknown | DaemonView::Unavailable => false,
        }
    }

    pub fn daemon_down(&self) -> bool {
        matches!(
            self.daemon,
            DaemonView::Unavailable | DaemonView::Unreadable
        )
    }

    fn can_restart(&self) -> bool {
        self.service_busy.is_none()
    }

    /// Whether the star prompt line is the one Home shows.
    pub fn star_line(&self) -> bool {
        self.home_notice() == Some(HomeNotice::Star)
    }

    /// The single notice line on Home, by precedence: a failed Instant
    /// Recording, the Instant introduction, an available update, the star
    /// prompt. The first two own `↵`, so they wait while a hero fix does.
    pub fn home_notice(&self) -> Option<HomeNotice> {
        use crate::config::CloudModel;
        if self.checks_open {
            return None;
        }
        let settings = self.settings?;
        let cloud = settings.engine == AsrMode::Cloud;
        if cloud && self.fix().is_none() {
            let latest = self.history.as_ref().and_then(|items| items.first());
            if settings.cloud_model == CloudModel::Instant
                && let Some(failure) = latest
                    .filter(|item| item.recorded_at_ms > self.nari_fixed_ms)
                    .and_then(|item| item.nari_failure)
            {
                return Some(HomeNotice::Failure {
                    failure,
                    can_switch: settings.accurate_keys,
                });
            }
            if settings.instant_notice {
                return Some(HomeNotice::InstantIntro);
            }
        }
        if self.update_available.is_some() {
            return Some(HomeNotice::Update);
        }
        settings.star_line.then_some(HomeNotice::Star)
    }

    /// What `↵` does on Home when no hero fix claims it.
    fn notice_enter(&self) -> Option<&'static str> {
        match self.home_notice()? {
            HomeNotice::Failure {
                can_switch: true, ..
            } => Some("Switch to Accurate"),
            HomeNotice::InstantIntro => Some("Set up"),
            _ => None,
        }
    }

    /// True while keystrokes may be the user's own dictation arriving here.
    pub fn guarded(&self) -> bool {
        self.daemon_active() || self.now.mono_ms < self.guard_until_mono_ms
    }

    pub fn base_context(&self) -> Context {
        match self.tab {
            Tab::Home => Context::Home {
                fix: self.fix().map(Fix::label).or_else(|| self.notice_enter()),
                checks: self.checks_open,
                restart: self.can_restart(),
                star: self.star_line(),
                intro: self.home_notice() == Some(HomeNotice::InstantIntro),
            },
            Tab::History => Context::History {
                has_records: self.history.as_ref().is_some_and(|items| !items.is_empty()),
            },
            Tab::Dictionary => Context::Dictionary {
                has_terms: self.terms.as_ref().is_some_and(|terms| !terms.is_empty()),
            },
            Tab::Settings => Context::Settings {
                enter: self.selected_setting().enter_label(),
                restart: self.can_restart(),
            },
        }
    }

    pub fn context(&self) -> Context {
        if self.guarded() {
            Context::Guarded {
                restart: self.daemon == DaemonView::Unreadable && self.can_restart(),
            }
        } else if self.too_small() {
            Context::TooSmall
        } else if let Some(setup) = &self.setup {
            setup.context()
        } else if let Some(prompt) = &self.prompt {
            match prompt {
                Prompt::AddTerm(_) => Context::AddTermPrompt,
                Prompt::Key(..) | Prompt::InstantKey(..) => Context::KeyPrompt,
                Prompt::ConfirmRemove(_) => Context::ConfirmPrompt { yes: "remove" },
                Prompt::ConfirmDownload { .. } => Context::ConfirmPrompt { yes: "download" },
                Prompt::Choice { .. } => Context::ChoicePrompt,
            }
        } else if self.overlay {
            Context::Overlay
        } else {
            self.base_context()
        }
    }

    pub fn selected_setting(&self) -> SettingsRow {
        SettingsRow::ALL[self.settings_selected.min(SettingsRow::ALL.len() - 1)]
    }

    /// The most important thing right now. First match wins.
    pub fn hero(&self) -> Hero {
        if self.daemon == DaemonView::Unreadable {
            return Hero::NeedsRestart;
        }
        if self.setup_needed == Some(true) {
            return Hero::NotSetUp;
        }
        // Until the Setup check answers, a stopped daemon may only mean Setup
        // never ran, so "isn't running" would flash the wrong problem.
        if self.setup_needed.is_none() && !self.daemon_active() {
            return Hero::Checking;
        }
        if self.daemon == DaemonView::Unavailable {
            return Hero::NotRunning;
        }
        if let Some(row) = self
            .doctor
            .iter()
            .flatten()
            .find(|row| row.status == ReadinessStatus::Fail)
        {
            return Hero::Failing {
                label: row.label.clone(),
                value: row.value.clone(),
                action: row.action.clone(),
                fix: row.fix,
            };
        }
        match &self.daemon {
            DaemonView::Up(snapshot) if snapshot.state == DaemonState::Recording => {
                Hero::Recording {
                    seconds: self.recording_seconds().unwrap_or(0),
                }
            }
            DaemonView::Up(snapshot) if snapshot.state == DaemonState::Processing => {
                Hero::Processing
            }
            DaemonView::Up(_) if self.setup_needed == Some(false) => Hero::Ready,
            _ => Hero::Checking,
        }
    }

    pub fn fix(&self) -> Option<Fix> {
        if self.service_busy.is_some() {
            return None;
        }
        match self.hero() {
            Hero::NotSetUp => Some(Fix::RunSetup),
            Hero::NotRunning => Some(Fix::StartVoisu),
            Hero::Failing { fix, .. } => fix,
            // Below any real problem or live Recording, a change that waits for
            // a restart offers one.
            Hero::Ready if !self.restart_pending.is_empty() => Some(Fix::RestartVoisu),
            _ => None,
        }
    }

    fn recording_seconds(&self) -> Option<u64> {
        self.recording_since_mono_ms
            .map(|since| self.now.mono_ms.saturating_sub(since) / 1_000)
    }

    pub fn engine(&self) -> Option<AsrMode> {
        if let DaemonView::Up(snapshot) = &self.daemon
            && let Some(pending) = snapshot.asr.as_ref().and_then(|asr| asr.pending)
        {
            return Some(pending);
        }
        self.settings.map(|settings| settings.engine)
    }

    /// `All 16 checks passed`, or `15 passed · 1 warning`. SKIP rows are checks
    /// that do not apply here, so they count for nothing.
    pub fn health(&self) -> Option<(String, Tone)> {
        let rows = self.doctor.as_ref()?;
        let count = |status| rows.iter().filter(|row| row.status == status).count();
        let (passed, warned, failed) = (
            count(ReadinessStatus::Pass),
            count(ReadinessStatus::Warn),
            count(ReadinessStatus::Fail),
        );
        if warned == 0 && failed == 0 {
            return Some((format!("All {passed} checks passed"), Tone::Success));
        }
        let mut parts = vec![format!("{passed} passed")];
        if failed > 0 {
            parts.push(format!("{failed} failed"));
        }
        if warned > 0 {
            parts.push(format!(
                "{warned} warning{}",
                if warned == 1 { "" } else { "s" }
            ));
        }
        let tone = if failed > 0 {
            Tone::Failure
        } else {
            Tone::Caution
        };
        Some((parts.join(" · "), tone))
    }

    /// The doctor list as lines: FAIL, then WARN, then PASS. A failure or warning
    /// shows all of its value and its action, since it is what the person came
    /// here to read; plain `voisu doctor` hides a warning's action.
    pub fn check_lines(&self) -> Vec<CheckLine> {
        let mut lines = Vec::new();
        for status in [
            ReadinessStatus::Fail,
            ReadinessStatus::Warn,
            ReadinessStatus::Pass,
        ] {
            for row in self
                .doctor
                .iter()
                .flatten()
                .filter(|row| row.status == status)
            {
                let value = row.value.clone().unwrap_or_default();
                if status == ReadinessStatus::Pass {
                    lines.push(CheckLine::Row {
                        status,
                        label: row.label.clone(),
                        value,
                    });
                    continue;
                }
                let width = self.size.0 as usize;
                let mut parts =
                    text::wrap(&value, width.saturating_sub(CHECK_VALUE_COLUMN + 1)).into_iter();
                lines.push(CheckLine::Row {
                    status,
                    label: row.label.clone(),
                    value: parts.next().unwrap_or_default(),
                });
                lines.extend(parts.map(CheckLine::More));
                if let Some(action) = &row.action {
                    lines.extend(
                        text::wrap(action, width.saturating_sub(CHECK_ACTION_COLUMN + 1))
                            .into_iter()
                            .map(CheckLine::Action),
                    );
                }
            }
        }
        lines
    }

    /// Rows the doctor list can use below the hero.
    pub fn checks_height(&self) -> usize {
        self.body_height().saturating_sub(HERO_HEIGHT)
    }

    /// The display value and tone of a settings row.
    pub fn setting_value(&self, row: SettingsRow) -> (String, Tone) {
        let plain = |text: String| (text, Tone::Plain);
        let loading = || ("Checking…".to_owned(), Tone::Plain);
        let (value, tone) = match row {
            SettingsRow::Engine => self
                .engine()
                .map_or_else(loading, |mode| plain(engine_label(mode).to_owned())),
            SettingsRow::Delivery => self.settings.map_or_else(loading, |settings| {
                plain(delivery_value(&settings).to_owned())
            }),
            SettingsRow::Writing => self.settings.map_or_else(loading, |settings| {
                plain(writing_label(settings.writing).to_owned())
            }),
            SettingsRow::Rendering => self.settings.map_or_else(loading, |settings| {
                plain(layout_label(settings.rendering).to_owned())
            }),
            SettingsRow::Tone => self.settings.map_or_else(loading, |settings| {
                plain(tone_label(settings.tone).to_owned())
            }),
            SettingsRow::OverlayPosition => self.settings.map_or_else(loading, |settings| {
                plain(overlay_position_label(settings.overlay_position).to_owned())
            }),
            SettingsRow::Deepgram => self.settings.map_or_else(loading, |settings| {
                plain(if settings.deepgram { "On" } else { "Off" }.to_owned())
            }),
            SettingsRow::LocalUnload => self.settings.map_or_else(loading, |settings| {
                plain(local_unload_label(settings.local_idle_unload))
            }),
            SettingsRow::LocalDevice => self.settings.map_or_else(loading, |settings| {
                plain(local_device_label(settings.local_device).to_owned())
            }),
            SettingsRow::LocalModel => match (self.settings, self.local_model_download) {
                (None, _) => loading(),
                (Some(settings), Some(tier)) => (
                    format!(
                        "{} · downloading {}",
                        local_model_label(settings.local_model),
                        tier.name()
                    ),
                    Tone::Caution,
                ),
                (Some(settings), None) => plain(local_model_label(settings.local_model).to_owned()),
            },
            SettingsRow::UpdateCheck => self.settings.map_or_else(loading, |settings| {
                plain(if settings.update_check { "On" } else { "Off" }.to_owned())
            }),
            SettingsRow::StarPrompt => self.settings.map_or_else(loading, |settings| {
                plain(if settings.star_prompt { "On" } else { "Off" }.to_owned())
            }),
            SettingsRow::CloudModel => self.settings.map_or_else(loading, |settings| {
                plain(settings.cloud_model.label().to_owned())
            }),
            SettingsRow::NarilabsKey => self.key_value(Provider::Narilabs),
            SettingsRow::GroqKey => self.key_value(Provider::Groq),
            SettingsRow::DeepgramKey => self.key_value(Provider::Deepgram),
            SettingsRow::TriggerKey => match (&self.shortcut, &self.daemon) {
                (Some(value), _) => plain(value.clone()),
                (None, _) if self.daemon_down() => plain("Unknown until Voisu runs".to_owned()),
                (None, _) => loading(),
            },
            SettingsRow::RunSetup | SettingsRow::Star => plain(String::new()),
        };
        if self.restart_pending.contains(&row) && self.settings.is_some() {
            return (format!("{value} · after restart"), Tone::Caution);
        }
        (value, tone)
    }

    /// A line about what a row's value means here and now, under its
    /// description. Only Local model has one: the model that runs, the GPU
    /// hint, and the warning for Accurate on the CPU.
    pub fn setting_note(&self, row: SettingsRow) -> Option<(String, Tone)> {
        if let (SettingsRow::CloudModel, Some(Prompt::InstantKey(_, failure))) = (row, &self.prompt)
        {
            return Some(match failure {
                Some(failure) => (failure.key_check_message().to_owned(), Tone::Failure),
                None => (voisu_core::INSTANT_KEY_PROMPT.to_owned(), Tone::Caution),
            });
        }
        if row != SettingsRow::LocalModel {
            return None;
        }
        let (tier, on_gpu, installed) = self.local_model_runs()?;
        if installed != Some(tier) {
            // With `local_device = auto` the GPU is only probed when a download
            // is agreed, so name neither GPU nor CPU before then.
            let settings = self.settings?;
            let unprobed = settings.local_device == crate::config::LocalDevice::Auto;
            let runs = installed
                .map(|other| {
                    let label = if unprobed {
                        other.title()
                    } else {
                        other.label(on_gpu)
                    };
                    format!("; {label} runs")
                })
                .unwrap_or_default();
            let wanted = if unprobed && settings.local_model == crate::config::LocalModel::Auto {
                "The model auto picks (Accurate with a GPU, Fast without)".to_owned()
            } else {
                tier.title()
            };
            return Some((
                format!("{wanted} is not installed{runs}. Pick it to download it."),
                Tone::Caution,
            ));
        }
        let runs = format!("Runs {}.", tier.label(on_gpu));
        Some(if on_gpu {
            (
                format!("{runs} {}.", crate::local_model::ACCURATE_ON_GPU_HINT),
                Tone::Plain,
            )
        } else if tier == LocalTier::Accurate {
            (
                format!("{runs} {}", crate::local_model::ACCURATE_ON_CPU_WARNING),
                Tone::Caution,
            )
        } else {
            (runs, Tone::Plain)
        })
    }

    /// The tier the Local model setting resolves to, whether it runs on a
    /// GPU, and the tier installed now.
    fn local_model_runs(&self) -> Option<(LocalTier, bool, Option<LocalTier>)> {
        let settings = self.settings?;
        let on_gpu = crate::local_model::runs_on_gpu(settings.local_device);
        Some((
            LocalTier::resolve(settings.local_model, on_gpu),
            on_gpu,
            settings.installed_tier,
        ))
    }

    /// Home's Engine row: `Local · Fast (small.en, CPU)` once the daemon
    /// says which Local model it has ready, else the Engine alone.
    pub fn engine_value(&self) -> Option<String> {
        let mode = self.engine()?;
        let identity = match &self.daemon {
            DaemonView::Up(snapshot) if mode == AsrMode::Local => snapshot
                .asr
                .as_ref()
                .and_then(|asr| crate::local_status::model_identity(&asr.local_readiness)),
            _ => None,
        };
        Some(match identity {
            Some(identity) => format!("{} · {identity}", engine_label(mode)),
            None => engine_label(mode).to_owned(),
        })
    }

    fn key_value(&self, provider: Provider) -> (String, Tone) {
        if self.key_in_check == Some(provider) {
            return ("Checking…".to_owned(), Tone::Plain);
        }
        let Some(rows) = &self.doctor else {
            return ("Checking…".to_owned(), Tone::Plain);
        };
        let label = format!("{} key", provider.cli_label());
        let Some(row) = rows
            .iter()
            .find(|row| row.label.eq_ignore_ascii_case(&label))
        else {
            return ("Not checked".to_owned(), Tone::Plain);
        };
        let tone = match row.status {
            ReadinessStatus::Pass => Tone::Success,
            ReadinessStatus::Warn => Tone::Caution,
            ReadinessStatus::Fail => Tone::Failure,
            ReadinessStatus::Skip => Tone::Plain,
        };
        (key_word(row.value.as_deref().unwrap_or("unknown")), tone)
    }

    /// The transcript pane's text for the selected record, wrapped to `width`.
    pub fn detail_lines(&self, width: usize) -> Vec<String> {
        let Some(item) = self.selected_record() else {
            return Vec::new();
        };
        match (&item.transcript, &item.failure) {
            (Some(transcript), _) => text::wrap(transcript, width),
            (None, Some(failure)) => text::wrap(failure, width),
            (None, None) => Vec::new(),
        }
    }

    pub fn selected_record(&self) -> Option<&HistoryItem> {
        self.history.as_ref()?.get(self.history_selected)
    }

    /// Rows for the record list and for the transcript pane. The pane also has
    /// a blank line above it and the provider line below it.
    pub fn history_split(&self) -> (usize, usize) {
        let body = self.body_height();
        let list = (body / 3).max(3);
        (list, body.saturating_sub(list + 2))
    }

    /// Width of the transcript pane, inside the left margin.
    pub fn detail_width(&self) -> usize {
        (self.size.0 as usize).saturating_sub(4)
    }

    fn max_detail_scroll(&self) -> usize {
        let (_, pane) = self.history_split();
        self.detail_lines(self.detail_width())
            .len()
            .saturating_sub(pane)
    }

    fn show(&mut self, kind: Tone, text: impl Into<String>) {
        self.toast = Some(Toast {
            kind,
            text: text.into(),
            until_mono_ms: self.now.mono_ms + TOAST_MS,
        });
        self.dirty = true;
    }

    fn request_doctor(&mut self, effects: &mut Vec<Effect>) {
        if self.doctor_in_flight {
            self.doctor_stale = true;
        } else {
            self.doctor_in_flight = true;
            effects.push(Effect::Job(Job::Doctor));
        }
    }

    fn apply_refresh(&mut self, refresh: &[Refresh], effects: &mut Vec<Effect>) {
        for item in refresh {
            match item {
                Refresh::Settings => effects.push(Effect::Job(Job::LoadSettings)),
                Refresh::Doctor => self.request_doctor(effects),
                Refresh::Dictionary => effects.push(Effect::Job(Job::LoadDictionary)),
                Refresh::Shortcut => effects.push(Effect::Job(Job::LoadShortcut)),
                Refresh::PendingRestart(row) => {
                    if !self.restart_pending.contains(row) {
                        self.restart_pending.push(*row);
                    }
                }
            }
        }
    }

    fn on_status(&mut self, poll: StatusPoll, effects: &mut Vec<Effect>) {
        self.failed_polls = if poll == StatusPoll::Failed {
            self.failed_polls.saturating_add(1)
        } else {
            0
        };
        let next = match poll {
            StatusPoll::Up(snapshot) => DaemonView::Up(snapshot),
            StatusPoll::Unavailable => DaemonView::Unavailable,
            StatusPoll::Mismatch => DaemonView::Unreadable,
            // One slow reply, as a busy daemon can give mid-Recording, changes
            // nothing; only a daemon that keeps failing to answer is shown.
            StatusPoll::Failed if self.failed_polls < FAILED_POLLS_UNREADABLE => return,
            StatusPoll::Failed => DaemonView::Unreadable,
        };
        if next == self.daemon {
            return;
        }
        let was_active = self.daemon_active();
        let was_known = self.daemon != DaemonView::Unknown;
        let was_up = matches!(self.daemon, DaemonView::Up(_));
        let was_stopped = self.daemon == DaemonView::Unavailable;
        self.daemon = next;
        self.dirty = true;
        let is_up = matches!(self.daemon, DaemonView::Up(_));
        let active = self.daemon_active();

        if was_active && !active {
            self.guard_until_mono_ms = self.now.mono_ms + GUARD_AFTER_MS;
            effects.push(Effect::Job(Job::LoadHistory));
        }
        let recording =
            matches!(&self.daemon, DaemonView::Up(s) if s.state == DaemonState::Recording);
        if !recording {
            self.recording_since_mono_ms = None;
        } else if self.recording_since_mono_ms.is_none() {
            self.recording_since_mono_ms = Some(self.now.mono_ms);
        }
        if was_up != is_up {
            // A daemon seen stopped and back has read every setting afresh. One
            // that was only unreadable may simply have been slow.
            if is_up && was_stopped {
                self.restart_pending.clear();
            }
            if is_up {
                effects.push(Effect::Job(Job::LoadHistory));
                effects.push(Effect::Job(Job::LoadShortcut));
            } else {
                self.shortcut = None;
            }
            // The first poll answers what the startup doctor run is already
            // asking, so only a real change of availability runs it again.
            if was_known {
                self.request_doctor(effects);
            }
        }
    }

    fn on_reply(&mut self, reply: Reply, effects: &mut Vec<Effect>) {
        match reply {
            Reply::Setup(event) => self.on_setup_event(event, effects),
            Reply::Status(poll) => self.on_status(poll, effects),
            Reply::SetupNeeded(needed) => {
                self.dirty |= self.setup_needed != Some(needed);
                self.setup_needed = Some(needed);
                // A first run with nothing set up opens on setup, once.
                if needed && !self.setup_auto_opened && self.setup.is_none() {
                    self.setup_auto_opened = true;
                    self.start_setup(effects);
                }
            }
            Reply::Doctor(rows) => {
                self.dirty |= self.doctor.as_ref() != Some(&rows);
                self.doctor = Some(rows);
                self.doctor_in_flight = false;
                if std::mem::take(&mut self.doctor_stale) {
                    self.request_doctor(effects);
                }
            }
            Reply::Settings(settings) => {
                if self.settings.is_some_and(|old| {
                    old.cloud_model != settings.cloud_model
                        && settings.cloud_model == crate::config::CloudModel::Instant
                }) {
                    self.mark_nari_fixed();
                }
                self.dirty |= self.settings != Some(settings);
                self.settings = Some(settings);
            }
            Reply::Shortcut(value) => {
                self.dirty |= self.shortcut != value;
                self.shortcut = value;
            }
            Reply::UpdateAvailable(version) => {
                self.dirty |= self.update_available != version;
                self.update_available = version;
            }
            Reply::History(Ok(items)) => {
                if self.history.as_ref() != Some(&items) || self.history_error.is_some() {
                    self.dirty = true;
                    self.history_selected =
                        self.history_selected.min(items.len().saturating_sub(1));
                    self.detail_scroll = 0;
                    self.history = Some(items);
                    self.history_error = None;
                }
            }
            Reply::History(Err(message)) => {
                self.dirty |= self.history_error.as_deref() != Some(&message);
                self.history_error = Some(message);
            }
            Reply::Dictionary(Ok(terms)) => {
                if self.terms.as_ref() != Some(&terms) || self.terms_error.is_some() {
                    self.dirty = true;
                    self.term_selected = self.term_selected.min(terms.len().saturating_sub(1));
                    self.terms = Some(terms);
                    self.terms_error = None;
                }
            }
            Reply::Dictionary(Err(message)) => {
                self.dirty |= self.terms_error.as_deref() != Some(&message);
                self.terms_error = Some(message);
            }
            Reply::Applied {
                kind,
                text,
                refresh,
            } => {
                self.show(kind, text);
                self.apply_refresh(refresh, effects);
            }
            Reply::KeyChecked { kind, text } => {
                if kind == Tone::Success && self.key_in_check == Some(Provider::Narilabs) {
                    self.mark_nari_fixed();
                }
                self.key_in_check = None;
                self.show(kind, text);
                self.request_doctor(effects);
            }
            Reply::InstantNeedsKey(failure) => {
                if self.prompt.is_none() {
                    self.prompt = Some(Prompt::InstantKey(PromptText::default(), failure));
                }
                self.toast = None;
                self.dirty = true;
            }
            Reply::LocalModelConsent {
                model,
                download,
                text,
            } => {
                if let Some(tier) = self.local_model_download {
                    self.show(
                        Tone::Caution,
                        format!("{} is still downloading.", tier.title()),
                    );
                } else if self.prompt.is_some() {
                    self.show(
                        Tone::Caution,
                        format!(
                            "{} needs a download; pick it again to agree.",
                            download.tier.title()
                        ),
                    );
                } else {
                    self.prompt = Some(Prompt::ConfirmDownload {
                        model,
                        download,
                        text,
                    });
                    self.dirty = true;
                }
            }
            Reply::LocalModelDone { kind, text } => {
                self.local_model_download = None;
                self.show(kind, text);
                self.apply_refresh(&[Refresh::Settings, Refresh::Doctor], effects);
            }
            Reply::ServiceDone { kind, text } => {
                self.service_busy = None;
                // A Start that found the daemon already running reloads nothing.
                if kind == Tone::Success && std::mem::take(&mut self.fresh_daemon_on_success) {
                    self.restart_pending.clear();
                }
                self.show(kind, text);
                self.request_doctor(effects);
            }
        }
    }

    fn set_tab(&mut self, tab: Tab, effects: &mut Vec<Effect>) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        self.dirty = true;
        match tab {
            Tab::Home => effects.push(Effect::Job(Job::LoadSettings)),
            Tab::History => effects.push(Effect::Job(Job::LoadHistory)),
            Tab::Dictionary => effects.push(Effect::Job(Job::LoadDictionary)),
            Tab::Settings => {
                effects.push(Effect::Job(Job::LoadSettings));
                effects.push(Effect::Job(Job::LoadShortcut));
            }
        }
    }

    fn on_key(&mut self, key: KeyEvent, effects: &mut Vec<Effect>) {
        let context = self.context();
        let on_setup = context.is_setup();
        match keys::action_for(&context, key) {
            Some(action) if on_setup && action != Action::Quit => {
                if let Some(setup) = &mut self.setup {
                    let outcome = setup.act(action);
                    self.on_setup_outcome(outcome, effects);
                }
            }
            Some(action) => self.apply(action, effects),
            None if on_setup => {
                if let Some(setup) = &mut self.setup {
                    setup.type_key(key);
                    self.dirty = true;
                }
            }
            None if matches!(context, Context::AddTermPrompt | Context::KeyPrompt) => {
                self.edit_prompt(key);
            }
            None => {}
        }
    }

    fn apply(&mut self, action: Action, effects: &mut Vec<Effect>) {
        let quit_armed = std::mem::take(&mut self.quit_armed);
        match action {
            Action::Quit => match self.local_model_download {
                // Quitting stops the download; ask once so it is never by accident.
                Some(tier) if !quit_armed => {
                    self.quit_armed = true;
                    self.show(
                        Tone::Caution,
                        format!(
                            "{} is still downloading. Press q again to stop it; it resumes when you pick it again.",
                            tier.title()
                        ),
                    );
                }
                _ => self.should_quit = true,
            },
            Action::PrevTab => self.set_tab(self.tab.shifted(-1), effects),
            Action::NextTab => self.set_tab(self.tab.shifted(1), effects),
            Action::GoTab(tab) => self.set_tab(tab, effects),
            Action::Up => self.move_selection(-1),
            Action::Down => self.move_selection(1),
            Action::PageUp => self.scroll_detail(-1),
            Action::PageDown => self.scroll_detail(1),
            Action::Activate => self.activate(effects),
            Action::Restart => {
                if self.can_restart() {
                    self.start_service(ServiceVerb::Restart, effects);
                }
            }
            Action::ToggleChecks => {
                self.checks_open = !self.checks_open;
                self.checks_scroll = 0;
                self.dirty = true;
                if self.checks_open {
                    self.request_doctor(effects);
                }
            }
            Action::Copy => self.copy_selected(effects),
            Action::AddTerm => {
                self.prompt = Some(Prompt::AddTerm(PromptText::default()));
                self.dirty = true;
            }
            Action::AskRemove => {
                if let Some(term) = self
                    .terms
                    .as_ref()
                    .and_then(|terms| terms.get(self.term_selected))
                {
                    self.prompt = Some(Prompt::ConfirmRemove(term.clone()));
                    self.dirty = true;
                }
            }
            Action::OpenHelp => {
                self.overlay = true;
                self.dirty = true;
            }
            Action::Close => {
                self.prompt = None;
                self.overlay = false;
                self.dirty = true;
            }
            Action::Submit => self.submit_prompt(effects),
            // Bound only on the setup screens, which take their keys in `on_key`.
            Action::Keep | Action::PasteClipboard => {}
            Action::Star | Action::CloseStar => {
                if let Some(settings) = &mut self.settings {
                    settings.star_line = false;
                    self.dirty = true;
                    effects.push(Effect::Job(if action == Action::Star {
                        Job::Star
                    } else {
                        Job::CloseStar
                    }));
                }
            }
            Action::DismissNotice => self.dismiss_instant_notice(effects),
            Action::Confirm => match self.prompt.take() {
                Some(Prompt::ConfirmRemove(term)) => {
                    self.dirty = true;
                    effects.push(Effect::Job(Job::RemoveTerm(term)));
                }
                Some(Prompt::ConfirmDownload {
                    model, download, ..
                }) => {
                    let tier = download.tier;
                    self.local_model_download = Some(tier);
                    self.show(
                        Tone::Plain,
                        format!(
                            "Downloading {}… This can take several minutes.",
                            tier.title()
                        ),
                    );
                    effects.push(Effect::Job(Job::SetLocalModel {
                        model,
                        agreed: Some(download),
                    }));
                }
                other => self.prompt = other,
            },
        }
    }

    fn move_selection(&mut self, by: isize) {
        fn moved(value: usize, by: isize, limit: usize) -> usize {
            value.saturating_add_signed(by).min(limit)
        }
        if let Some(Prompt::Choice { row, picked }) = &mut self.prompt {
            *picked = moved(*picked, by, row.choices().len() - 1);
            self.dirty = true;
            return;
        }
        match self.tab {
            Tab::Home => {
                let limit = self
                    .check_lines()
                    .len()
                    .saturating_sub(self.checks_height());
                self.checks_scroll = moved(self.checks_scroll, by, limit);
            }
            Tab::History => {
                let limit = self
                    .history
                    .as_ref()
                    .map_or(0, |items| items.len().saturating_sub(1));
                let next = moved(self.history_selected, by, limit);
                if next != self.history_selected {
                    self.detail_scroll = 0;
                }
                self.history_selected = next;
            }
            Tab::Dictionary => {
                let limit = self
                    .terms
                    .as_ref()
                    .map_or(0, |terms| terms.len().saturating_sub(1));
                self.term_selected = moved(self.term_selected, by, limit);
            }
            Tab::Settings => {
                self.settings_selected =
                    moved(self.settings_selected, by, SettingsRow::ALL.len() - 1);
            }
        }
        self.dirty = true;
    }

    fn scroll_detail(&mut self, pages: isize) {
        let (_, pane) = self.history_split();
        let step = pane.max(1) as isize * pages;
        self.detail_scroll = self
            .detail_scroll
            .saturating_add_signed(step)
            .min(self.max_detail_scroll());
        self.dirty = true;
    }

    fn activate(&mut self, effects: &mut Vec<Effect>) {
        match self.tab {
            Tab::Home => match self.fix() {
                Some(Fix::RunSetup) => self.start_setup(effects),
                Some(Fix::StartVoisu) => self.start_service(ServiceVerb::Start, effects),
                Some(Fix::RestartVoisu) => self.start_service(ServiceVerb::Restart, effects),
                None => self.activate_notice(effects),
            },
            Tab::Settings => self.activate_setting(effects),
            Tab::History | Tab::Dictionary => {}
        }
    }

    /// `↵` on Home's notice line: the Instant introduction opens the Cloud
    /// model row and is answered for good; a failed Instant switches to
    /// Accurate, but only when its keys are stored.
    fn activate_notice(&mut self, effects: &mut Vec<Effect>) {
        use crate::config::CloudModel;
        match self.home_notice() {
            Some(HomeNotice::InstantIntro) => {
                self.dismiss_instant_notice(effects);
                self.set_tab(Tab::Settings, effects);
                self.settings_selected = SettingsRow::ALL
                    .iter()
                    .position(|row| *row == SettingsRow::CloudModel)
                    .unwrap_or(0);
            }
            Some(HomeNotice::Failure {
                can_switch: true, ..
            }) => {
                if let Some(settings) = &mut self.settings {
                    settings.cloud_model = CloudModel::Accurate;
                    self.dirty = true;
                    effects.push(Effect::Job(Job::SetCloudModel(CloudModel::Accurate)));
                }
            }
            _ => {}
        }
    }

    fn dismiss_instant_notice(&mut self, effects: &mut Vec<Effect>) {
        if let Some(settings) = &mut self.settings {
            settings.instant_notice = false;
            self.dirty = true;
            effects.push(Effect::Job(Job::DismissInstantNotice));
        }
    }

    fn start_service(&mut self, verb: ServiceVerb, effects: &mut Vec<Effect>) {
        self.service_busy = Some(verb);
        self.fresh_daemon_on_success =
            verb == ServiceVerb::Restart || !matches!(self.daemon, DaemonView::Up(_));
        self.dirty = true;
        effects.push(Effect::Job(Job::Service(verb)));
    }

    /// `↵` on a settings row. A row with values opens them inline, so one
    /// stray Enter never changes anything; On/Off rows flip at once.
    fn activate_setting(&mut self, effects: &mut Vec<Effect>) {
        let row = self.selected_setting();
        match row {
            SettingsRow::Engine
            | SettingsRow::Delivery
            | SettingsRow::Writing
            | SettingsRow::Rendering
            | SettingsRow::Tone
            | SettingsRow::OverlayPosition
            | SettingsRow::LocalUnload
            | SettingsRow::LocalDevice
            | SettingsRow::LocalModel => {
                let Some(picked) = self.current_choice(row) else {
                    return;
                };
                self.prompt = Some(Prompt::Choice { row, picked });
            }
            SettingsRow::Deepgram => {
                if let Some(settings) = &mut self.settings {
                    settings.deepgram = !settings.deepgram;
                    effects.push(Effect::Job(Job::SetDeepgram(settings.deepgram)));
                }
            }
            SettingsRow::UpdateCheck => {
                if let Some(settings) = &mut self.settings {
                    settings.update_check = !settings.update_check;
                    effects.push(Effect::Job(Job::SetUpdateCheck(settings.update_check)));
                }
            }
            SettingsRow::StarPrompt => {
                if let Some(settings) = &mut self.settings {
                    settings.star_prompt = !settings.star_prompt;
                    settings.star_line &= settings.star_prompt;
                    effects.push(Effect::Job(Job::SetStarPrompt(settings.star_prompt)));
                }
            }
            SettingsRow::GroqKey => {
                self.prompt = Some(Prompt::Key(Provider::Groq, PromptText::default()));
            }
            SettingsRow::DeepgramKey => {
                self.prompt = Some(Prompt::Key(Provider::Deepgram, PromptText::default()));
            }
            SettingsRow::CloudModel => self.toggle_cloud_model(effects),
            SettingsRow::NarilabsKey => {
                self.prompt = Some(Prompt::Key(Provider::Narilabs, PromptText::default()));
            }
            SettingsRow::TriggerKey => return,
            SettingsRow::RunSetup => self.start_setup(effects),
            SettingsRow::Star => {
                if let Some(settings) = &mut self.settings {
                    settings.star_line = false;
                }
                effects.push(Effect::Job(Job::Star));
            }
        }
        self.dirty = true;
    }

    /// `↵` on Cloud model toggles Accurate and Instant. Accurate commits at
    /// once. Instant commits only after a Nari Labs key passes a live check,
    /// so the row keeps showing Accurate until the worker says it switched.
    fn toggle_cloud_model(&mut self, effects: &mut Vec<Effect>) {
        use crate::config::CloudModel;
        let Some(settings) = &mut self.settings else {
            return;
        };
        match settings.cloud_model {
            CloudModel::Accurate => {
                self.show(Tone::Plain, "Checking your Nari Labs key…");
                effects.push(Effect::Job(Job::UseInstant));
            }
            CloudModel::Instant => {
                settings.cloud_model = CloudModel::Accurate;
                effects.push(Effect::Job(Job::SetCloudModel(CloudModel::Accurate)));
            }
        }
    }

    /// Which of `row.choices()` is in effect now, once it is known.
    pub fn current_choice(&self, row: SettingsRow) -> Option<usize> {
        let settings = self.settings?;
        Some(match row {
            SettingsRow::Engine => position(&ENGINES, self.engine()?),
            SettingsRow::Delivery => position(&DELIVERIES, settings.delivery),
            SettingsRow::Writing => position(&WRITINGS, settings.writing),
            SettingsRow::Rendering => position(&LAYOUTS, settings.rendering),
            SettingsRow::Tone => position(&TONES, settings.tone),
            SettingsRow::OverlayPosition => OVERLAY_MOVE,
            // A hand-set value opens on the default, Never.
            SettingsRow::LocalUnload => LOCAL_UNLOADS
                .iter()
                .position(|after| *after == settings.local_idle_unload)
                .unwrap_or(0),
            SettingsRow::LocalDevice => position(&LOCAL_DEVICES, settings.local_device),
            SettingsRow::LocalModel => position(&LOCAL_MODELS, settings.local_model),
            _ => return None,
        })
    }

    /// The value to mark as in effect. A legacy Delivery has none: either choice
    /// is a real change, because it replaces the old value.
    pub fn choice_in_effect(&self, row: SettingsRow) -> Option<usize> {
        if row == SettingsRow::Delivery && self.settings.is_some_and(|s| s.legacy_delivery) {
            return None;
        }
        // Overlay's choices are actions; neither is a value in effect.
        if row == SettingsRow::OverlayPosition {
            return None;
        }
        // A hand-set Local unload (say 90 s) matches no choice.
        if row == SettingsRow::LocalUnload
            && self
                .settings
                .is_some_and(|s| !LOCAL_UNLOADS.contains(&s.local_idle_unload))
        {
            return None;
        }
        self.current_choice(row)
    }

    /// `↵` in an open choice. Picking the value already in effect changes
    /// nothing. The screen moves at once and the reload that follows confirms
    /// it, except Engine and Local model, which wait for the worker: Local
    /// and a model that is not installed need consent. Local model's value
    /// in effect is still worth picking while its tier is not installed.
    fn choose(&mut self, row: SettingsRow, picked: usize, effects: &mut Vec<Effect>) {
        if row == SettingsRow::LocalModel {
            if let Some(tier) = self.local_model_download {
                self.show(
                    Tone::Caution,
                    format!("{} is still downloading.", tier.title()),
                );
                return;
            }
            let missing = self
                .local_model_runs()
                .is_some_and(|(tier, _, installed)| installed != Some(tier));
            if self.choice_in_effect(row) == Some(picked) && !missing {
                return;
            }
            effects.push(Effect::Job(Job::SetLocalModel {
                model: LOCAL_MODELS[picked],
                agreed: None,
            }));
            return;
        }
        if self.choice_in_effect(row) == Some(picked) {
            return;
        }
        let daemon_says_local_ready = self.daemon_says_local_ready();
        let Some(settings) = &mut self.settings else {
            return;
        };
        let job = match row {
            SettingsRow::Engine => {
                let mode = ENGINES[picked];
                let local_ready = mode == AsrMode::Local && daemon_says_local_ready;
                Job::SetEngine { mode, local_ready }
            }
            SettingsRow::Delivery => {
                settings.delivery = DELIVERIES[picked];
                settings.legacy_delivery = false;
                Job::SetDelivery(settings.delivery)
            }
            SettingsRow::Writing => {
                settings.writing = WRITINGS[picked];
                Job::SetWriting(settings.writing)
            }
            SettingsRow::Rendering => {
                settings.rendering = LAYOUTS[picked];
                Job::SetRendering(settings.rendering)
            }
            SettingsRow::Tone => {
                settings.tone = TONES[picked];
                Job::SetTone(settings.tone)
            }
            SettingsRow::OverlayPosition if picked == OVERLAY_MOVE => Job::MoveOverlay,
            SettingsRow::OverlayPosition => {
                settings.overlay_position = crate::config::OverlayPosition::DEFAULT;
                Job::SetOverlayPosition(settings.overlay_position)
            }
            SettingsRow::LocalUnload => {
                settings.local_idle_unload = LOCAL_UNLOADS[picked];
                Job::SetLocalIdleUnload(settings.local_idle_unload)
            }
            SettingsRow::LocalDevice => {
                settings.local_device = LOCAL_DEVICES[picked];
                Job::SetLocalDevice(settings.local_device)
            }
            _ => return,
        };
        effects.push(Effect::Job(job));
    }

    fn daemon_says_local_ready(&self) -> bool {
        matches!(
            &self.daemon,
            DaemonView::Up(snapshot)
                if snapshot.asr.as_ref().is_some_and(|asr| asr.local_readiness.is_ready())
        )
    }

    fn copy_selected(&mut self, effects: &mut Vec<Effect>) {
        match self.selected_record().map(|item| item.transcript.clone()) {
            Some(Some(transcript)) => effects.push(Effect::Job(Job::Copy(transcript))),
            Some(None) => self.show(Tone::Caution, "This Recording has no Transcript to copy."),
            None => {}
        }
    }

    fn edit_prompt(&mut self, key: KeyEvent) {
        let (Some(Prompt::AddTerm(text))
        | Some(Prompt::Key(_, text))
        | Some(Prompt::InstantKey(text, _))) = &mut self.prompt
        else {
            return;
        };
        if text.edit(key) {
            self.dirty = true;
        }
    }

    fn submit_prompt(&mut self, effects: &mut Vec<Effect>) {
        match self.prompt.take() {
            Some(Prompt::AddTerm(text)) => {
                let term = text.0.trim();
                if !term.is_empty() {
                    effects.push(Effect::Job(Job::AddTerm(term.to_owned())));
                }
            }
            Some(Prompt::Key(provider, text)) => {
                // The value goes straight into a Credential and out of the
                // model; `text` is dropped when this arm ends.
                match Credential::new(text.0.trim().to_owned()) {
                    Ok(credential) => {
                        self.key_in_check = Some(provider);
                        effects.push(Effect::Job(Job::SaveKey {
                            provider,
                            credential,
                        }));
                    }
                    Err(_) => {
                        self.prompt = Some(Prompt::Key(provider, text));
                        self.show(Tone::Caution, "Enter a key, or press Esc to cancel.");
                    }
                }
            }
            Some(Prompt::InstantKey(text, failure)) => {
                match Credential::new(text.0.trim().to_owned()) {
                    Ok(credential) => {
                        self.key_in_check = Some(Provider::Narilabs);
                        effects.push(Effect::Job(Job::SaveInstantKey { credential }));
                    }
                    Err(_) => {
                        self.prompt = Some(Prompt::InstantKey(text, failure));
                        self.show(Tone::Caution, "Enter a key, or press Esc to cancel.");
                    }
                }
            }
            Some(Prompt::Choice { row, picked }) => self.choose(row, picked, effects),
            other => self.prompt = other,
        }
        self.dirty = true;
    }

    /// Bracketed paste is discarded: pasted text must never act as keystrokes.
    /// A masked key prompt is the one exception, because a key that cannot be
    /// pasted cannot realistically be entered.
    fn on_paste(&mut self, pasted: String, effects: &mut Vec<Effect>) {
        if matches!(self.context(), Context::SetupKey { .. }) {
            let outcome = match &mut self.setup {
                Some(setup) => setup.paste(&pasted),
                None => return,
            };
            self.on_setup_outcome(outcome, effects);
            return;
        }
        if self.context() != Context::KeyPrompt {
            return;
        }
        let (Some(Prompt::Key(_, text)) | Some(Prompt::InstantKey(text, _))) = &mut self.prompt
        else {
            return;
        };
        text.paste(&pasted);
        self.dirty = true;
    }

    /// Opens the setup screens over the tabs. `run` starts the flow itself.
    fn start_setup(&mut self, effects: &mut Vec<Effect>) {
        self.setup = Some(SetupState::starting());
        self.prompt = None;
        self.overlay = false;
        self.dirty = true;
        effects.push(Effect::StartSetup);
    }

    /// `voisu setup` opens straight on the setup screens; until the flow says
    /// otherwise, quitting means it did not finish.
    pub fn start_setup_from_cli(&mut self) -> Vec<Effect> {
        self.setup_exit = Some(SETUP_INCOMPLETE);
        let mut effects = Vec::new();
        self.start_setup(&mut effects);
        effects
    }

    fn on_setup_outcome(&mut self, outcome: Outcome, effects: &mut Vec<Effect>) {
        self.dirty = true;
        match outcome {
            Outcome::Stay => {}
            Outcome::Answer(answer) => effects.push(Effect::Setup(answer)),
            Outcome::Close => {
                let completed = self.setup.as_ref().and_then(|setup| setup.code) == Some(0);
                self.close_setup(completed, effects);
            }
        }
    }

    /// Ends the Home notice for every failure recorded before now, whether or
    /// not the history has loaded.
    fn mark_nari_fixed(&mut self) {
        self.nari_fixed_ms = self.now.wall_ms;
    }

    /// Back to the tabs, with everything setup may have changed read afresh.
    fn close_setup(&mut self, completed: bool, effects: &mut Vec<Effect>) {
        self.setup = None;
        if completed {
            self.mark_nari_fixed();
            self.show(Tone::Success, "Setup finished.");
        } else {
            self.show(Tone::Caution, "Setup didn't finish.");
        }
        self.setup_needed = None;
        effects.push(Effect::Job(Job::LoadSettings));
        effects.push(Effect::Job(Job::LoadShortcut));
        self.request_doctor(effects);
    }

    fn on_setup_event(&mut self, event: SetupEvent, effects: &mut Vec<Effect>) {
        let Some(setup) = &mut self.setup else {
            return;
        };
        self.dirty = true;
        let landed = setup.on_event(event, self.now.mono_ms);
        // Bare `voisu` was opened by no script, so only `voisu setup` reports.
        if let Landed::Finished { code } | Landed::Gone { code } = landed
            && self.setup_exit.is_some()
        {
            self.setup_exit = Some(code);
        }
        if let Landed::Gone { code } = landed {
            self.close_setup(code == 0, effects);
        }
    }
}

/// Rows the hero uses at the top of Home, including its trailing blank line.
pub const HERO_HEIGHT: usize = 3;
/// Where a check's value and its action start, for lines that wrap.
pub const CHECK_VALUE_COLUMN: usize = 27;
pub const CHECK_ACTION_COLUMN: usize = 11;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CheckLine {
    Row {
        status: ReadinessStatus,
        label: String,
        value: String,
    },
    /// A long value's next line.
    More(String),
    Action(String),
}

/// The Trigger Key's display value from the daemon's `shortcut` answer.
pub fn trigger_key_value(message: &str) -> String {
    match message.strip_prefix("Trigger Key: ") {
        Some(description) => text::clean_line(description),
        None => "Not bound".to_owned(),
    }
}

/// Consent is never bypassed: Local is reachable only when the daemon says it
/// is Ready or the user has already made a Consented Install.
pub fn local_switch_allowed(daemon_says_ready: bool, consented_install: bool) -> bool {
    daemon_says_ready || consented_install
}

/// Changes `app` for one message and says what should happen next.
pub fn update(app: &mut App, msg: Msg, now: Now) -> Vec<Effect> {
    let mut effects = Vec::new();
    let before = std::mem::replace(&mut app.now, now);
    match msg {
        Msg::Key(key) => app.on_key(key, &mut effects),
        Msg::Paste(pasted) => app.on_paste(pasted, &mut effects),
        Msg::Resize(width, height) => {
            app.size = (width, height);
            app.dirty = true;
        }
        Msg::Tick => {}
        Msg::Reply(reply) => app.on_reply(reply, &mut effects),
    }
    if app
        .toast
        .as_ref()
        .is_some_and(|toast| now.mono_ms >= toast.until_mono_ms)
    {
        app.toast = None;
        app.dirty = true;
    }
    // What time alone changes on screen: the Recording timer, the guard
    // lapsing, "48s ago", and the minute.
    let face = |time: Now| {
        (
            app.recording_since_mono_ms
                .map(|since| time.mono_ms.saturating_sub(since) / 1_000),
            time.mono_ms < app.guard_until_mono_ms,
            app.history
                .as_ref()
                .and_then(|items| items.first())
                .map(|item| crate::history_view::relative_time(time.wall_ms, item.recorded_at_ms)),
            time.wall_ms / 60_000,
        )
    };
    app.dirty |= face(before) != face(now);
    effects
}

#[cfg(test)]
pub(super) mod test_support {
    use super::*;
    use voisu_core::{AsrModeStatus, LocalReadiness};

    pub fn at(mono_ms: u64) -> Now {
        Now {
            mono_ms,
            wall_ms: 1_000_000_000_000 + mono_ms,
        }
    }

    pub fn snapshot(state: DaemonState) -> DaemonSnapshot {
        DaemonSnapshot { state, asr: None }
    }

    pub fn snapshot_with_local(local_ready: bool) -> DaemonSnapshot {
        DaemonSnapshot {
            state: DaemonState::Idle,
            asr: Some(AsrModeStatus {
                pending: Some(AsrMode::Cloud),
                active: Some(AsrMode::Cloud),
                revision: Some(1),
                local_readiness: if local_ready {
                    LocalReadiness::Ready {
                        model_identity: None,
                    }
                } else {
                    LocalReadiness::Absent
                },
                admission_error: None,
                audio_retention: None,
                local_path_clean: None,
            }),
        }
    }

    pub fn row(label: &str, value: &str, status: ReadinessStatus) -> DoctorRow {
        DoctorRow {
            label: label.to_owned(),
            value: Some(value.to_owned()),
            status,
            action: None,
            detail: String::new(),
            note: None,
            fix: None,
        }
    }

    pub fn healthy_rows() -> Vec<DoctorRow> {
        (0..14)
            .map(|index| row(&format!("Check {index}"), "ok", ReadinessStatus::Pass))
            .chain([
                row("Groq key", "valid", ReadinessStatus::Pass),
                row("Deepgram key", "unreachable", ReadinessStatus::Warn),
            ])
            .collect()
    }

    pub fn settings() -> SettingsSnapshot {
        SettingsSnapshot {
            engine: AsrMode::Cloud,
            delivery: DeliveryMode::Paste,
            legacy_delivery: false,
            writing: WritingMode::Smart,
            rendering: RenderingPolicy::Adaptive,
            tone: WritingTone::Formal,
            deepgram: true,
            cloud_model: crate::config::CloudModel::Accurate,
            local_idle_unload: crate::config::DEFAULT_LOCAL_IDLE_UNLOAD,
            local_device: crate::config::LocalDevice::Auto,
            local_model: crate::config::LocalModel::Auto,
            overlay_position: crate::config::OverlayPosition::DEFAULT,
            installed_tier: Some(crate::local_model::LocalTier::Accurate),
            update_check: true,
            star_prompt: true,
            star_line: false,
            instant_notice: false,
            accurate_keys: false,
        }
    }

    /// A settled app: daemon up and idle, Setup done, settings and doctor loaded.
    pub fn ready_app() -> App {
        let mut app = App::new((80, 24), at(0));
        let _ = app.start();
        for reply in [
            Reply::Status(StatusPoll::Up(snapshot(DaemonState::Idle))),
            Reply::SetupNeeded(false),
            Reply::Doctor(healthy_rows()),
            Reply::Settings(settings()),
            Reply::Shortcut(Some("Not bound".to_owned())),
            Reply::History(Ok(Vec::new())),
            Reply::Dictionary(Ok(Vec::new())),
        ] {
            let _ = update(&mut app, Msg::Reply(reply), at(0));
        }
        app
    }

    /// Selects `row` on the Settings tab, wherever its section puts it.
    pub fn select(app: &mut App, row: SettingsRow) {
        app.settings_selected = SettingsRow::ALL
            .iter()
            .position(|candidate| *candidate == row)
            .expect("every row is in ALL");
    }

    pub fn press(app: &mut App, code: KeyCode, mono_ms: u64) -> Vec<Effect> {
        update(
            app,
            Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)),
            at(mono_ms),
        )
    }

    pub fn type_text(app: &mut App, text: &str, mono_ms: u64) {
        for ch in text.chars() {
            let _ = press(app, KeyCode::Char(ch), mono_ms);
        }
    }

    pub fn item(transcript: Option<&str>, failure: Option<&str>) -> HistoryItem {
        HistoryItem {
            recorded_at_ms: 1_000_000_000_000,
            transcript: transcript.map(str::to_owned),
            failure: failure.map(str::to_owned),
            providers: "Groq 300ms".to_owned(),
            nari_failure: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    fn set_status(app: &mut App, state: DaemonState, mono_ms: u64) -> Vec<Effect> {
        update(
            app,
            Msg::Reply(Reply::Status(StatusPoll::Up(snapshot(state)))),
            at(mono_ms),
        )
    }

    fn ctrl_c() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
    }

    // --- Trap 1: dictating into the interface ---------------------------------

    #[test]
    fn while_dictating_every_key_but_ctrl_c_is_ignored() {
        for state in [DaemonState::Recording, DaemonState::Processing] {
            let mut app = ready_app();
            let _ = press(&mut app, KeyCode::Char('2'), 0); // Settings
            let _ = set_status(&mut app, state, 10);
            for code in [
                KeyCode::Char('q'),
                KeyCode::Char('d'),
                KeyCode::Char('4'),
                KeyCode::Char('?'),
                KeyCode::Tab,
                KeyCode::Enter,
                KeyCode::Esc,
                KeyCode::Down,
            ] {
                let effects = press(&mut app, code, 20);
                assert!(effects.is_empty(), "{code:?} produced {effects:?}");
            }
            assert!(!app.should_quit);
            assert_eq!(app.tab, Tab::Settings);
            assert_eq!(app.settings_selected, 0);
            assert!(!app.overlay);

            let _ = update(&mut app, Msg::Key(ctrl_c()), at(30));
            assert!(app.should_quit);
        }
    }

    #[test]
    fn the_guard_outlives_the_recording_by_one_second() {
        let mut app = ready_app();
        let _ = set_status(&mut app, DaemonState::Processing, 100);
        let _ = set_status(&mut app, DaemonState::Idle, 5_000);

        let _ = press(&mut app, KeyCode::Char('q'), 5_999);
        assert!(!app.should_quit, "a dictated q landed inside the guard");

        let _ = press(&mut app, KeyCode::Char('q'), 6_000);
        assert!(app.should_quit, "keys work again one second after");
    }

    #[test]
    fn the_guard_survives_a_status_poll_that_fails_mid_recording() {
        let mut app = ready_app();
        let _ = set_status(&mut app, DaemonState::Recording, 0);
        let _ = update(
            &mut app,
            Msg::Reply(Reply::Status(StatusPoll::Failed)),
            at(500),
        );
        assert!(app.guarded());
        let _ = press(&mut app, KeyCode::Char('q'), 600);
        assert!(!app.should_quit);
    }

    #[test]
    fn a_daemon_that_dies_mid_recording_still_gets_the_trailing_guard() {
        let mut app = ready_app();
        let _ = set_status(&mut app, DaemonState::Recording, 0);
        let _ = update(
            &mut app,
            Msg::Reply(Reply::Status(StatusPoll::Unavailable)),
            at(500),
        );
        assert!(app.guarded());
        let _ = press(&mut app, KeyCode::Char('q'), 1_000);
        assert!(!app.should_quit);
        let _ = press(&mut app, KeyCode::Char('q'), 1_500);
        assert!(app.should_quit);
    }

    fn poll(app: &mut App, poll: StatusPoll, mono_ms: u64) -> Vec<Effect> {
        update(app, Msg::Reply(Reply::Status(poll)), at(mono_ms))
    }

    #[test]
    fn one_failed_poll_keeps_what_was_last_seen() {
        let mut app = ready_app();
        let _ = poll(&mut app, StatusPoll::Failed, 500);
        assert_eq!(app.daemon, DaemonView::Up(snapshot(DaemonState::Idle)));
        assert_eq!(app.hero(), Hero::Ready);
    }

    #[test]
    fn a_daemon_that_keeps_failing_to_answer_keeps_the_guard_on() {
        let mut app = ready_app();
        for mono_ms in [500, 1_000, 1_500] {
            let _ = poll(&mut app, StatusPoll::Failed, mono_ms);
        }
        assert!(app.guarded(), "it may still be dictating");
        assert!(press(&mut app, KeyCode::Enter, 1_600).is_empty());
        let _ = press(&mut app, KeyCode::Char('q'), 1_600);
        assert!(!app.should_quit, "a dictated q quit");
    }

    #[test]
    fn a_daemon_that_keeps_failing_to_answer_asks_for_a_restart() {
        let mut app = ready_app();
        for mono_ms in [500, 1_000] {
            let _ = poll(&mut app, StatusPoll::Failed, mono_ms);
        }
        assert_eq!(app.hero(), Hero::Ready, "two slow replies are not a fault");
        let _ = poll(&mut app, StatusPoll::Failed, 1_500);
        assert_eq!(app.hero(), Hero::NeedsRestart);
        // A good reply in between starts the count again.
        let _ = poll(&mut app, StatusPoll::Up(snapshot(DaemonState::Idle)), 2_000);
        for mono_ms in [2_500, 3_000] {
            let _ = poll(&mut app, StatusPoll::Failed, mono_ms);
        }
        assert_eq!(app.hero(), Hero::Ready);
    }

    #[test]
    fn a_protocol_mismatch_asks_for_a_restart_at_once_and_stays_guarded() {
        let mut app = ready_app();
        let _ = poll(&mut app, StatusPoll::Mismatch, 500);
        assert_eq!(app.hero(), Hero::NeedsRestart);
        assert!(app.guarded(), "the old daemon may still be dictating");
        assert_eq!(app.fix(), None, "a dictated newline must not be the fix");
        for code in [KeyCode::Char('q'), KeyCode::Enter, KeyCode::Char('2')] {
            assert!(press(&mut app, code, 600).is_empty(), "{code:?}");
        }
        assert!(!app.should_quit);
        assert_eq!(app.tab, Tab::Home);

        let ctrl_r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
        let effects = update(&mut app, Msg::Key(ctrl_r), at(700));
        assert!(matches!(
            &effects[..],
            [Effect::Job(Job::Service(ServiceVerb::Restart))]
        ));
        assert!(
            update(&mut app, Msg::Key(ctrl_r), at(800)).is_empty(),
            "one restart at a time"
        );
    }

    #[test]
    fn dictation_cannot_type_into_an_open_prompt() {
        let mut app = ready_app();
        let _ = press(&mut app, KeyCode::Char('3'), 0);
        let _ = press(&mut app, KeyCode::Char('a'), 0);
        let _ = set_status(&mut app, DaemonState::Processing, 10);
        type_text(&mut app, "dictated", 20);
        let _ = update(&mut app, Msg::Paste("pasted".to_owned()), at(20));
        let Some(Prompt::AddTerm(text)) = &app.prompt else {
            panic!("prompt closed");
        };
        assert_eq!(text.as_str(), "");
    }

    #[test]
    fn paste_is_discarded_everywhere_but_an_open_key_prompt() {
        let mut app = ready_app();
        let _ = press(&mut app, KeyCode::Char('3'), 0);
        let effects = update(&mut app, Msg::Paste("qqq\n4".to_owned()), at(0));
        assert!(effects.is_empty());
        assert_eq!(app.tab, Tab::Dictionary);
        assert!(!app.should_quit);

        let _ = press(&mut app, KeyCode::Char('a'), 0);
        let _ = update(&mut app, Msg::Paste("term".to_owned()), at(0));
        let Some(Prompt::AddTerm(text)) = &app.prompt else {
            panic!("prompt closed");
        };
        assert_eq!(text.as_str(), "", "a dictionary prompt discards paste");
    }

    #[test]
    fn a_key_prompt_accepts_paste_and_stops_at_a_line_break() {
        let mut app = ready_app();
        app.tab = Tab::Settings;
        select(&mut app, SettingsRow::GroqKey);
        let _ = press(&mut app, KeyCode::Enter, 0);
        let _ = update(&mut app, Msg::Paste("gsk_abc\nextra".to_owned()), at(0));
        let Some(Prompt::Key(Provider::Groq, text)) = &app.prompt else {
            panic!("no key prompt");
        };
        assert_eq!(text.as_str(), "gsk_abc");
    }

    // --- Home hero -------------------------------------------------------------

    #[test]
    fn hero_priority_runs_setup_daemon_failure_activity_ready() {
        let mut app = ready_app();
        assert_eq!(app.hero(), Hero::Ready);

        let _ = set_status(&mut app, DaemonState::Recording, 0);
        assert_eq!(app.hero(), Hero::Recording { seconds: 0 });
        let _ = set_status(&mut app, DaemonState::Processing, 0);
        assert_eq!(app.hero(), Hero::Processing);

        let mut failing = row("Microphone", "absent", ReadinessStatus::Fail);
        failing.action = Some("voisu service restart".to_owned());
        failing.fix = Some(Fix::RestartVoisu);
        let mut rows = healthy_rows();
        rows.push(failing);
        let _ = update(&mut app, Msg::Reply(Reply::Doctor(rows)), at(0));
        assert!(
            matches!(app.hero(), Hero::Failing { label, fix: Some(Fix::RestartVoisu), .. } if label == "Microphone")
        );

        let _ = update(
            &mut app,
            Msg::Reply(Reply::Status(StatusPoll::Unavailable)),
            at(0),
        );
        assert_eq!(app.hero(), Hero::NotRunning);
        assert_eq!(app.fix(), Some(Fix::StartVoisu));

        let _ = update(&mut app, Msg::Reply(Reply::SetupNeeded(true)), at(0));
        assert_eq!(app.hero(), Hero::NotSetUp);
        assert_eq!(app.fix(), Some(Fix::RunSetup));

        let _ = poll(&mut app, StatusPoll::Mismatch, 0);
        assert_eq!(
            app.hero(),
            Hero::NeedsRestart,
            "it outranks every other problem"
        );
    }

    fn deepgram_turned_off(app: &mut App) {
        app.tab = Tab::Settings;
        select(app, SettingsRow::Deepgram);
        let _ = press(app, KeyCode::Enter, 0);
        let _ = update(
            app,
            Msg::Reply(Reply::Applied {
                kind: Tone::Success,
                text: "Deepgram turned off. Restart Voisu to apply.".to_owned(),
                refresh: &[Refresh::PendingRestart(SettingsRow::Deepgram)],
            }),
            at(0),
        );
    }

    #[test]
    fn the_update_check_row_flips_on_enter_and_needs_no_restart() {
        let mut app = ready_app();
        app.tab = Tab::Settings;
        select(&mut app, SettingsRow::UpdateCheck);
        assert_eq!(app.setting_value(SettingsRow::UpdateCheck).0, "On");
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(matches!(
            &effects[..],
            [Effect::Job(Job::SetUpdateCheck(false))]
        ));
        let _ = update(
            &mut app,
            Msg::Reply(Reply::Applied {
                kind: Tone::Success,
                text: "Update check turned off. Voisu won't check by itself.".to_owned(),
                refresh: &[Refresh::Settings],
            }),
            at(0),
        );
        assert_eq!(
            app.setting_value(SettingsRow::UpdateCheck),
            ("Off".to_owned(), Tone::Plain)
        );
        assert!(app.restart_pending.is_empty());
    }

    fn with_star_line() -> App {
        let mut app = ready_app();
        let _ = update(
            &mut app,
            Msg::Reply(Reply::Settings(SettingsSnapshot {
                star_line: true,
                ..settings()
            })),
            at(0),
        );
        app
    }

    #[test]
    fn s_on_home_stars_and_x_closes_both_hiding_the_line() {
        let mut app = with_star_line();
        assert!(app.star_line());
        let effects = press(&mut app, KeyCode::Char('s'), 0);
        assert!(
            matches!(&effects[..], [Effect::Job(Job::Star)]),
            "{effects:?}"
        );
        assert!(!app.star_line());
        assert!(press(&mut app, KeyCode::Char('s'), 0).is_empty());

        // Closing is not "don't ask again": the setting stays on.
        let mut app = with_star_line();
        let effects = press(&mut app, KeyCode::Char('x'), 0);
        assert!(
            matches!(&effects[..], [Effect::Job(Job::CloseStar)]),
            "{effects:?}"
        );
        assert!(!app.star_line());
        assert_eq!(app.setting_value(SettingsRow::StarPrompt).0, "On");
    }

    fn on_row(row: SettingsRow, star_prompt: bool) -> App {
        let mut app = ready_app();
        let _ = update(
            &mut app,
            Msg::Reply(Reply::Settings(SettingsSnapshot {
                star_prompt,
                ..settings()
            })),
            at(0),
        );
        app.tab = Tab::Settings;
        select(&mut app, row);
        app
    }

    #[test]
    fn the_star_row_opens_github_whatever_the_setting_says() {
        for star_prompt in [true, false] {
            let mut app = on_row(SettingsRow::Star, star_prompt);
            assert_eq!(
                SettingsRow::Star.description(),
                "Voisu is free and built by one student. A star helps others find it."
            );
            let effects = press(&mut app, KeyCode::Enter, 0);
            assert!(
                matches!(&effects[..], [Effect::Job(Job::Star)]),
                "{effects:?}"
            );
        }
    }

    #[test]
    fn without_the_line_s_and_x_do_nothing_on_home() {
        let mut app = ready_app();
        assert!(!app.star_line());
        assert!(press(&mut app, KeyCode::Char('s'), 0).is_empty());
        assert!(press(&mut app, KeyCode::Char('x'), 0).is_empty());
    }

    #[test]
    fn turning_the_star_prompt_row_off_hides_the_line() {
        let mut app = with_star_line();
        app.tab = Tab::Settings;
        select(&mut app, SettingsRow::StarPrompt);
        assert_eq!(app.setting_value(SettingsRow::StarPrompt).0, "On");
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(matches!(
            &effects[..],
            [Effect::Job(Job::SetStarPrompt(false))]
        ));
        assert!(!app.star_line());
    }

    #[test]
    fn a_setting_read_at_start_stays_marked_until_a_restart() {
        let mut app = ready_app();
        deepgram_turned_off(&mut app);
        // Long after the toast has gone.
        let _ = update(&mut app, Msg::Tick, at(60_000));
        assert_eq!(
            app.setting_value(SettingsRow::Deepgram),
            ("Off · after restart".to_owned(), Tone::Caution)
        );
        assert!(matches!(
            app.context(),
            Context::Settings { restart: true, .. }
        ));
        let effects = press(&mut app, KeyCode::Char('r'), 60_000);
        assert!(matches!(
            &effects[..],
            [Effect::Job(Job::Service(ServiceVerb::Restart))]
        ));
        let _ = update(
            &mut app,
            Msg::Reply(Reply::ServiceDone {
                kind: Tone::Success,
                text: "Voisu restarted.".to_owned(),
            }),
            at(61_000),
        );
        assert!(app.restart_pending.is_empty());
        assert_eq!(app.setting_value(SettingsRow::Deepgram).0, "Off");
    }

    #[test]
    fn a_keys_check_result_reads_in_the_same_plain_words_as_setup() {
        // These are the values `voisu doctor` puts on a key row.
        for (doctor_value, word) in [
            ("valid", "Works"),
            ("invalid", "Rejected"),
            ("too many requests, try later", "Busy, try again soon"),
            ("out of credit", "Out of free use"),
            ("unreachable", "Can't reach it"),
        ] {
            let mut app = ready_app();
            let rows = vec![row("Groq key", doctor_value, ReadinessStatus::Warn)];
            let _ = update(&mut app, Msg::Reply(Reply::Doctor(rows)), at(0));
            assert_eq!(app.setting_value(SettingsRow::GroqKey).0, word);
        }
    }

    #[test]
    fn a_failed_restart_keeps_the_mark() {
        let mut app = ready_app();
        deepgram_turned_off(&mut app);
        let _ = update(
            &mut app,
            Msg::Reply(Reply::ServiceDone {
                kind: Tone::Failure,
                text: "Voisu didn't restart.".to_owned(),
            }),
            at(0),
        );
        assert_eq!(app.restart_pending, [SettingsRow::Deepgram]);
    }

    fn service_done(app: &mut App, text: &str) {
        let _ = update(
            app,
            Msg::Reply(Reply::ServiceDone {
                kind: Tone::Success,
                text: text.to_owned(),
            }),
            at(0),
        );
    }

    #[test]
    fn a_start_that_found_voisu_running_keeps_the_mark() {
        let mut app = ready_app();
        deepgram_turned_off(&mut app);
        app.tab = Tab::Home;
        let mut failing = row("Overlay", "stopped", ReadinessStatus::Fail);
        failing.fix = Some(Fix::StartVoisu);
        let _ = update(&mut app, Msg::Reply(Reply::Doctor(vec![failing])), at(0));
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(matches!(
            &effects[..],
            [Effect::Job(Job::Service(ServiceVerb::Start))]
        ));
        service_done(&mut app, "Voisu started.");
        assert_eq!(
            app.restart_pending,
            [SettingsRow::Deepgram],
            "the running daemon still holds the old value"
        );
    }

    #[test]
    fn a_start_of_a_stopped_voisu_clears_the_mark() {
        let mut app = ready_app();
        deepgram_turned_off(&mut app);
        app.tab = Tab::Home;
        let _ = poll(&mut app, StatusPoll::Unavailable, 0);
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(matches!(
            &effects[..],
            [Effect::Job(Job::Service(ServiceVerb::Start))]
        ));
        service_done(&mut app, "Voisu started.");
        assert!(app.restart_pending.is_empty());
    }

    #[test]
    fn a_daemon_seen_going_down_and_back_clears_the_mark() {
        let mut app = ready_app();
        deepgram_turned_off(&mut app);
        for mono_ms in [100, 200, 300] {
            let _ = poll(&mut app, StatusPoll::Failed, mono_ms);
        }
        let _ = poll(&mut app, StatusPoll::Up(snapshot(DaemonState::Idle)), 400);
        assert!(!app.restart_pending.is_empty(), "slow is not restarted");
        let _ = poll(&mut app, StatusPoll::Unavailable, 500);
        assert!(!app.restart_pending.is_empty());
        let _ = poll(&mut app, StatusPoll::Up(snapshot(DaemonState::Idle)), 1_000);
        assert!(app.restart_pending.is_empty());
    }

    #[test]
    fn home_offers_the_pending_restart_below_real_problems_and_recordings() {
        let mut app = ready_app();
        deepgram_turned_off(&mut app);
        app.tab = Tab::Home;
        assert_eq!(app.hero(), Hero::Ready);
        assert_eq!(app.fix(), Some(Fix::RestartVoisu));

        let _ = set_status(&mut app, DaemonState::Recording, 0);
        assert_eq!(app.fix(), None);
        assert!(
            press(&mut app, KeyCode::Char('r'), 0).is_empty(),
            "normal guard rules apply"
        );
        let _ = set_status(&mut app, DaemonState::Idle, 0);

        let mut failing = row("Microphone", "absent", ReadinessStatus::Fail);
        failing.fix = Some(Fix::RunSetup);
        let _ = update(&mut app, Msg::Reply(Reply::Doctor(vec![failing])), at(0));
        assert_eq!(app.fix(), Some(Fix::RunSetup), "a real failure outranks it");

        let _ = update(&mut app, Msg::Reply(Reply::Doctor(healthy_rows())), at(0));
        let effects = press(&mut app, KeyCode::Enter, 5_000);
        assert!(matches!(
            &effects[..],
            [Effect::Job(Job::Service(ServiceVerb::Restart))]
        ));
    }

    #[test]
    fn a_warning_does_not_take_over_home() {
        let app = ready_app();
        assert_eq!(app.hero(), Hero::Ready);
        let (health, tone) = app.health().expect("doctor loaded");
        assert_eq!(health, "15 passed · 1 warning");
        assert_eq!(tone, Tone::Caution);
    }

    #[test]
    fn health_reads_all_passed_and_ignores_checks_that_do_not_apply() {
        let mut app = ready_app();
        let mut rows: Vec<_> = (0..16)
            .map(|index| row(&format!("C{index}"), "ok", ReadinessStatus::Pass))
            .collect();
        rows.push(row("Skipped", "n/a", ReadinessStatus::Skip));
        let _ = update(&mut app, Msg::Reply(Reply::Doctor(rows)), at(0));
        assert_eq!(app.health().expect("loaded").0, "All 16 checks passed");
    }

    #[test]
    fn hero_waits_while_nothing_is_known_yet() {
        let app = App::new((80, 24), at(0));
        assert_eq!(app.hero(), Hero::Checking);
    }

    #[test]
    fn enter_on_home_performs_the_one_fix() {
        let mut app = ready_app();
        let _ = update(
            &mut app,
            Msg::Reply(Reply::Status(StatusPoll::Unavailable)),
            at(0),
        );
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(matches!(
            effects.as_slice(),
            [Effect::Job(Job::Service(ServiceVerb::Start))]
        ));
        assert_eq!(app.service_busy, Some(ServiceVerb::Start));
        assert!(
            press(&mut app, KeyCode::Enter, 0).is_empty(),
            "one at a time"
        );

        let _ = update(&mut app, Msg::Reply(Reply::SetupNeeded(true)), at(0));
        app.setup = None; // left the setup that opened by itself
        let _ = update(
            &mut app,
            Msg::Reply(Reply::ServiceDone {
                kind: Tone::Success,
                text: "Voisu started.".to_owned(),
            }),
            at(0),
        );
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(matches!(effects.as_slice(), [Effect::StartSetup]));
        assert!(app.setup.is_some());
    }

    #[test]
    fn enter_on_a_healthy_home_does_nothing() {
        let mut app = ready_app();
        assert!(press(&mut app, KeyCode::Enter, 0).is_empty());
    }

    #[test]
    fn a_failure_with_no_typed_fix_offers_no_key_however_it_reads() {
        let mut app = ready_app();
        let mut failing = row("Groq key", "invalid", ReadinessStatus::Fail);
        failing.action = Some("voisu service restart".to_owned());
        let _ = update(&mut app, Msg::Reply(Reply::Doctor(vec![failing])), at(0));
        assert!(matches!(app.hero(), Hero::Failing { fix: None, .. }));
        assert_eq!(app.fix(), None);
    }

    #[test]
    fn check_lines_order_failures_first_with_their_action_beneath() {
        let mut app = ready_app();
        let mut failing = row("Socket", "missing", ReadinessStatus::Fail);
        failing.action = Some("voisu service start".to_owned());
        let rows = vec![
            row("Pass me", "ok", ReadinessStatus::Pass),
            row("Warn me", "hm", ReadinessStatus::Warn),
            failing,
            row("Skip me", "n/a", ReadinessStatus::Skip),
        ];
        let _ = update(&mut app, Msg::Reply(Reply::Doctor(rows)), at(0));
        let labels: Vec<String> = app
            .check_lines()
            .iter()
            .map(|line| match line {
                CheckLine::Row { label, .. } => label.clone(),
                CheckLine::Action(action) => format!("-> {action}"),
                CheckLine::More(more) => format!("+ {more}"),
            })
            .collect();
        assert_eq!(
            labels,
            ["Socket", "-> voisu service start", "Warn me", "Pass me"]
        );
    }

    #[test]
    fn a_warning_shows_all_of_its_value_and_its_action() {
        let mut app = ready_app();
        let mut warning = row(
            "Delivery",
            "No paste shortcut found in your Hyprland config. Your words stay on the clipboard.",
            ReadinessStatus::Warn,
        );
        warning.action =
            Some("add a paste shortcut to your Hyprland config, or run voisu delivery copy".into());
        let _ = update(&mut app, Msg::Reply(Reply::Doctor(vec![warning])), at(0));
        assert_eq!(app.hero(), Hero::Ready, "a warning doesn't take over Home");
        assert_eq!(app.fix(), None, "and offers nothing to run");
        let shown = app
            .check_lines()
            .iter()
            .map(|line| match line {
                CheckLine::Row { value, .. } => value.clone(),
                CheckLine::More(text) | CheckLine::Action(text) => text.clone(),
            })
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            shown,
            "No paste shortcut found in your Hyprland config. Your words stay on the \
             clipboard. add a paste shortcut to your Hyprland config, or run voisu delivery copy"
        );
    }

    #[test]
    fn a_desktop_that_could_not_be_checked_is_a_warning_not_a_failure() {
        let mut app = ready_app();
        let unknown = row(
            "Delivery",
            "couldn't check whether this desktop allows pasting",
            ReadinessStatus::Warn,
        );
        let _ = update(&mut app, Msg::Reply(Reply::Doctor(vec![unknown])), at(0));
        assert_eq!(app.hero(), Hero::Ready);
        assert_eq!(
            app.health(),
            Some(("0 passed · 1 warning".to_owned(), Tone::Caution))
        );
    }

    #[test]
    fn a_legacy_delivery_is_never_stated_as_paste_or_copy() {
        let mut app = ready_app();
        let legacy = SettingsSnapshot {
            legacy_delivery: true,
            ..settings()
        };
        let _ = update(&mut app, Msg::Reply(Reply::Settings(legacy)), at(0));
        assert_eq!(delivery_value(&legacy), "Paste if it can, else Copy");
        assert_eq!(
            app.setting_value(SettingsRow::Delivery).0,
            "Paste if it can, else Copy"
        );
        assert_eq!(app.choice_in_effect(SettingsRow::Delivery), None);

        // Even the value the picker starts on is a real choice: it replaces the
        // old setting with an explicit one.
        let start = app.current_choice(SettingsRow::Delivery).expect("loaded");
        let mut effects = Vec::new();
        app.choose(SettingsRow::Delivery, start, &mut effects);
        assert!(matches!(
            effects.as_slice(),
            [Effect::Job(Job::SetDelivery(DeliveryMode::Paste))]
        ));
        assert_eq!(app.choice_in_effect(SettingsRow::Delivery), Some(start));
    }

    // --- Doctor coalescing ------------------------------------------------------

    #[test]
    fn doctor_requests_coalesce_while_one_runs() {
        let mut app = App::new((80, 24), at(0));
        let first = app.start();
        assert_eq!(
            first
                .iter()
                .filter(|effect| matches!(effect, Effect::Job(Job::Doctor)))
                .count(),
            1
        );
        // Two more reasons to re-run arrive while the first is out.
        let _ = press(&mut app, KeyCode::Char('d'), 0);
        let _ = press(&mut app, KeyCode::Char('d'), 0);
        let _ = press(&mut app, KeyCode::Char('d'), 0);
        let effects = update(&mut app, Msg::Reply(Reply::Doctor(Vec::new())), at(0));
        assert!(matches!(effects.as_slice(), [Effect::Job(Job::Doctor)]));
        let effects = update(&mut app, Msg::Reply(Reply::Doctor(Vec::new())), at(0));
        assert!(effects.is_empty());
    }

    // --- Update notice ----------------------------------------------------------

    #[test]
    fn the_update_check_runs_once_per_session_at_start() {
        let mut app = App::new((80, 24), at(0));
        let effects = app.start();
        assert_eq!(
            effects
                .iter()
                .filter(|effect| matches!(effect, Effect::Job(Job::CheckUpdate)))
                .count(),
            1
        );
        let mut app = ready_app();
        let _ = press(&mut app, KeyCode::Char('2'), 0);
        let effects = press(&mut app, KeyCode::Char('1'), 0);
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, Effect::Job(Job::CheckUpdate)))
        );
    }

    #[test]
    fn a_newer_release_is_kept_and_redrawn() {
        let mut app = ready_app();
        let _ = app.take_dirty();
        let _ = update(
            &mut app,
            Msg::Reply(Reply::UpdateAvailable(Some("0.75.0".to_owned()))),
            at(0),
        );
        assert_eq!(app.update_available.as_deref(), Some("0.75.0"));
        assert!(app.take_dirty());
        let _ = update(
            &mut app,
            Msg::Reply(Reply::UpdateAvailable(Some("0.75.0".to_owned()))),
            at(0),
        );
        assert!(!app.take_dirty(), "the same answer redrew");
    }

    #[test]
    fn the_first_poll_does_not_repeat_the_startup_doctor_run() {
        let mut app = App::new((80, 24), at(0));
        let _ = app.start();
        let _ = update(&mut app, Msg::Reply(Reply::Doctor(Vec::new())), at(0));
        let effects = update(
            &mut app,
            Msg::Reply(Reply::Status(StatusPoll::Up(snapshot(DaemonState::Idle)))),
            at(0),
        );
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, Effect::Job(Job::Doctor)))
        );
    }

    #[test]
    fn losing_and_regaining_the_daemon_reruns_the_doctor() {
        let mut app = ready_app();
        let effects = update(
            &mut app,
            Msg::Reply(Reply::Status(StatusPoll::Unavailable)),
            at(0),
        );
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::Job(Job::Doctor)))
        );
    }

    // --- Redraw only on change --------------------------------------------------

    #[test]
    fn an_unchanged_status_poll_does_not_redraw() {
        let mut app = ready_app();
        let _ = update(&mut app, Msg::Tick, at(0));
        assert!(app.take_dirty());
        for mono_ms in [500, 1_000, 1_500, 2_000] {
            let _ = update(
                &mut app,
                Msg::Reply(Reply::Status(StatusPoll::Up(snapshot(DaemonState::Idle)))),
                at(mono_ms),
            );
            assert!(!app.take_dirty(), "redraw at {mono_ms}");
        }
    }

    #[test]
    fn idle_ticks_do_not_redraw_until_the_minute_turns() {
        let mut app = ready_app();
        let _ = update(&mut app, Msg::Tick, at(0));
        assert!(app.take_dirty());
        // The wall clock in `at` turns a minute once within this span, and that
        // is the only redraw an idle screen with no history owes.
        let mut redraws = 0;
        for mono_ms in (100..60_000).step_by(100) {
            let _ = update(&mut app, Msg::Tick, at(mono_ms));
            redraws += u32::from(app.take_dirty());
        }
        assert!(redraws <= 1, "{redraws} redraws in an idle minute");
    }

    #[test]
    fn a_recording_redraws_once_a_second_for_its_timer() {
        let mut app = ready_app();
        let _ = set_status(&mut app, DaemonState::Recording, 0);
        let _ = app.take_dirty();
        let mut redraws = 0;
        for mono_ms in (100..=2_000).step_by(100) {
            let _ = update(&mut app, Msg::Tick, at(mono_ms));
            redraws += u32::from(app.take_dirty());
        }
        assert_eq!(redraws, 2);
        assert_eq!(app.hero(), Hero::Recording { seconds: 2 });
    }

    #[test]
    fn toasts_expire_and_their_expiry_redraws() {
        let mut app = ready_app();
        let _ = update(
            &mut app,
            Msg::Reply(Reply::Applied {
                kind: Tone::Success,
                text: "Done.".to_owned(),
                refresh: &[],
            }),
            at(0),
        );
        assert!(app.toast.is_some());
        let _ = app.take_dirty();
        let _ = update(&mut app, Msg::Tick, at(TOAST_MS - 1));
        assert!(app.toast.is_some());
        assert!(!app.take_dirty());
        let _ = update(&mut app, Msg::Tick, at(TOAST_MS));
        assert!(app.toast.is_none());
        assert!(app.take_dirty());
    }

    // --- Navigation -------------------------------------------------------------

    #[test]
    fn every_tab_key_reaches_its_tab() {
        let mut app = ready_app();
        let _ = press(&mut app, KeyCode::Right, 0);
        assert_eq!(app.tab, Tab::Settings);
        let _ = press(&mut app, KeyCode::Tab, 0);
        assert_eq!(app.tab, Tab::Dictionary);
        let _ = press(&mut app, KeyCode::Char('l'), 0);
        assert_eq!(app.tab, Tab::History);
        let _ = press(&mut app, KeyCode::Right, 0);
        assert_eq!(app.tab, Tab::Home, "wraps");
        let _ = press(&mut app, KeyCode::Left, 0);
        assert_eq!(app.tab, Tab::History, "wraps back");
        let _ = press(&mut app, KeyCode::Char('h'), 0);
        assert_eq!(app.tab, Tab::Dictionary);
        let _ = press(&mut app, KeyCode::BackTab, 0);
        assert_eq!(app.tab, Tab::Settings);
        let _ = press(&mut app, KeyCode::Char('1'), 0);
        assert_eq!(app.tab, Tab::Home);
        let _ = press(&mut app, KeyCode::Char('2'), 0);
        assert_eq!(app.tab, Tab::Settings);
    }

    #[test]
    fn escape_closes_things_but_never_quits() {
        let mut app = ready_app();
        let _ = press(&mut app, KeyCode::Esc, 0);
        assert!(!app.should_quit);
        let _ = press(&mut app, KeyCode::Char('?'), 0);
        assert!(app.overlay);
        let _ = press(&mut app, KeyCode::Esc, 0);
        assert!(!app.overlay);
        assert!(!app.should_quit);
    }

    #[test]
    fn q_quits_from_a_tab_but_types_inside_a_prompt() {
        let mut app = ready_app();
        let _ = press(&mut app, KeyCode::Char('3'), 0);
        let _ = press(&mut app, KeyCode::Char('a'), 0);
        let _ = press(&mut app, KeyCode::Char('q'), 0);
        assert!(!app.should_quit);
        let _ = press(&mut app, KeyCode::Esc, 0);
        let _ = press(&mut app, KeyCode::Char('q'), 0);
        assert!(app.should_quit);
    }

    #[test]
    fn a_too_small_screen_only_answers_to_quit() {
        let mut app = ready_app();
        let _ = update(&mut app, Msg::Resize(52, 14), at(0));
        let _ = press(&mut app, KeyCode::Char('4'), 0);
        let _ = press(&mut app, KeyCode::Char('?'), 0);
        assert_eq!(app.tab, Tab::Home);
        assert!(!app.overlay);
        let _ = press(&mut app, KeyCode::Char('q'), 0);
        assert!(app.should_quit);
    }

    // --- Settings ----------------------------------------------------------------

    #[test]
    fn enter_opens_the_choices_and_only_a_second_enter_changes_anything() {
        let mut app = ready_app();
        app.tab = Tab::Settings;
        select(&mut app, SettingsRow::Delivery);
        let current = app.current_choice(SettingsRow::Delivery).expect("loaded");

        assert!(press(&mut app, KeyCode::Enter, 0).is_empty());
        assert_eq!(app.context(), Context::ChoicePrompt);
        assert!(press(&mut app, KeyCode::Esc, 0).is_empty());
        assert!(app.prompt.is_none(), "Esc closes the choice unchanged");

        let _ = press(&mut app, KeyCode::Enter, 0);
        assert!(
            press(&mut app, KeyCode::Enter, 0).is_empty(),
            "the value in effect is no change"
        );
        assert!(app.prompt.is_none());

        let _ = press(&mut app, KeyCode::Enter, 0);
        let _ = press(&mut app, KeyCode::Down, 0);
        let effects = press(&mut app, KeyCode::Enter, 0);
        let expected = DELIVERIES[current + 1];
        assert!(
            matches!(effects.as_slice(), [Effect::Job(Job::SetDelivery(mode))] if *mode == expected)
        );
        assert_eq!(app.current_choice(SettingsRow::Delivery), Some(current + 1));
        assert!(app.prompt.is_none());
    }

    fn on_local_unload(after: Option<Duration>) -> App {
        let mut app = ready_app();
        let _ = update(
            &mut app,
            Msg::Reply(Reply::Settings(SettingsSnapshot {
                local_idle_unload: after,
                ..settings()
            })),
            at(0),
        );
        app.tab = Tab::Settings;
        select(&mut app, SettingsRow::LocalUnload);
        app
    }

    #[test]
    fn the_local_device_row_shows_and_picks_gpu_or_cpu() {
        let mut app = ready_app();
        app.tab = Tab::Settings;
        select(&mut app, SettingsRow::LocalDevice);
        assert_eq!(SettingsRow::LocalDevice.label(), "Local device");
        assert_eq!(
            app.setting_value(SettingsRow::LocalDevice),
            ("Auto".to_owned(), Tone::Plain)
        );
        assert!(press(&mut app, KeyCode::Enter, 0).is_empty());
        assert!(matches!(
            app.prompt,
            Some(Prompt::Choice {
                row: SettingsRow::LocalDevice,
                picked: 0
            })
        ));
        for _ in 0..2 {
            let _ = press(&mut app, KeyCode::Down, 0);
        }
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(
            matches!(
                effects.as_slice(),
                [Effect::Job(Job::SetLocalDevice(
                    crate::config::LocalDevice::Cpu
                ))]
            ),
            "{effects:?}"
        );
        assert_eq!(app.setting_value(SettingsRow::LocalDevice).0, "CPU");
        assert!(app.restart_pending.is_empty());
    }

    #[test]
    fn the_overlay_row_offers_move_and_reset_and_shows_default_or_custom() {
        use crate::config::OverlayPosition;
        let mut app = ready_app();
        app.tab = Tab::Settings;
        select(&mut app, SettingsRow::OverlayPosition);
        assert_eq!(SettingsRow::OverlayPosition.label(), "Overlay");
        let labels: Vec<_> = SettingsRow::OverlayPosition
            .choices()
            .iter()
            .map(|choice| choice.label)
            .collect();
        assert_eq!(labels, ["Move", "Reset"]);
        assert_eq!(
            app.setting_value(SettingsRow::OverlayPosition),
            ("Bottom centre".to_owned(), Tone::Plain)
        );
        assert_eq!(app.choice_in_effect(SettingsRow::OverlayPosition), None);

        // ↵ opens on Move, and ↵ again asks the worker for move mode.
        assert!(press(&mut app, KeyCode::Enter, 0).is_empty());
        assert!(matches!(
            app.prompt,
            Some(Prompt::Choice {
                row: SettingsRow::OverlayPosition,
                picked: 0
            })
        ));
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(
            matches!(effects.as_slice(), [Effect::Job(Job::MoveOverlay)]),
            "{effects:?}"
        );

        // A dragged spot reads as Custom; Reset puts the default back.
        app.settings.as_mut().unwrap().overlay_position =
            OverlayPosition::from_fractions(0.25, 0.1).unwrap();
        assert_eq!(app.setting_value(SettingsRow::OverlayPosition).0, "Custom");
        assert!(press(&mut app, KeyCode::Enter, 0).is_empty());
        let _ = press(&mut app, KeyCode::Down, 0);
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(
            matches!(
                effects.as_slice(),
                [Effect::Job(Job::SetOverlayPosition(position))]
                    if *position == OverlayPosition::DEFAULT
            ),
            "{effects:?}"
        );
        assert_eq!(
            app.setting_value(SettingsRow::OverlayPosition).0,
            "Bottom centre"
        );
        assert!(app.restart_pending.is_empty());
    }

    fn on_local_model_row() -> App {
        let mut app = ready_app();
        app.tab = Tab::Settings;
        select(&mut app, SettingsRow::LocalModel);
        app
    }

    fn reply(app: &mut App, reply: Reply) -> Vec<Effect> {
        update(app, Msg::Reply(reply), at(0))
    }

    #[test]
    fn the_local_model_row_downloads_a_missing_tier_only_after_yes() {
        use crate::config::LocalModel;
        use crate::local_model::LocalTier;
        let mut app = on_local_model_row();
        assert_eq!(SettingsRow::LocalModel.label(), "Local model");
        assert_eq!(
            app.setting_value(SettingsRow::LocalModel),
            ("Auto".to_owned(), Tone::Plain)
        );
        assert_eq!(
            app.setting_note(SettingsRow::LocalModel),
            Some((
                "Runs Accurate (distil-large-v3.5, GPU). Accurate recommended on your GPU."
                    .to_owned(),
                Tone::Plain
            ))
        );

        // Picking Fast asks the worker what it needs; nothing moves yet.
        let _ = press(&mut app, KeyCode::Enter, 0);
        for _ in 0..2 {
            let _ = press(&mut app, KeyCode::Down, 0);
        }
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(
            matches!(
                effects.as_slice(),
                [Effect::Job(Job::SetLocalModel {
                    model: LocalModel::Fast,
                    agreed: None
                })]
            ),
            "{effects:?}"
        );
        assert_eq!(app.setting_value(SettingsRow::LocalModel).0, "Auto");

        let fast = AgreedDownload {
            tier: LocalTier::Fast,
            device: SetupDevice::Gpu,
        };
        let consent = || Reply::LocalModelConsent {
            model: LocalModel::Fast,
            download: fast,
            text: "Download Fast (small.en), 252.6 MiB? y/n".to_owned(),
        };
        let _ = reply(&mut app, consent());
        assert_eq!(app.context(), Context::ConfirmPrompt { yes: "download" });
        assert!(press(&mut app, KeyCode::Char('n'), 0).is_empty());
        assert!(app.prompt.is_none(), "n downloads nothing");

        let _ = reply(&mut app, consent());
        let effects = press(&mut app, KeyCode::Char('y'), 0);
        assert!(
            matches!(
                effects.as_slice(),
                [Effect::Job(Job::SetLocalModel {
                    model: LocalModel::Fast,
                    agreed: Some(agreed)
                })] if *agreed == fast
            ),
            "{effects:?}"
        );
        assert!(
            Job::SetLocalModel {
                model: LocalModel::Fast,
                agreed: None
            }
            .is_slow()
        );
        assert_eq!(
            app.setting_value(SettingsRow::LocalModel),
            ("Auto · downloading Fast".to_owned(), Tone::Caution)
        );
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.text.starts_with("Downloading Fast (small.en)")),
            "{:?}",
            app.toast
        );

        // A second pick while the download runs starts nothing.
        let _ = press(&mut app, KeyCode::Enter, 0);
        let _ = press(&mut app, KeyCode::Up, 0);
        assert!(press(&mut app, KeyCode::Enter, 0).is_empty());

        // Quitting mid-download takes a second q; anything between disarms it.
        let _ = press(&mut app, KeyCode::Char('q'), 0);
        assert!(!app.should_quit, "one q never stops a download");
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.kind == Tone::Caution
                    && toast
                        .text
                        .starts_with("Fast (small.en) is still downloading. Press q again")),
            "{:?}",
            app.toast
        );
        let _ = press(&mut app, KeyCode::Down, 0);
        let _ = press(&mut app, KeyCode::Char('q'), 0);
        assert!(!app.should_quit, "another key disarms the second q");
        let _ = press(&mut app, KeyCode::Char('q'), 0);
        assert!(app.should_quit, "q twice in a row quits");
        app.should_quit = false;

        let effects = reply(
            &mut app,
            Reply::LocalModelDone {
                kind: Tone::Success,
                text:
                    "Voisu switches to Fast (small.en) once it is idle, from your next Recording."
                        .to_owned(),
            },
        );
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::Job(Job::LoadSettings))),
            "{effects:?}"
        );
        assert_eq!(app.setting_value(SettingsRow::LocalModel).0, "Auto");
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.kind == Tone::Success)
        );

        // Once nothing downloads, q quits at once.
        let _ = press(&mut app, KeyCode::Char('q'), 0);
        assert!(app.should_quit);
    }

    #[test]
    fn a_consent_that_arrives_over_another_prompt_says_so() {
        use crate::config::LocalModel;
        let mut app = on_local_model_row();
        let consent = |model, tier| Reply::LocalModelConsent {
            model,
            download: AgreedDownload {
                tier,
                device: SetupDevice::Cpu,
            },
            text: "Download? y/n".to_owned(),
        };
        let _ = reply(&mut app, consent(LocalModel::Fast, LocalTier::Fast));
        assert!(matches!(app.prompt, Some(Prompt::ConfirmDownload { .. })));

        let _ = reply(&mut app, consent(LocalModel::Accurate, LocalTier::Accurate));
        assert!(
            matches!(
                app.prompt,
                Some(Prompt::ConfirmDownload {
                    model: LocalModel::Fast,
                    ..
                })
            ),
            "the open prompt stays"
        );
        assert!(
            app.toast.as_ref().is_some_and(|toast| toast.text
                == "Accurate (distil-large-v3.5) needs a download; pick it again to agree."),
            "{:?}",
            app.toast
        );
    }

    #[test]
    fn the_local_model_note_warns_for_accurate_on_the_cpu_and_names_a_missing_tier() {
        use crate::config::{LocalDevice, LocalModel};
        let mut app = on_local_model_row();
        let mut settings = settings();
        settings.local_device = LocalDevice::Cpu;
        settings.local_model = LocalModel::Accurate;
        let _ = reply(&mut app, Reply::Settings(settings));
        assert_eq!(
            app.setting_note(SettingsRow::LocalModel),
            Some((
                "Runs Accurate (distil-large-v3.5, CPU). Accurate is much slower on the CPU; Fast is recommended without a GPU."
                    .to_owned(),
                Tone::Caution
            ))
        );

        // Auto on the CPU is Fast, which is not installed: picking Auto again
        // asks, because the value in effect is not what runs.
        settings.local_model = LocalModel::Auto;
        let _ = reply(&mut app, Reply::Settings(settings));
        assert_eq!(
            app.setting_note(SettingsRow::LocalModel),
            Some((
                "Fast (small.en) is not installed; Accurate (distil-large-v3.5, CPU) runs. Pick it to download it."
                    .to_owned(),
                Tone::Caution
            ))
        );
        let _ = press(&mut app, KeyCode::Enter, 0);
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(
            matches!(
                effects.as_slice(),
                [Effect::Job(Job::SetLocalModel {
                    model: LocalModel::Auto,
                    agreed: None
                })]
            ),
            "{effects:?}"
        );

        settings.installed_tier = None;
        let _ = reply(&mut app, Reply::Settings(settings));
        assert_eq!(
            app.setting_note(SettingsRow::LocalModel).map(|note| note.0),
            Some("Fast (small.en) is not installed. Pick it to download it.".to_owned())
        );
        assert_eq!(app.setting_note(SettingsRow::LocalDevice), None);

        // With the device on auto the GPU is unprobed until a download, so the
        // note claims neither GPU nor CPU.
        settings.local_device = LocalDevice::Auto;
        let _ = reply(&mut app, Reply::Settings(settings));
        assert_eq!(
            app.setting_note(SettingsRow::LocalModel).map(|note| note.0),
            Some(
                "The model auto picks (Accurate with a GPU, Fast without) is not installed. Pick it to download it."
                    .to_owned()
            )
        );
        settings.local_model = LocalModel::Fast;
        settings.installed_tier = Some(LocalTier::Accurate);
        let _ = reply(&mut app, Reply::Settings(settings));
        assert_eq!(
            app.setting_note(SettingsRow::LocalModel).map(|note| note.0),
            Some(
                "Fast (small.en) is not installed; Accurate (distil-large-v3.5) runs. Pick it to download it."
                    .to_owned()
            )
        );
    }

    #[test]
    fn home_names_the_local_model_the_daemon_runs() {
        use voisu_core::LocalReadiness;
        let mut app = ready_app();
        assert_eq!(app.engine_value().as_deref(), Some("Cloud"));
        let mut local = snapshot_with_local(true);
        if let Some(asr) = &mut local.asr {
            asr.pending = Some(AsrMode::Local);
            asr.active = Some(AsrMode::Local);
            asr.local_readiness = LocalReadiness::Ready {
                model_identity: Some("Fast (small.en, CPU)".to_owned()),
            };
        }
        let _ = reply(&mut app, Reply::Status(StatusPoll::Up(local)));
        assert_eq!(
            app.engine_value().as_deref(),
            Some("Local · Fast (small.en, CPU)")
        );
    }

    #[test]
    fn the_local_unload_row_shows_never_whole_minutes_or_seconds() {
        assert_eq!(SettingsRow::LocalUnload.label(), "Local unload");
        for (after, shown) in [
            (Some(Duration::from_secs(1800)), "After 30 min"),
            (Some(Duration::from_secs(3600)), "After 1 hour"),
            (None, "Never"),
            (Some(Duration::from_secs(90)), "After 90 s"),
        ] {
            assert_eq!(
                on_local_unload(after).setting_value(SettingsRow::LocalUnload),
                (shown.to_owned(), Tone::Plain)
            );
        }
    }

    #[test]
    fn the_local_unload_row_picks_a_new_timeout_and_applies_without_restart() {
        let mut app = on_local_unload(Some(Duration::from_secs(3600)));
        assert!(press(&mut app, KeyCode::Enter, 0).is_empty());
        assert!(matches!(
            app.prompt,
            Some(Prompt::Choice { row: SettingsRow::LocalUnload, picked }) if LOCAL_UNLOADS[picked] == Some(Duration::from_secs(3600))
        ));
        for _ in 0..5 {
            let _ = press(&mut app, KeyCode::Up, 0);
        }
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(
            matches!(
                effects.as_slice(),
                [Effect::Job(Job::SetLocalIdleUnload(None))]
            ),
            "{effects:?}"
        );
        assert_eq!(app.setting_value(SettingsRow::LocalUnload).0, "Never");
        assert!(app.restart_pending.is_empty());

        // A hand-set value matches no choice, so every choice is a change.
        let mut app = on_local_unload(Some(Duration::from_secs(90)));
        assert_eq!(app.choice_in_effect(SettingsRow::LocalUnload), None);
        let _ = press(&mut app, KeyCode::Enter, 0);
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(
            matches!(
                effects.as_slice(),
                [Effect::Job(Job::SetLocalIdleUnload(None))]
            ),
            "{effects:?}"
        );
    }

    #[test]
    fn the_arrows_walk_every_row_in_section_order_and_never_a_heading() {
        let flat: Vec<SettingsRow> = SECTIONS
            .iter()
            .flat_map(|section| section.rows.iter().copied())
            .collect();
        assert_eq!(flat, SettingsRow::ALL);
        for (index, row) in SettingsRow::ALL.iter().enumerate() {
            assert!(
                !SettingsRow::ALL[index + 1..].contains(row),
                "{row:?} is in two sections"
            );
        }

        let mut app = ready_app();
        app.tab = Tab::Settings;
        assert_eq!(app.selected_setting(), SettingsRow::Engine);
        for expected in &SettingsRow::ALL[1..] {
            let _ = press(&mut app, KeyCode::Down, 0);
            assert_eq!(app.selected_setting(), *expected);
        }
        // Across a section break the next row is one press away.
        select(&mut app, SettingsRow::OverlayPosition);
        let _ = press(&mut app, KeyCode::Down, 0);
        assert_eq!(app.selected_setting(), SettingsRow::Writing);
        let _ = press(&mut app, KeyCode::Up, 0);
        assert_eq!(app.selected_setting(), SettingsRow::OverlayPosition);
    }

    #[test]
    fn the_picker_stops_at_both_ends() {
        let mut app = ready_app();
        app.tab = Tab::Settings;
        select(&mut app, SettingsRow::Rendering);
        let _ = press(&mut app, KeyCode::Enter, 0);
        let picked = |app: &App| match app.prompt {
            Some(Prompt::Choice { picked, .. }) => picked,
            _ => panic!("the choice closed"),
        };
        for _ in 0..5 {
            let _ = press(&mut app, KeyCode::Up, 0);
        }
        assert_eq!(picked(&app), 0);
        for _ in 0..5 {
            let _ = press(&mut app, KeyCode::Down, 0);
        }
        assert_eq!(picked(&app), LAYOUTS.len() - 1);
    }

    #[test]
    fn writing_and_layout_send_their_own_jobs_and_deepgram_still_flips() {
        let mut app = ready_app();
        app.tab = Tab::Settings;
        let pick_next = |app: &mut App, row: SettingsRow| {
            select(app, row);
            let _ = press(app, KeyCode::Enter, 0);
            let _ = press(app, KeyCode::Down, 0);
            press(app, KeyCode::Enter, 0)
        };

        let next = app.current_choice(SettingsRow::Writing).expect("loaded") + 1;
        let effects = pick_next(&mut app, SettingsRow::Writing);
        assert!(
            matches!(effects.as_slice(), [Effect::Job(Job::SetWriting(mode))] if *mode == WRITINGS[next])
        );

        let next = app.current_choice(SettingsRow::Rendering).expect("loaded") + 1;
        let effects = pick_next(&mut app, SettingsRow::Rendering);
        assert!(
            matches!(effects.as_slice(), [Effect::Job(Job::SetRendering(policy))] if *policy == LAYOUTS[next])
        );

        select(&mut app, SettingsRow::Deepgram);
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(matches!(
            effects.as_slice(),
            [Effect::Job(Job::SetDeepgram(false))]
        ));
        assert_eq!(app.setting_value(SettingsRow::Deepgram).0, "Off");
    }

    #[test]
    fn cloud_model_toggles_and_the_nari_labs_key_row_asks_for_a_key() {
        use crate::config::CloudModel;
        let mut app = ready_app();
        app.tab = Tab::Settings;
        assert!(
            SettingsRow::CloudModel
                .description()
                .contains("Instant uses Nari Labs alone")
        );
        select(&mut app, SettingsRow::CloudModel);
        assert_eq!(app.selected_setting(), SettingsRow::CloudModel);
        assert_eq!(app.setting_value(SettingsRow::CloudModel).0, "Accurate");
        // Instant never commits from the row itself: the worker checks first,
        // so the row still reads Accurate and nothing is written.
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(
            matches!(effects.as_slice(), [Effect::Job(Job::UseInstant)]),
            "{effects:?}"
        );
        assert_eq!(app.setting_value(SettingsRow::CloudModel).0, "Accurate");
        // Accurate needs no key and commits at once.
        app.settings.as_mut().unwrap().cloud_model = CloudModel::Instant;
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(
            matches!(
                effects.as_slice(),
                [Effect::Job(Job::SetCloudModel(CloudModel::Accurate))]
            ),
            "{effects:?}"
        );
        assert_eq!(app.setting_value(SettingsRow::CloudModel).0, "Accurate");

        // The key row reads the doctor's row of the same name.
        app.doctor = Some(healthy_rows());
        assert_eq!(app.setting_value(SettingsRow::NarilabsKey).0, "Not checked");
        let mut rows = healthy_rows();
        rows.push(row("Nari Labs key", "valid", ReadinessStatus::Pass));
        app.doctor = Some(rows);
        assert_eq!(
            app.setting_value(SettingsRow::NarilabsKey),
            (KEY_WORKS.to_owned(), Tone::Success)
        );
        select(&mut app, SettingsRow::NarilabsKey);
        let _ = press(&mut app, KeyCode::Enter, 0);
        assert!(
            matches!(app.prompt, Some(Prompt::Key(Provider::Narilabs, _))),
            "{:?}",
            app.prompt
        );
    }

    /// Switching to Instant without a readable Nari Labs key opens the key
    /// prompt with the Instant copy, and only a key that passes its check
    /// commits. A failed check leaves Accurate in place and says why.
    #[test]
    fn instant_commits_only_after_a_key_passes_its_check() {
        use crate::config::CloudModel;
        let mut app = ready_app();
        app.tab = Tab::Settings;
        select(&mut app, SettingsRow::CloudModel);
        let _ = press(&mut app, KeyCode::Enter, 0);

        // The worker found no key: prompt, no commit, Instant copy shown.
        let _ = update(&mut app, Msg::Reply(Reply::InstantNeedsKey(None)), at(1));
        assert!(matches!(app.prompt, Some(Prompt::InstantKey(..))));
        assert_eq!(
            app.setting_note(SettingsRow::CloudModel),
            Some((voisu_core::INSTANT_KEY_PROMPT.to_owned(), Tone::Caution))
        );
        assert_eq!(app.settings.unwrap().cloud_model, CloudModel::Accurate);

        // An empty entry asks again rather than sending anything.
        let effects = press(&mut app, KeyCode::Enter, 2);
        assert!(effects.is_empty(), "{effects:?}");
        assert!(matches!(app.prompt, Some(Prompt::InstantKey(..))));

        // A typed key goes to the instant-saving job, not the plain key save.
        for letter in "nari".chars() {
            let _ = press(&mut app, KeyCode::Char(letter), 3);
        }
        let effects = press(&mut app, KeyCode::Enter, 4);
        assert!(
            matches!(
                effects.as_slice(),
                [Effect::Job(Job::SaveInstantKey { .. })]
            ),
            "{effects:?}"
        );
        assert!(app.prompt.is_none());
        assert_eq!(app.key_in_check, Some(Provider::Narilabs));

        // A failed check shows its message and the model stays Accurate.
        let text = voisu_core::NarilabsFailure::Rejected.key_check_message();
        let reply = Reply::KeyChecked {
            kind: Tone::Failure,
            text: text.to_owned(),
        };
        let _ = update(&mut app, Msg::Reply(reply), at(5));
        assert!(app.key_in_check.is_none());
        assert_eq!(
            app.toast.as_ref().map(|toast| toast.text.as_str()),
            Some(text)
        );
        assert_eq!(app.settings.unwrap().cloud_model, CloudModel::Accurate);
    }

    /// A stored key that failed its check opens the prompt naming the failure
    /// rather than the generic ask, and Esc leaves Accurate with nothing sent.
    #[test]
    fn the_instant_key_prompt_names_why_the_stored_key_failed_and_esc_leaves() {
        let mut app = ready_app();
        app.tab = Tab::Settings;
        select(&mut app, SettingsRow::CloudModel);
        let _ = press(&mut app, KeyCode::Enter, 0);
        let reply = Reply::InstantNeedsKey(Some(NarilabsFailure::NoCredits));
        let _ = update(&mut app, Msg::Reply(reply), at(1));
        assert_eq!(
            app.setting_note(SettingsRow::CloudModel),
            Some((
                NarilabsFailure::NoCredits.key_check_message().to_owned(),
                Tone::Failure
            ))
        );
        let effects = press(&mut app, KeyCode::Esc, 2);
        assert!(effects.is_empty(), "{effects:?}");
        assert!(app.prompt.is_none());
        assert_eq!(
            app.settings.unwrap().cloud_model,
            crate::config::CloudModel::Accurate
        );
    }

    #[test]
    fn tone_sends_its_own_job_and_applies_to_the_next_recording() {
        let mut app = ready_app();
        app.tab = Tab::Settings;
        select(&mut app, SettingsRow::Tone);
        assert_eq!(app.selected_setting(), SettingsRow::Tone);
        assert_eq!(app.setting_value(SettingsRow::Tone).0, "Formal");

        assert!(press(&mut app, KeyCode::Enter, 0).is_empty());
        let _ = press(&mut app, KeyCode::Down, 0);
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(matches!(
            effects.as_slice(),
            [Effect::Job(Job::SetTone(WritingTone::Informal))]
        ));
        assert_eq!(app.current_choice(SettingsRow::Tone), Some(1));
        assert!(app.prompt.is_none());

        // Tone is read at each Recording start, so nothing waits on a restart.
        let _ = update(
            &mut app,
            Msg::Reply(Reply::Applied {
                kind: Tone::Success,
                text: "Tone set to Informal. It applies to your next Recording.".to_owned(),
                refresh: &[Refresh::Settings, Refresh::Doctor],
            }),
            at(0),
        );
        assert!(app.restart_pending.is_empty());
        assert_eq!(
            app.setting_value(SettingsRow::Tone),
            ("Informal".to_owned(), Tone::Plain)
        );
    }

    #[test]
    fn the_trigger_key_row_is_read_only() {
        let mut app = ready_app();
        app.tab = Tab::Settings;
        select(&mut app, SettingsRow::TriggerKey);
        assert!(press(&mut app, KeyCode::Enter, 0).is_empty());
        assert!(app.prompt.is_none());
        assert_eq!(
            app.context(),
            Context::Settings {
                enter: None,
                restart: true
            }
        );
    }

    #[test]
    fn the_engine_row_passes_the_daemon_readiness_to_the_worker() {
        for ready in [false, true] {
            let mut app = ready_app();
            let _ = update(
                &mut app,
                Msg::Reply(Reply::Status(StatusPoll::Up(snapshot_with_local(ready)))),
                at(0),
            );
            app.tab = Tab::Settings;
            let _ = press(&mut app, KeyCode::Enter, 0);
            let _ = press(&mut app, KeyCode::Down, 0);
            let effects = press(&mut app, KeyCode::Enter, 0);
            assert!(matches!(
                effects.as_slice(),
                [Effect::Job(Job::SetEngine { mode: AsrMode::Local, local_ready })] if *local_ready == ready
            ));
            // The Engine row must not move before the worker has decided.
            assert_eq!(app.setting_value(SettingsRow::Engine).0, "Cloud");
        }
    }

    #[test]
    fn local_needs_readiness_or_a_consented_install() {
        assert!(!local_switch_allowed(false, false));
        assert!(local_switch_allowed(true, false));
        assert!(local_switch_allowed(false, true));
    }

    #[test]
    fn a_first_run_opens_on_setup_once() {
        let mut app = App::new((80, 24), at(0));
        let effects = update(&mut app, Msg::Reply(Reply::SetupNeeded(true)), at(0));
        assert!(matches!(effects.as_slice(), [Effect::StartSetup]));
        assert!(app.setup.is_some());

        // Esc out of setup: the next check still says not set up, but the
        // tabs stay, with Run setup as the fix.
        app.setup = None;
        let effects = update(&mut app, Msg::Reply(Reply::SetupNeeded(true)), at(0));
        assert!(effects.is_empty());
        assert!(app.setup.is_none());
        assert_eq!(app.hero(), Hero::NotSetUp);

        let mut set_up = App::new((80, 24), at(0));
        let effects = update(&mut set_up, Msg::Reply(Reply::SetupNeeded(false)), at(0));
        assert!(effects.is_empty());
        assert!(set_up.setup.is_none());
    }

    #[test]
    fn run_setup_row_hands_off_to_the_wizard() {
        let mut app = ready_app();
        app.tab = Tab::Settings;
        select(&mut app, SettingsRow::RunSetup);
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(matches!(effects.as_slice(), [Effect::StartSetup]));
        assert!(app.setup.is_some());
    }

    #[test]
    fn trigger_key_value_reads_the_daemon_answer() {
        assert_eq!(trigger_key_value("Trigger Key: Ctrl+Space"), "Ctrl+Space");
        assert_eq!(
            trigger_key_value("No Trigger Key is bound; start, stop, and toggle remain available"),
            "Not bound"
        );
    }

    // --- Trap 4: secrets ---------------------------------------------------------

    #[test]
    fn a_key_goes_straight_into_a_credential_and_no_debug_shows_it() {
        const SECRET: &str = "gsk_very_secret_value";
        let mut app = ready_app();
        app.tab = Tab::Settings;
        select(&mut app, SettingsRow::GroqKey);
        let _ = press(&mut app, KeyCode::Enter, 0);
        type_text(&mut app, SECRET, 0);
        assert!(!format!("{:?}", app.prompt).contains(SECRET));

        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(app.prompt.is_none(), "the buffer is gone");
        assert_eq!(app.key_in_check, Some(Provider::Groq));
        assert!(!format!("{effects:?}").contains(SECRET));
        let [Effect::Job(Job::SaveKey { credential, .. })] = effects.as_slice() else {
            panic!("expected a save");
        };
        assert_eq!(credential.expose_to_boundary(), SECRET);
    }

    #[test]
    fn an_empty_key_stays_in_the_prompt() {
        let mut app = ready_app();
        app.tab = Tab::Settings;
        select(&mut app, SettingsRow::DeepgramKey);
        let _ = press(&mut app, KeyCode::Enter, 0);
        assert!(press(&mut app, KeyCode::Enter, 0).is_empty());
        assert!(matches!(
            app.prompt,
            Some(Prompt::Key(Provider::Deepgram, _))
        ));
    }

    #[test]
    fn a_finished_key_check_reruns_the_doctor_for_the_new_verdict() {
        let mut app = ready_app();
        app.key_in_check = Some(Provider::Groq);
        assert_eq!(app.setting_value(SettingsRow::GroqKey).0, "Checking…");
        let effects = update(
            &mut app,
            Msg::Reply(Reply::KeyChecked {
                kind: Tone::Success,
                text: "Groq key saved.".to_owned(),
            }),
            at(0),
        );
        assert!(app.key_in_check.is_none());
        assert!(matches!(effects.as_slice(), [Effect::Job(Job::Doctor)]));
    }

    // --- Dictionary --------------------------------------------------------------

    #[test]
    fn adding_and_removing_a_term_go_through_the_prompt() {
        let mut app = ready_app();
        let _ = update(
            &mut app,
            Msg::Reply(Reply::Dictionary(Ok(vec![
                "Voisu".to_owned(),
                "Hyprland".to_owned(),
            ]))),
            at(0),
        );
        let _ = press(&mut app, KeyCode::Char('3'), 0);

        let _ = press(&mut app, KeyCode::Char('a'), 0);
        type_text(&mut app, "  ratatuii", 0);
        let _ = press(&mut app, KeyCode::Backspace, 0);
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(
            matches!(effects.as_slice(), [Effect::Job(Job::AddTerm(term))] if term == "ratatui")
        );

        let _ = press(&mut app, KeyCode::Down, 0);
        let _ = press(&mut app, KeyCode::Char('d'), 0);
        assert!(matches!(&app.prompt, Some(Prompt::ConfirmRemove(term)) if term == "Hyprland"));
        assert!(press(&mut app, KeyCode::Char('n'), 0).is_empty());
        assert!(app.prompt.is_none(), "n keeps the term");

        let _ = press(&mut app, KeyCode::Char('d'), 0);
        let effects = press(&mut app, KeyCode::Char('y'), 0);
        assert!(
            matches!(effects.as_slice(), [Effect::Job(Job::RemoveTerm(term))] if term == "Hyprland")
        );
    }

    #[test]
    fn a_blank_term_is_not_added() {
        let mut app = ready_app();
        let _ = press(&mut app, KeyCode::Char('3'), 0);
        let _ = press(&mut app, KeyCode::Char('a'), 0);
        type_text(&mut app, "   ", 0);
        assert!(press(&mut app, KeyCode::Enter, 0).is_empty());
        assert!(app.prompt.is_none());
    }

    // --- History -----------------------------------------------------------------

    #[test]
    fn copy_sends_the_selected_transcript_or_says_why_it_cannot() {
        let mut app = ready_app();
        let _ = update(
            &mut app,
            Msg::Reply(Reply::History(Ok(vec![
                item(Some("first"), None),
                item(None, Some("No speech")),
            ]))),
            at(0),
        );
        let _ = press(&mut app, KeyCode::Char('4'), 0);
        let effects = press(&mut app, KeyCode::Char('c'), 0);
        assert!(matches!(
            effects.as_slice(),
            [Effect::Job(Job::Copy(text))] if text == "first"
        ));

        let _ = press(&mut app, KeyCode::Down, 0);
        let effects = press(&mut app, KeyCode::Char('c'), 0);
        assert!(effects.is_empty());
        assert_eq!(app.toast.as_ref().map(|t| t.kind), Some(Tone::Caution));
    }

    #[test]
    fn a_long_transcript_can_be_read_to_its_end_and_scroll_resets_on_move() {
        let mut app = ready_app();
        let long = (0..200)
            .map(|n| format!("word{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        let _ = update(
            &mut app,
            Msg::Reply(Reply::History(Ok(vec![
                item(Some(&long), None),
                item(Some("short"), None),
            ]))),
            at(0),
        );
        let _ = press(&mut app, KeyCode::Char('4'), 0);
        for _ in 0..50 {
            let _ = press(&mut app, KeyCode::PageDown, 0);
        }
        let (_, pane) = app.history_split();
        let lines = app.detail_lines(app.detail_width());
        assert_eq!(app.detail_scroll + pane, lines.len(), "stops at the end");
        let _ = press(&mut app, KeyCode::Down, 0);
        assert_eq!(app.detail_scroll, 0);
        let _ = press(&mut app, KeyCode::Up, 0);
        assert_eq!(app.detail_scroll, 0);
    }

    #[test]
    fn a_shorter_history_cannot_leave_the_selection_out_of_range() {
        let mut app = ready_app();
        let _ = update(
            &mut app,
            Msg::Reply(Reply::History(Ok(vec![
                item(Some("a"), None),
                item(Some("b"), None),
            ]))),
            at(0),
        );
        app.history_selected = 1;
        let _ = update(
            &mut app,
            Msg::Reply(Reply::History(Ok(vec![item(Some("a"), None)]))),
            at(0),
        );
        assert_eq!(app.history_selected, 0);
    }

    #[test]
    fn a_recording_ending_reloads_history() {
        let mut app = ready_app();
        let _ = set_status(&mut app, DaemonState::Processing, 0);
        let effects = set_status(&mut app, DaemonState::Idle, 500);
        assert!(matches!(
            effects.as_slice(),
            [Effect::Job(Job::LoadHistory)]
        ));
    }

    // --- Home notices: the Instant introduction and a failed Instant ----------------

    use crate::config::CloudModel;

    fn with_settings(app: &mut App, settings: SettingsSnapshot) {
        let _ = update(app, Msg::Reply(Reply::Settings(settings)), at(0));
    }

    /// A failed Recording at `ms`: `failure` says it was Nari Labs's.
    fn failed_at(ms: u64, failure: Option<NarilabsFailure>) -> HistoryItem {
        let mut record = item(None, Some("No Transcript. Nari Labs failed"));
        record.recorded_at_ms += ms;
        record.nari_failure = failure;
        record
    }

    fn with_history(app: &mut App, items: Vec<HistoryItem>) {
        let _ = update(app, Msg::Reply(Reply::History(Ok(items))), at(0));
    }

    fn instant_app(accurate_keys: bool) -> App {
        let mut app = ready_app();
        let instant = SettingsSnapshot {
            cloud_model: CloudModel::Instant,
            accurate_keys,
            ..settings()
        };
        with_settings(&mut app, instant);
        with_history(
            &mut app,
            vec![failed_at(1, Some(NarilabsFailure::NoCredits))],
        );
        app
    }

    fn intro_app() -> App {
        let mut app = ready_app();
        let intro = SettingsSnapshot {
            instant_notice: true,
            ..settings()
        };
        with_settings(&mut app, intro);
        app
    }

    #[test]
    fn the_instant_introduction_shows_once_and_both_keys_answer_it() {
        let intro = intro_app();
        assert_eq!(intro.home_notice(), Some(HomeNotice::InstantIntro));
        assert!(matches!(
            intro.context(),
            Context::Home {
                fix: Some("Set up"),
                intro: true,
                ..
            }
        ));

        // x dismisses on Home, records it, and leaves Home where it is.
        let mut app = intro_app();
        let effects = press(&mut app, KeyCode::Char('x'), 0);
        assert!(
            matches!(&effects[..], [Effect::Job(Job::DismissInstantNotice)]),
            "{effects:?}"
        );
        assert_eq!((app.tab, app.home_notice()), (Tab::Home, None));

        // Enter records it too, and opens Settings on the Cloud model row.
        let mut app = intro;
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::Job(Job::DismissInstantNotice))),
            "{effects:?}"
        );
        assert_eq!(app.selected_setting(), SettingsRow::CloudModel);
        assert_eq!((app.tab, app.home_notice()), (Tab::Settings, None));
    }

    #[test]
    fn local_and_instant_users_never_see_the_introduction_and_a_hero_fix_holds_it_back() {
        // The worker computes this false for Local and Instant; a stale true
        // must still not show without the Cloud engine.
        for settings in [
            SettingsSnapshot {
                engine: AsrMode::Local,
                instant_notice: true,
                ..settings()
            },
            SettingsSnapshot {
                cloud_model: CloudModel::Instant,
                ..settings()
            },
        ] {
            let mut app = ready_app();
            with_settings(&mut app, settings);
            assert_eq!(app.home_notice(), None, "{settings:?}");
        }
        let mut app = intro_app();
        let _ = update(
            &mut app,
            Msg::Reply(Reply::Status(StatusPoll::Unavailable)),
            at(0),
        );
        assert_eq!(app.fix(), Some(Fix::StartVoisu));
        assert_eq!(app.home_notice(), None);
        assert!(matches!(
            app.context(),
            Context::Home {
                fix: Some("Start Voisu"),
                intro: false,
                ..
            }
        ));
    }

    #[test]
    fn one_notice_shows_at_a_time_failure_then_introduction_then_update_then_star() {
        let mut app = intro_app();
        let all = SettingsSnapshot {
            instant_notice: true,
            star_line: true,
            ..settings()
        };
        with_settings(&mut app, all);
        let version = Some("9.9.9".to_owned());
        let _ = update(&mut app, Msg::Reply(Reply::UpdateAvailable(version)), at(0));
        assert_eq!(app.home_notice(), Some(HomeNotice::InstantIntro));

        // Answering the introduction lets the update line through, then the star.
        let answered = SettingsSnapshot {
            instant_notice: false,
            ..all
        };
        with_settings(&mut app, answered);
        assert_eq!(app.home_notice(), Some(HomeNotice::Update));
        let _ = update(&mut app, Msg::Reply(Reply::UpdateAvailable(None)), at(0));
        assert_eq!(app.home_notice(), Some(HomeNotice::Star));

        // A failed Instant outranks all of them.
        let failed = SettingsSnapshot {
            cloud_model: CloudModel::Instant,
            accurate_keys: true,
            ..all
        };
        with_settings(&mut app, failed);
        with_history(
            &mut app,
            vec![failed_at(1, Some(NarilabsFailure::Rejected))],
        );
        assert!(matches!(
            app.home_notice(),
            Some(HomeNotice::Failure {
                can_switch: true,
                ..
            })
        ));
    }

    #[test]
    fn enter_on_a_failed_instant_switches_to_accurate_only_with_its_keys() {
        let mut app = instant_app(true);
        assert!(matches!(
            app.context(),
            Context::Home {
                fix: Some("Switch to Accurate"),
                ..
            }
        ));
        let effects = press(&mut app, KeyCode::Enter, 0);
        assert!(
            matches!(
                &effects[..],
                [Effect::Job(Job::SetCloudModel(CloudModel::Accurate))]
            ),
            "{effects:?}"
        );
        assert_eq!(app.settings.unwrap().cloud_model, CloudModel::Accurate);
        // Now on Accurate the failure line is gone.
        assert_eq!(app.home_notice(), None);

        // Without its keys the line still says what failed, but Enter does
        // nothing and the footer offers nothing.
        let mut app = instant_app(false);
        assert!(matches!(
            app.home_notice(),
            Some(HomeNotice::Failure {
                can_switch: false,
                ..
            })
        ));
        assert!(matches!(app.context(), Context::Home { fix: None, .. }));
        assert!(press(&mut app, KeyCode::Enter, 0).is_empty());
        assert_eq!(app.settings.unwrap().cloud_model, CloudModel::Instant);
    }

    /// The failure line follows the newest Recording. A saved Nari Labs key, or
    /// Instant switched on again, ends it for the Recordings so far; a later
    /// failure brings it back.
    #[test]
    fn the_failure_line_follows_the_newest_recording_until_the_key_is_fixed() {
        let mut app = instant_app(true);
        let failing = |app: &App| matches!(app.home_notice(), Some(HomeNotice::Failure { .. }));
        assert!(failing(&app));
        // A newer Recording that worked clears it.
        with_history(
            &mut app,
            vec![
                item(Some("hello"), None),
                failed_at(0, Some(NarilabsFailure::Unreachable)),
            ],
        );
        assert!(!failing(&app));

        let newer = || vec![failed_at(1, Some(NarilabsFailure::Rejected))];
        with_history(&mut app, newer());
        assert!(failing(&app));
        app.key_in_check = Some(Provider::Narilabs);
        let saved = Reply::KeyChecked {
            kind: Tone::Success,
            text: "saved".to_owned(),
        };
        let _ = update(&mut app, Msg::Reply(saved), at(1));
        assert!(!failing(&app));

        // A failure after the fix shows; so does one that Instant on again ends.
        with_history(
            &mut app,
            vec![failed_at(2, Some(NarilabsFailure::Rejected))],
        );
        assert!(failing(&app));
        for model in [CloudModel::Accurate, CloudModel::Instant] {
            let switched = SettingsSnapshot {
                cloud_model: model,
                ..settings()
            };
            let _ = update(&mut app, Msg::Reply(Reply::Settings(switched)), at(3));
        }
        assert!(!failing(&app));

        // The fix counts even before the history has loaded.
        let mut app = instant_app(true);
        app.history = None;
        app.key_in_check = Some(Provider::Narilabs);
        let saved = Reply::KeyChecked {
            kind: Tone::Success,
            text: "saved".to_owned(),
        };
        let _ = update(&mut app, Msg::Reply(saved), at(1));
        with_history(&mut app, newer());
        assert!(!failing(&app));
    }
}
