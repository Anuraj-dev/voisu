//! Voisu for Windows and macOS: one process hosting the tray, the setup
//! window and the Recording → Transcript engine.

// Pure and tested on every platform; only the Windows and macOS hotkeys and
// capture drive them.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
mod audio;
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
mod chord;
mod engine;
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
mod gesture;
#[cfg_attr(not(windows), allow(dead_code))]
mod hook_health;
mod local;
mod logging;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod mac_keys;
pub mod overlay;
mod paths;
pub mod platform;
pub mod settings;
pub mod setup;
mod star_prompt;
mod tray;
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
mod trigger;
pub mod trigger_key;
mod updater;
pub mod vocabulary;

use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};
use tauri_plugin_autostart::ManagerExt as _;
use tauri_plugin_notification::NotificationExt as _;
use tauri_plugin_opener::OpenerExt as _;
use voisu_cloud::ProviderHttpClient;
use voisu_core::{
    INSTANT_KEY_PROMPT, NarilabsFailure, Provider, ProviderKeyStatus, SecretStore, Tone,
};

#[cfg(any(windows, target_os = "macos"))]
use platform::hotkey::{is_dead_key, key_label};
use platform::permissions::{self, Pane, Permissions};
use platform::secrets::CredentialManagerStore;
use settings::{CloudModel, KeepMicReady, OverlayPosition, Settings};
use setup::{KEY_STORE, KeyInput, KeyInputs, KeyResult, ModelRefusal};
use star_prompt::StarPrompt;
use trigger_key::TriggerChord;

const SETTINGS_WINDOW: &str = "settings";
const STATE_CHANGED: &str = "state-changed";
/// Saving the overlay's spot from the pill failed; the payload is the message
/// for Settings to show.
const OVERLAY_MOVE_FAILED: &str = "overlay-move-failed";
/// Passed by the HKCU Run entry (the LaunchAgent on macOS) so a login launch
/// stays in the tray.
const AUTOSTART_ARG: &str = "--autostart";

pub struct AppState {
    settings: Mutex<Settings>,
    /// The local dictation count behind the star prompt. Never locked while
    /// `settings` is held.
    star: Mutex<StarPrompt>,
    /// Set once at startup and never locked: menu setters called off the main
    /// thread block until the main thread runs them, so holding a lock across
    /// them could deadlock against a main-thread menu or command handler.
    tray: OnceLock<tray::TrayHandles>,
}

/// Whether the chosen cloud model's keys are stored: Groq and Deepgram for
/// Accurate, Nari Labs for Instant.
pub(crate) fn keys_ready(app: &AppHandle) -> bool {
    let model = app.state::<AppState>().settings.lock().unwrap().cloud_model;
    let mut store = CredentialManagerStore;
    setup::keys_ready(model, |provider| store.has_key(provider))
}

/// Puts the tray's ready state in step with the keys and the chosen mode.
pub(crate) fn refresh_tray(app: &AppHandle) {
    if let Some(tray) = app.state::<AppState>().tray.get() {
        tray.set_ready(local::dictation_ready(app));
    }
}

pub(crate) fn show_settings(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(SETTINGS_WINDOW) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn autostart_enabled(app: &AppHandle) -> bool {
    app.autolaunch().is_enabled().unwrap_or_else(|error| {
        tracing::warn!(%error, "autostart state unreadable");
        false
    })
}

/// Applies a Start-at-login choice and returns what Windows now reports,
/// keeping the tray check mark and the window in step with it.
pub(crate) fn apply_autostart(app: &AppHandle, enabled: bool) -> bool {
    let manager = app.autolaunch();
    let result = if enabled {
        manager.enable()
    } else {
        manager.disable()
    };
    if let Err(error) = result {
        tracing::warn!(%error, enabled, "autostart change failed");
    }
    let actual = autostart_enabled(app);
    tracing::info!(enabled = actual, "start at login");
    if let Some(tray) = app.state::<AppState>().tray.get() {
        tray.set_autostart(actual);
    }
    let _ = app.emit(STATE_CHANGED, ());
    actual
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UiState {
    groq_saved: bool,
    deepgram_saved: bool,
    narilabs_saved: bool,
    /// Accurate (Groq and Deepgram) or Instant (Nari Labs).
    cloud_model: CloudModel,
    /// Every cloud model's chip label and subtitle, shared with Linux.
    cloud_models: Vec<UiCloudModel>,
    /// What to tell someone who chooses Instant without a Nari Labs key.
    instant_key_prompt: &'static str,
    /// Why the last Instant Recording failed at Nari Labs; shown only while
    /// Recordings run Instant.
    instant_failure: Option<UiInstantFailure>,
    /// Every Nari runtime message, so Home's hero never repeats one as a
    /// generic failure detail, even once Recordings stopped running Instant.
    instant_failure_messages: Vec<&'static str>,
    autostart: bool,
    version: String,
    auto_paste: bool,
    /// `None` is the default bottom-centre spot.
    overlay_position: Option<OverlayPosition>,
    /// The overlay is showing for the user to drag it.
    overlay_moving: bool,
    /// The latest move mode's id, on or ended (0 before the first), so a
    /// start answer that lands after its move ended is ignored.
    last_overlay_move: u64,
    boost_words: Vec<String>,
    tone: Tone,
    /// Keep microphone ready: `"while_running"`, `"for_five_minutes"` or
    /// `"off"`. Windows only.
    keep_mic_ready: KeepMicReady,
    trigger: UiTrigger,
    /// The only Trigger Keys the window offers, the default first.
    trigger_presets: Vec<UiPreset>,
    /// False when the keyboard hook is down, so the Trigger Key does nothing:
    /// on Windows until Voisu restarts, on macOS until Input Monitoring is
    /// granted.
    hook_ok: bool,
    /// `"mac"` or `"windows"`, for the wording and the permissions list.
    platform: &'static str,
    /// macOS privacy permissions; `None` on Windows.
    permissions: Option<Permissions>,
    /// A downloaded update waiting for "Restart to update".
    update_version: Option<String>,
    /// That update's notes, when its manifest carried them.
    update_notes: Option<Vec<updater::NoteItem>>,
    /// The version whose What's new was last shown; the window shows it
    /// again once `version` differs.
    seen_version: Option<String>,
    /// The Star prompt switch in Settings.
    star_prompt: bool,
    /// Whether the window shows the "Enjoying Voisu?" banner, judged on
    /// today's local date so a closed banner returns after 30 days without
    /// waiting for a dictation.
    show_star: bool,
    /// The dictation under way, if any; later changes arrive as
    /// `recording-state` events.
    phase: Option<engine::PhaseNow>,
    /// Cloud or Local; always Cloud off Windows.
    mode: settings::Mode,
    /// Local mode's download and error state; `None` off Windows, where the
    /// window offers no Local.
    local: Option<local::LocalUi>,
}

#[derive(Serialize)]
struct UiCloudModel {
    id: CloudModel,
    label: &'static str,
    subtitle: &'static str,
}

#[derive(Serialize)]
struct UiInstantFailure {
    reason: NarilabsFailure,
    message: &'static str,
}

impl UiInstantFailure {
    fn of(failure: NarilabsFailure) -> Self {
        Self {
            reason: failure,
            message: failure.runtime_message(),
        }
    }
}

#[derive(Serialize)]
struct UiPreset {
    /// The written form, as `set_trigger_key` takes it.
    key: String,
    name: &'static str,
}

fn ui_presets() -> Vec<UiPreset> {
    trigger_key::presets()
        .iter()
        .map(|preset| UiPreset {
            key: preset.chord.to_string(),
            name: preset.name,
        })
        .collect()
}

/// The Trigger Key as the settings window shows it.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct UiTrigger {
    /// The written form, as stored and as `set_trigger_key` takes it.
    key: String,
    /// The key named as the active keyboard layout names it.
    label: String,
    warnings: Vec<String>,
    is_default: bool,
}

impl UiTrigger {
    fn of(chord: TriggerChord) -> Self {
        let mut warnings: Vec<String> = chord
            .preset()
            .and_then(|preset| preset.warning)
            .map(String::from)
            .into_iter()
            .collect();
        if chord.key().is_some_and(is_dead_key) {
            warnings.push(
                "On your keyboard layout this key starts an accent, so pressing it outside the shortcut may not type straight away."
                    .to_owned(),
            );
        }
        Self {
            key: chord.to_string(),
            label: trigger_label(chord),
            warnings,
            is_default: chord == TriggerChord::default(),
        }
    }
}

fn trigger_label(chord: TriggerChord) -> String {
    chord.label(chord.key().and_then(key_label).as_deref())
}

/// On Linux there is no active layout to ask: the US names stand.
#[cfg(not(any(windows, target_os = "macos")))]
fn key_label(_vk: u8) -> Option<String> {
    None
}

#[cfg(not(any(windows, target_os = "macos")))]
fn is_dead_key(_vk: u8) -> bool {
    false
}

#[cfg(any(windows, target_os = "macos"))]
fn hook_ok() -> bool {
    platform::hotkey::is_running()
}

/// On Linux there is no hook to lose.
#[cfg(not(any(windows, target_os = "macos")))]
fn hook_ok() -> bool {
    true
}

const PLATFORM: &str = if cfg!(target_os = "macos") {
    "mac"
} else {
    "windows"
};

#[tauri::command]
fn get_state(app: AppHandle) -> UiState {
    let mut store = CredentialManagerStore;
    let settings = app.state::<AppState>().settings.lock().unwrap().clone();
    let (last_overlay_move, overlay_moving) = overlay::last_move(&app);
    UiState {
        groq_saved: store.has_key(Provider::Groq),
        deepgram_saved: store.has_key(Provider::Deepgram),
        narilabs_saved: store.has_key(Provider::Narilabs),
        cloud_model: settings.cloud_model,
        cloud_models: CloudModel::ALL
            .into_iter()
            .map(|id| UiCloudModel {
                id,
                label: id.label(),
                subtitle: id.subtitle(),
            })
            .collect(),
        instant_key_prompt: INSTANT_KEY_PROMPT,
        instant_failure: engine::instant_failure(&app)
            .filter(|_| settings.runs_instant())
            .map(UiInstantFailure::of),
        instant_failure_messages: NarilabsFailure::ALL
            .map(NarilabsFailure::runtime_message)
            .to_vec(),
        autostart: autostart_enabled(&app),
        version: app.package_info().version.to_string(),
        auto_paste: settings.auto_paste,
        overlay_position: settings.overlay_position,
        overlay_moving,
        last_overlay_move,
        boost_words: settings.boost_words,
        tone: settings.tone,
        keep_mic_ready: settings.keep_mic_ready,
        trigger: UiTrigger::of(settings.hotkey),
        trigger_presets: ui_presets(),
        hook_ok: hook_ok(),
        platform: PLATFORM,
        permissions: permissions::current(),
        update_version: updater::pending_version(&app),
        update_notes: updater::pending_notes(&app),
        seen_version: settings.seen_version,
        star_prompt: settings.star_prompt,
        show_star: app
            .state::<AppState>()
            .star
            .lock()
            .unwrap()
            .show(local_today(), settings.star_prompt),
        phase: engine::current_phase(&app),
        mode: settings.mode.effective(),
        local: local::ui(&app),
    }
}

/// Saves and applies one of the platform's presets without a restart; anything else
/// is refused. An error is the message to show.
#[tauri::command]
fn set_trigger_key(app: AppHandle, key: String) -> Result<UiTrigger, String> {
    let chord = TriggerChord::try_from(key).map_err(|error| error.to_string())?;
    // Applied before saving, so a key that can't take effect is never stored.
    #[cfg(any(windows, target_os = "macos"))]
    if !platform::hotkey::set_chord(chord) {
        return Err(HOOK_DOWN.into());
    }
    update_settings(&app, |settings| settings.hotkey = chord);
    let trigger = UiTrigger::of(chord);
    if let Some(tray) = app.state::<AppState>().tray.get() {
        tray.set_trigger(trigger.label.clone(), local::dictation_ready(&app));
    }
    let _ = app.emit(STATE_CHANGED, ());
    Ok(trigger)
}

#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
const HOOK_DOWN: &str =
    "Voisu's keyboard hook isn't running, so the Trigger Key can't change. Restart Voisu.";

/// Applies `change`, saves, and returns the settings as now held. A failed
/// write is logged; the change still applies for this run.
fn update_settings(app: &AppHandle, change: impl FnOnce(&mut Settings)) -> Settings {
    update_settings_saved(app, change).0
}

/// [`update_settings`], also saying whether the write succeeded.
fn update_settings_saved(app: &AppHandle, change: impl FnOnce(&mut Settings)) -> (Settings, bool) {
    let state = app.state::<AppState>();
    let mut settings = state.settings.lock().unwrap();
    change(&mut settings);
    let saved = match settings.save(&paths::settings_file()) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, "settings save failed");
            false
        }
    };
    (settings.clone(), saved)
}

/// Like `update_settings`, but all or nothing: a failed write keeps the
/// settings as they were and returns the message to show.
fn try_update_settings(
    app: &AppHandle,
    change: impl FnOnce(&mut Settings),
) -> Result<Settings, String> {
    let state = app.state::<AppState>();
    let mut settings = state.settings.lock().unwrap();
    let mut changed = settings.clone();
    change(&mut changed);
    if let Err(error) = changed.save(&paths::settings_file()) {
        tracing::warn!(%error, "settings save failed");
        return Err("Voisu couldn't save its settings file.".into());
    }
    *settings = changed.clone();
    Ok(changed)
}

/// Read at each delivery, so it applies from the next Transcript.
#[tauri::command]
fn set_auto_paste(app: AppHandle, enabled: bool) -> bool {
    tracing::info!(enabled, "auto-paste");
    update_settings(&app, |settings| settings.auto_paste = enabled).auto_paste
}

/// Settings' "Move overlay": the pill shows beside the window for the user
/// to drag. The id of the move mode now on, which its finish names; `None`
/// if Settings closed first. An error is the message to show.
#[tauri::command]
async fn start_overlay_move(app: AppHandle) -> Result<Option<u64>, String> {
    overlay::start_move(&app).await
}

/// The pill's ✓ or Enter (`save`) stores where the pill was dropped; its ✗
/// or Esc keeps the old spot. Either way the overlay hides. Returns the
/// position now in force; an error is the message to show, with the old
/// spot kept. The call usually comes from the pill, which hides, so the
/// error also goes to Settings as [`OVERLAY_MOVE_FAILED`]. `move_id` is the
/// move mode it was pressed for: a late finish for an earlier one does
/// nothing.
#[tauri::command]
async fn finish_overlay_move(
    app: AppHandle,
    move_id: u64,
    save: bool,
) -> Result<Option<OverlayPosition>, String> {
    let saved = overlay::finish_move(&app, move_id, save, |app, dropped| {
        try_update_settings(app, |settings| settings.overlay_position = dropped).map(|_| ())
    })
    .await
    .inspect_err(|message| {
        let _ = app.emit_to(SETTINGS_WINDOW, OVERLAY_MOVE_FAILED, message);
    })?;
    if let Some(dropped) = saved {
        tracing::info!(?dropped, "overlay position");
    }
    Ok(app
        .state::<AppState>()
        .settings
        .lock()
        .unwrap()
        .overlay_position)
}

/// The page's pull of where to draw the pill, for a page that loads after
/// the last push.
#[tauri::command]
fn overlay_layout() -> overlay::LayoutPayload {
    overlay::layout()
}

/// The page drew layout `seq`; a show held for it goes ahead.
#[tauri::command]
fn overlay_layout_drawn(app: AppHandle, seq: u64) {
    overlay::layout_drawn(&app, seq);
}

/// A press (`start`) or a pointer move on the pill in move mode `move_id`.
#[tauri::command]
async fn drag_overlay(app: AppHandle, move_id: u64, start: bool) -> Result<(), String> {
    overlay::drag(&app, move_id, start).await
}

/// Back to the default bottom-centre spot, shown in a preview.
#[tauri::command]
fn reset_overlay_position(app: AppHandle) -> Result<Option<OverlayPosition>, String> {
    tracing::info!("overlay position reset");
    let position =
        try_update_settings(&app, |settings| settings.overlay_position = None)?.overlay_position;
    overlay::set_position(position);
    overlay::preview_placement(&app);
    Ok(position)
}

/// Returns the list as stored (normalized), so the window shows what will be
/// used. Read as each Recording starts. Only the count is logged.
#[tauri::command]
fn set_boost_words(app: AppHandle, words: Vec<String>) -> Vec<String> {
    let words = vocabulary::normalize(words);
    tracing::info!(count = words.len(), "boost words saved");
    update_settings(&app, |settings| settings.boost_words = words).boost_words
}

/// Read as each Recording starts, so it applies from the next one.
#[tauri::command]
fn set_tone(app: AppHandle, tone: Tone) -> Tone {
    tracing::info!(tone = tone.as_str(), "tone");
    update_settings(&app, |settings| settings.tone = tone).tone
}

/// The Keep microphone ready choice as applied, and whether it was saved
/// for the next start too.
#[derive(Serialize)]
struct MicReadyChoice {
    mode: KeepMicReady,
    saved: bool,
}

/// Applies at once: Off closes the ready mic now unless a Recording is
/// using it, in which case it closes when that Recording ends. A failed
/// save still applies for this run; the window says it may not last.
#[tauri::command]
fn set_keep_mic_ready(app: AppHandle, mode: KeepMicReady) -> MicReadyChoice {
    tracing::info!(?mode, "keep microphone ready");
    let (settings, saved) = update_settings_saved(&app, |settings| settings.keep_mic_ready = mode);
    let mode = settings.keep_mic_ready;
    if let Some(ready) = app.try_state::<platform::capture::ReadyMic>() {
        ready.set_mode(mode);
    }
    MicReadyChoice { mode, saved }
}

fn local_today() -> chrono::NaiveDate {
    chrono::Local::now().date_naive()
}

/// The Settings switch: off hides the banner and the notification, not the
/// Settings card.
#[tauri::command]
fn set_star_prompt(app: AppHandle, enabled: bool) -> bool {
    tracing::info!(enabled, "star prompt");
    let enabled = update_settings(&app, |settings| settings.star_prompt = enabled).star_prompt;
    let _ = app.emit(STATE_CHANGED, ());
    enabled
}

/// Records that the user saw this version's What's new (the dialog after an
/// update, the What's new page, or finishing Setup), so it shows only once.
#[tauri::command]
fn mark_version_seen(app: AppHandle) {
    let version = app.package_info().version.to_string();
    update_settings(&app, |settings| settings.seen_version = Some(version));
    let _ = app.emit(STATE_CHANGED, ());
}

const REPO_URL: &str = "https://github.com/Anuraj-dev/voisu";

/// "Star on GitHub" on the banner or the Settings card: opens the repository
/// page and records the answer, so the banner never returns. Nothing checks whether a star was
/// given. If the browser does not open, nothing is recorded.
#[tauri::command]
fn star_on_github(app: AppHandle) -> Result<(), String> {
    // Open first: if the browser does not open, the banner stays so the
    // error is seen and the user can try again.
    app.opener()
        .open_url(REPO_URL, None::<&str>)
        .map_err(|_| "Couldn't open the browser.".to_owned())?;
    tracing::info!("star prompt answered");
    {
        let state = app.state::<AppState>();
        let mut star = state.star.lock().unwrap();
        star.answer();
        if let Err(error) = star.save(&paths::star_prompt_file()) {
            tracing::warn!(%error, "star prompt save failed");
        }
    }
    let _ = app.emit(STATE_CHANGED, ());
    Ok(())
}

/// The banner's ×: hides it for 30 days the first time, for good the
/// second.
#[tauri::command]
fn close_star_banner(app: AppHandle) {
    {
        let state = app.state::<AppState>();
        let mut star = state.star.lock().unwrap();
        star.close(local_today());
        tracing::info!("star banner closed");
        if let Err(error) = star.save(&paths::star_prompt_file()) {
            tracing::warn!(%error, "star prompt save failed");
        }
    }
    let _ = app.emit(STATE_CHANGED, ());
}

/// Called by the engine after a Transcript was delivered. Counts it toward
/// the star prompt and, for the dictation that crosses the threshold, shows
/// the banner and sends the one notification.
pub(crate) fn dictation_delivered(app: &AppHandle) {
    let enabled = app.state::<AppState>().settings.lock().unwrap().star_prompt;
    let today = local_today();
    let notify = {
        let state = app.state::<AppState>();
        let mut star = state.star.lock().unwrap();
        let before = star.clone();
        let notify = star.record(today, enabled);
        if *star != before
            && let Err(error) = star.save(&paths::star_prompt_file())
        {
            tracing::warn!(%error, "star prompt save failed");
        }
        notify
    };
    if notify {
        tracing::info!("star prompt shown");
        notify_star(app);
        let _ = app.emit(STATE_CHANGED, ());
    }
}

/// The one star notification, sent once ever. It carries no actions: the
/// window's banner holds the two answers. A failure only logs; the banner
/// still shows.
fn notify_star(app: &AppHandle) {
    let shown = app
        .notification()
        .builder()
        .title("Enjoying Voisu?")
        .body("A GitHub star helps other people find it.")
        .show();
    if let Err(error) = shown {
        tracing::warn!(%error, "star notification not shown");
    }
}

#[derive(Serialize)]
struct SaveOutcome {
    saved: bool,
    /// One result per provider this save involved; `null` for the others.
    groq: Option<KeyResult>,
    deepgram: Option<KeyResult>,
    narilabs: Option<KeyResult>,
}

/// Checks and stores pasted keys. Setup passes the `cloud_model` it
/// finishes with: that model's keys must then all pass, and the model is
/// saved with them. Instant goes through `set_cloud_model`, so a stored Nari
/// Labs key is checked live too. The API keys page passes none: only the
/// pasted key is checked and stored.
#[tauri::command]
async fn save_keys(
    app: AppHandle,
    groq: Option<String>,
    deepgram: Option<String>,
    narilabs: Option<String>,
    cloud_model: Option<CloudModel>,
) -> Result<SaveOutcome, String> {
    if cloud_model == Some(CloudModel::Instant) {
        let narilabs = match set_cloud_model(app, CloudModel::Instant, narilabs).await {
            Ok(_) => setup::status_result(Provider::Narilabs, ProviderKeyStatus::Valid),
            Err(refusal) if refusal.reason == "save" => return Err(refusal.message),
            Err(refusal) => KeyResult::invalid(refusal.message),
        };
        return Ok(SaveOutcome {
            saved: narilabs.passes(),
            groq: None,
            deepgram: None,
            narilabs: Some(narilabs),
        });
    }
    let mut store = CredentialManagerStore;
    let mut input = |pasted: Option<String>, provider: Provider| KeyInput {
        pasted,
        saved: store.has_key(provider),
    };
    let inputs = KeyInputs {
        groq: input(groq, Provider::Groq),
        deepgram: input(deepgram, Provider::Deepgram),
        narilabs: input(narilabs, Provider::Narilabs),
        required: cloud_model.map_or(&[][..], setup::required_providers),
    };
    let evaluation = setup::evaluate(inputs, |provider, credential| async move {
        ProviderHttpClient.check(provider, credential).await
    })
    .await;
    let state_of = |result: &Option<KeyResult>| result.as_ref().map(|result| result.state);
    // Statuses only: the outcome never includes key material.
    tracing::info!(
        groq = ?state_of(&evaluation.groq),
        deepgram = ?state_of(&evaluation.deepgram),
        narilabs = ?state_of(&evaluation.narilabs),
        "key check"
    );

    let all_pass = evaluation.all_pass();
    let mut saved = !evaluation.to_store.is_empty();
    let mut written = Vec::new();
    let mut failed = None;
    for (provider, credential) in evaluation.to_store {
        if let Err(error) = store.replace(provider, credential) {
            tracing::error!(
                diagnostic = error.diagnostic(),
                ?provider,
                "key save failed"
            );
            failed = Some(provider);
            break;
        }
        written.push(provider);
    }
    if let Some(provider) = failed {
        if !written.is_empty() {
            on_keys_saved(&app);
        }
        let also = if written.is_empty() {
            ""
        } else {
            " The other key was saved."
        };
        return Err(format!(
            "{KEY_STORE} refused to save the {} key.{also}",
            setup::provider_name(provider)
        ));
    }
    // Setup's model takes effect once its keys are in place.
    if let Some(model) = cloud_model.filter(|_| all_pass) {
        try_update_settings(&app, |settings| settings.cloud_model = model)?;
        tracing::info!(?model, "cloud model");
        saved = true;
    }
    // A new Nari key may fix what the Home failure line shows.
    if written.contains(&Provider::Narilabs) {
        engine::set_instant_failure(&app, None);
    }
    if saved {
        tracing::info!(written = written.len(), "keys saved");
        on_keys_saved(&app);
    }
    Ok(SaveOutcome {
        saved,
        groq: evaluation.groq,
        deepgram: evaluation.deepgram,
        narilabs: evaluation.narilabs,
    })
}

const ACCURATE_NEEDS_KEYS: &str =
    "Accurate needs your Groq and Deepgram keys. Add them in API keys.";

/// Switches the cloud model; the next Recording uses it, one in flight keeps
/// its own. Instant switches only on a passing live check of the Nari Labs
/// key: `narilabs_key` when the window pasted one (stored once it passes),
/// else the stored key. Accurate needs both its keys stored. A refusal
/// changes nothing, and no key is ever deleted.
#[tauri::command]
async fn set_cloud_model(
    app: AppHandle,
    model: CloudModel,
    narilabs_key: Option<String>,
) -> Result<CloudModel, ModelRefusal> {
    let mut store = CredentialManagerStore;
    let commit = || try_update_settings(&app, |settings| settings.cloud_model = model).map(drop);
    match model {
        CloudModel::Accurate if !setup::keys_ready(model, |p| store.has_key(p)) => {
            return Err(ModelRefusal::new("needsKeys", ACCURATE_NEEDS_KEYS));
        }
        CloudModel::Accurate => commit().map_err(|message| ModelRefusal::new("save", message))?,
        CloudModel::Instant => {
            let check = |credential| async move {
                ProviderHttpClient
                    .check(Provider::Narilabs, credential)
                    .await
            };
            setup::use_instant(&mut store, narilabs_key, check, commit).await?
        }
    }
    tracing::info!(?model, "cloud model");
    engine::set_instant_failure(&app, None);
    on_keys_saved(&app);
    Ok(model)
}

/// After keys are written: refresh the tray and, once both keys are stored
/// for the first time, switch Start at login on. The default counts as
/// applied only when Windows confirms it, so a failed write retries on the
/// next save.
fn on_keys_saved(app: &AppHandle) {
    let state = app.state::<AppState>();
    let ready = keys_ready(app);
    refresh_tray(app);
    let pending = ready && !state.settings.lock().unwrap().autostart_default_applied;
    if pending && apply_autostart(app, true) {
        let mut settings = state.settings.lock().unwrap();
        settings.autostart_default_applied = true;
        if let Err(error) = settings.save(&paths::settings_file()) {
            tracing::warn!(%error, "settings save failed");
        }
    }
    let _ = app.emit(STATE_CHANGED, ());
}

#[tauri::command]
fn set_autostart(app: AppHandle, enabled: bool) -> bool {
    apply_autostart(&app, enabled)
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum KeyPage {
    Groq,
    Deepgram,
    Narilabs,
}

/// Opens a fixed provider page; the webview cannot choose the URL.
#[tauri::command]
fn open_key_page(app: AppHandle, provider: KeyPage) -> Result<(), String> {
    let url = match provider {
        KeyPage::Groq => "https://console.groq.com/keys",
        KeyPage::Deepgram => "https://console.deepgram.com/",
        KeyPage::Narilabs => "https://app.narilabs.com/keys",
    };
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|_| "Couldn't open the browser.".to_owned())
}

/// The Windows setup guide on the project site; fixed like the key pages.
const GUIDE_URL: &str = "https://anuraj-dev.github.io/voisu/docs/windows-setup.html";

#[tauri::command]
fn open_guide(app: AppHandle) -> Result<(), String> {
    app.opener()
        .open_url(GUIDE_URL, None::<&str>)
        .map_err(|_| "Couldn't open the browser.".to_owned())
}

/// Opens the local log folder in Explorer or Finder; the logs never leave this PC
/// unless the user sends them (ADR 0006).
#[tauri::command]
fn open_logs(app: AppHandle) -> Result<(), String> {
    let dir = paths::log_dir();
    app.opener()
        .open_path(dir.to_string_lossy(), None::<&str>)
        .map_err(|_| "Couldn't open the logs folder.".to_owned())
}

/// Asks macOS for one privacy permission, then opens its pane of System
/// Settings so the user can switch Voisu on. The pane is one of three fixed
/// links; the webview cannot choose the URL.
#[tauri::command]
fn open_permission_settings(app: AppHandle, pane: Pane) -> Result<(), String> {
    tracing::info!(?pane, "opening privacy settings");
    permissions::request(pane);
    let _ = app.emit(STATE_CHANGED, ());
    app.opener()
        .open_url(pane.url(), None::<&str>)
        .map_err(|_| "Couldn't open System Settings.".to_owned())
}

/// The window's "Restart to update": the tray item's install path.
#[tauri::command]
fn install_update(app: AppHandle) -> Result<(), String> {
    let result = updater::install(&app, true);
    // Reached only when the installer did not start; the window rereads
    // whether the update is still pending.
    let _ = app.emit(STATE_CHANGED, ());
    result
}

/// Wires hook → gesture thread → engine. The engine reports each finished
/// Recording back to the gesture thread, which is created after it, so the
/// sink reads the trigger from a cell filled once both exist.
fn start_dictation(app: &AppHandle) {
    let chord = app.state::<AppState>().settings.lock().unwrap().hotkey;
    let trigger_cell: std::sync::Arc<OnceLock<trigger::Trigger>> = Default::default();
    let sink_cell = std::sync::Arc::clone(&trigger_cell);
    let engine = engine::start(
        app,
        std::sync::Arc::new(move |id| {
            if let Some(trigger) = sink_cell.get() {
                trigger.ended(id);
            }
        }),
    );
    let trigger = match trigger::spawn(engine) {
        Ok(trigger) => trigger,
        Err(error) => {
            tracing::error!(%error, "gesture thread failed to start");
            return;
        }
    };
    let _ = trigger_cell.set(trigger.clone());
    #[cfg(any(windows, target_os = "macos"))]
    {
        // The window's "needs a restart" line follows `hook_ok`.
        let health_app = app.clone();
        let health_changed = move || {
            let _ = health_app.emit(STATE_CHANGED, ());
        };
        if let Err(error) = platform::hotkey::install(trigger, chord, health_changed) {
            tracing::error!(%error, "keyboard hook failed to start");
            let _ = app.emit(STATE_CHANGED, ());
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    drop((trigger, chord));
}

pub fn run() {
    logging::init(&paths::log_dir());
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "Voisu starting");

    let app = tauri::Builder::default()
        // Registered first so a second launch exits before anything else
        // starts, and focuses the running instance's window instead.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_settings(app)
        }))
        // Start at login: the HKCU Run key on Windows; on macOS the plugin's
        // default, a LaunchAgent plist in ~/Library/LaunchAgents.
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .app_name("Voisu")
                .arg(AUTOSTART_ARG)
                .build(),
        )
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(updater::UpdaterState::default())
        .manage(AppState {
            settings: Mutex::new(Settings::load(&paths::settings_file())),
            star: Mutex::new(StarPrompt::load(&paths::star_prompt_file())),
            tray: OnceLock::new(),
        })
        .manage(local::LocalState::default())
        .invoke_handler(tauri::generate_handler![
            get_state,
            save_keys,
            set_cloud_model,
            set_autostart,
            set_auto_paste,
            start_overlay_move,
            finish_overlay_move,
            overlay_layout,
            overlay_layout_drawn,
            drag_overlay,
            reset_overlay_position,
            set_boost_words,
            set_tone,
            set_keep_mic_ready,
            set_trigger_key,
            open_key_page,
            open_guide,
            open_logs,
            open_permission_settings,
            install_update,
            set_star_prompt,
            mark_version_seen,
            star_on_github,
            close_star_banner,
            engine::last_transcript,
            local::set_mode,
            local::set_local_model,
            local::download_local_model,
            local::cancel_local_download,
            local::remove_local_model
        ])
        .setup(|app| {
            // A menu bar app: no Dock icon and no app menu; the tray opens
            // the window (Info.plist's LSUIElement says the same at launch).
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            let handle = app.handle();
            // Local mode dictates without the Cloud keys.
            let ready = local::dictation_ready(handle);
            let chord = app.state::<AppState>().settings.lock().unwrap().hotkey;
            let tray = tray::build(
                handle,
                ready,
                autostart_enabled(handle),
                trigger_label(chord),
            )?;
            let _ = app.state::<AppState>().tray.set(tray);
            {
                let settings = app.state::<AppState>().settings.lock().unwrap().clone();
                overlay::set_position(settings.overlay_position);
            }
            overlay::init(handle)?;
            let at_login = std::env::args().any(|arg| arg == AUTOSTART_ARG);
            tracing::info!(dictation_ready = ready, at_login, "startup");
            if setup::should_open_window(at_login, ready) {
                show_settings(handle);
            }
            start_dictation(handle);
            // Probes the GPU, then loads the Local worker if Local is on.
            local::start(handle);
            updater::start(handle);
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window hides it; Voisu keeps running in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
                // Closing Settings mid-move cancels it, so the overlay never
                // stays grabbable with no Done button in reach.
                if window.label() == SETTINGS_WINDOW {
                    overlay::cancel_move(window.app_handle());
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("Voisu failed to start");

    app.run(|app, event| match event {
        // Only the tray's Quit (an explicit exit code) ends the process.
        RunEvent::ExitRequested {
            code: None, api, ..
        } => api.prevent_exit(),
        RunEvent::Exit => {
            tracing::info!("Voisu exiting");
            // Keep microphone ready: the mic closes with the app.
            if let Some(ready) = app.try_state::<platform::capture::ReadyMic>() {
                ready.shutdown();
            }
            // A clean shutdown, so the worker never sees its pipe vanish.
            local::shutdown(app, std::time::Duration::from_secs(3));
        }
        _ => {}
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_learns_the_trigger_key_its_warnings_and_whether_it_is_the_default() {
        let default = UiTrigger::of(TriggerChord::default());
        let expected = if cfg!(target_os = "macos") {
            "Ctrl+Alt"
        } else {
            "Ctrl+Win"
        };
        assert_eq!(default.key, expected);
        assert!(default.is_default && default.warnings.is_empty());
        let warned = trigger_key::presets()
            .iter()
            .find(|preset| preset.warning.is_some())
            .expect("a preset with a warning");
        let other = UiTrigger::of(warned.chord);
        assert!(!other.is_default);
        assert_eq!(other.warnings[0], warned.warning.unwrap());
    }

    #[test]
    fn the_window_offers_every_preset_default_first_as_set_trigger_key_takes_it() {
        let presets = ui_presets();
        assert_eq!(presets.len(), trigger_key::presets().len());
        assert_eq!(presets[0].key, TriggerChord::default().to_string());
        for preset in &presets {
            let chord = TriggerChord::try_from(preset.key.clone()).expect(&preset.key);
            assert_eq!(UiTrigger::of(chord).key, preset.key);
        }
        let (index, expected) = if cfg!(target_os = "macos") {
            (2, r#"{"key":"Right Win","name":"Right Cmd"}"#)
        } else {
            (3, r#"{"key":"CapsLock","name":"Caps Lock"}"#)
        };
        let json = serde_json::to_string(&presets[index]).unwrap();
        assert_eq!(json, expected);
    }
}
