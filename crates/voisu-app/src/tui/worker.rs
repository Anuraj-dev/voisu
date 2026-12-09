//! The off-thread half: everything that can block runs here, so the render
//! thread never waits on a socket, a keyring or the network.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use voisu_core::{
    AsrMode, Command, Credential, DiagnosticRecord, KeyDiagnosis, KeyLocation, NarilabsFailure,
    Provider, ProviderKeyStatus, SecretStore, Transcript,
};

use crate::config;
use crate::daemon_client::{DaemonClientError, PROTOCOL_MISMATCH_CODE, send_command};
use crate::history_view::{self, RenderStyle};
use crate::instant_gate::{self, StoredKey};
use crate::service::{UserServiceAction, manage_user_service};
use crate::setup::{KeyValidator, LiveKeyValidator};
use crate::setup_engine::ConsentedStatus;
use crate::system::{ClipboardBoundary, SecretToolStore, WlClipboard};

use crate::setup_consented::LocalModelChange;

use super::model::{
    AgreedDownload, DaemonSnapshot, HistoryItem, Job, Refresh, Reply, ServiceVerb, SettingsRow,
    SettingsSnapshot, StatusPoll, Tone, delivery_label, engine_label, layout_label,
    local_model_label, local_switch_allowed, tone_label, trigger_key_value, writing_label,
};
use super::text;

const STATUS_INTERVAL: Duration = Duration::from_millis(500);
/// The daemon caches keys for five minutes (`CREDENTIAL_CACHE_TTL`).
const KEY_APPLIES: &str = "Applies within 5 min or on restart.";

/// The two job queues. Slow work has its own thread so a doctor run on a bad
/// network cannot delay a settings change.
pub struct Workers {
    fast: Sender<Job>,
    slow: Sender<Job>,
    replies: Sender<Reply>,
}

impl Workers {
    pub fn start(replies: Sender<Reply>) -> Self {
        let (fast, fast_jobs) = channel();
        let (slow, slow_jobs) = channel();
        spawn_lane(fast_jobs, replies.clone());
        spawn_lane(slow_jobs, replies.clone());
        let poll_replies = replies.clone();
        thread::spawn(move || poll_status(&poll_replies));
        Self {
            fast,
            slow,
            replies,
        }
    }

    pub fn submit(&self, job: Job) {
        // Once per session, and it may wait out its whole network deadline:
        // a thread of its own, so no queued job waits behind it.
        // A Local model download takes minutes; nothing waits behind it either.
        if matches!(
            job,
            Job::CheckUpdate
                | Job::MoveOverlay
                | Job::SetLocalModel {
                    agreed: Some(_),
                    ..
                }
        ) {
            let replies = self.replies.clone();
            thread::spawn(move || execute(job, &replies));
            return;
        }
        let lane = if job.is_slow() {
            &self.slow
        } else {
            &self.fast
        };
        // A closed lane means the process is on its way out.
        let _ = lane.send(job);
    }
}

fn spawn_lane(jobs: Receiver<Job>, replies: Sender<Reply>) {
    thread::spawn(move || {
        while let Ok(job) = jobs.recv() {
            execute(job, &replies);
        }
    });
}

fn poll_status(replies: &Sender<Reply>) {
    loop {
        if replies.send(Reply::Status(status_poll())).is_err() {
            return;
        }
        thread::sleep(STATUS_INTERVAL);
    }
}

pub(crate) fn status_poll() -> StatusPoll {
    match send_command(Command::Status) {
        Ok(response) if response.ok => match response.state {
            Some(state) => StatusPoll::Up(DaemonSnapshot {
                state,
                asr: response.asr_mode,
            }),
            None => StatusPoll::Failed,
        },
        Ok(_) => StatusPoll::Failed,
        Err(DaemonClientError::Failed {
            code: PROTOCOL_MISMATCH_CODE,
            ..
        }) => StatusPoll::Mismatch,
        Err(DaemonClientError::Failed { .. }) => StatusPoll::Failed,
        Err(DaemonClientError::Unavailable | DaemonClientError::Socket(_)) => {
            StatusPoll::Unavailable
        }
    }
}

/// Runs one job and sends what it learned. Every path that can change state goes
/// through the same library call its CLI command uses.
pub fn execute(job: Job, replies: &Sender<Reply>) {
    let send = |reply| {
        let _ = replies.send(reply);
    };
    match job {
        Job::LoadSettings => send(Reply::Settings(load_settings())),
        Job::Doctor => {
            // Setup state is local and instant, while doctor may need the network.
            send(Reply::SetupNeeded(setup_needed()));
            send(Reply::Doctor(crate::doctor::collect_rows()));
        }
        Job::LoadHistory => send(Reply::History(load_history())),
        Job::LoadDictionary => send(Reply::Dictionary(crate::dictionary::user_terms())),
        Job::LoadShortcut => send(Reply::Shortcut(load_shortcut())),
        Job::CheckUpdate => send(Reply::UpdateAvailable(
            crate::update_notice::check_daily_now(),
        )),
        // The daemon reads Delivery and Deepgram once at start, Layout and Tone
        // per Recording, and Writing per Recording except Intent
        // Reconstruction, which is chosen at start.
        Job::SetDelivery(mode) => send(applied_setting(
            config::set_delivery_mode(mode),
            format!("Delivery set to {}.", delivery_label(mode)),
            "Restart Voisu to apply.",
            &[
                Refresh::Settings,
                Refresh::Doctor,
                Refresh::PendingRestart(SettingsRow::Delivery),
            ],
        )),
        Job::SetWriting(mode) => send(applied_setting(
            config::set_writing_mode(mode),
            format!("Writing set to {}.", writing_label(mode)),
            "Restart Voisu to apply it fully.",
            // The daemon builds its Intent Reconstruction check once, at start.
            &[
                Refresh::Settings,
                Refresh::Doctor,
                Refresh::PendingRestart(SettingsRow::Writing),
            ],
        )),
        Job::SetRendering(policy) => send(applied_setting(
            config::set_rendering_policy(policy),
            format!("Layout set to {}.", layout_label(policy)),
            "It applies to your next Recording.",
            &[Refresh::Settings, Refresh::Doctor],
        )),
        Job::SetTone(tone) => send(applied_setting(
            config::set_tone(tone),
            format!("Tone set to {}.", tone_label(tone)),
            "It applies to your next Recording.",
            &[Refresh::Settings, Refresh::Doctor],
        )),
        Job::SetDeepgram(enabled) => send(applied_setting(
            config::set_deepgram_enabled(enabled),
            format!("Deepgram turned {}.", if enabled { "on" } else { "off" }),
            "Restart Voisu to apply.",
            &[
                Refresh::Settings,
                Refresh::Doctor,
                Refresh::PendingRestart(SettingsRow::Deepgram),
            ],
        )),
        Job::SetLocalIdleUnload(after) => send(applied_setting(
            config::set_local_idle_unload(after),
            format!(
                "Local unload set to {}.",
                config::local_idle_unload_label(after)
            ),
            "It applies within 30 seconds.",
            &[Refresh::Settings],
        )),
        Job::SetLocalDevice(device) => send(applied_setting(
            config::set_local_device(device),
            format!("Local device set to {}.", device.as_str()),
            "It applies the next time the Local model loads.",
            &[Refresh::Settings],
        )),
        Job::SetOverlayPosition(position) => send(applied_setting(
            config::set_overlay_position(position),
            if position == config::OverlayPosition::DEFAULT {
                "Overlay position reset to the bottom centre.".to_owned()
            } else {
                format!("Overlay position set to {position}.")
            },
            "The pill moves there now.",
            &[Refresh::Settings],
        )),
        Job::MoveOverlay => send(move_overlay(|| {
            send(Reply::Applied {
                kind: Tone::Plain,
                text: "Drag the pill on screen. ✓ or Enter saves, ✗ or Esc cancels.".to_owned(),
                refresh: &[],
            });
        })),
        Job::SetLocalModel { model, agreed } => send(set_local_model(model, agreed)),
        Job::SetUpdateCheck(on) => send(applied_setting(
            config::set_switch(config::Switch::UpdateCheck, on),
            format!("Update check turned {}.", if on { "on" } else { "off" }),
            if on {
                "Voisu checks once a day."
            } else {
                "Voisu won't check by itself."
            },
            &[Refresh::Settings],
        )),
        Job::SetCloudModel(model) => send(applied_setting(
            config::set_cloud_model(model),
            format!("Cloud model set to {}.", model.label()),
            "Your next Recording uses it.",
            &[Refresh::Settings, Refresh::Doctor],
        )),
        Job::SetStarPrompt(on) => send(applied_setting(
            config::set_switch(config::Switch::StarPrompt, on),
            format!("Star prompt turned {}.", if on { "on" } else { "off" }),
            if on {
                "Voisu may ask after a few days of use."
            } else {
                "Voisu won't ask again."
            },
            &[Refresh::Settings],
        )),
        Job::UseInstant => {
            for reply in use_instant(
                &mut LiveKeyValidator,
                &mut SecretToolStore,
                &mut config::set_cloud_model,
            ) {
                send(reply);
            }
        }
        Job::SaveInstantKey { credential } => {
            for reply in save_instant_key(
                credential,
                &mut LiveKeyValidator,
                &mut SecretToolStore,
                &mut config::set_cloud_model,
            ) {
                send(reply);
            }
        }
        Job::Star => send(star()),
        Job::CloseStar => send(close_star()),
        Job::DismissInstantNotice => send(dismiss_instant_notice()),
        Job::SetEngine { mode, local_ready } => send(set_engine(mode, local_ready)),
        Job::AddTerm(term) => send(dictionary_result(
            crate::dictionary::add_user_term(&term),
            format!("Added \"{term}\"."),
            format!("\"{term}\" is already in your dictionary."),
        )),
        Job::RemoveTerm(term) => send(dictionary_result(
            crate::dictionary::remove_user_term(&term),
            format!("Removed \"{term}\"."),
            format!("\"{term}\" wasn't in your dictionary."),
        )),
        Job::SaveKey {
            provider,
            credential,
        } => {
            let (kind, text) = save_key(
                provider,
                credential,
                &mut LiveKeyValidator,
                &mut SecretToolStore,
            );
            send(Reply::KeyChecked { kind, text });
        }
        Job::Copy(text) => send(copy(text)),
        Job::Service(verb) => send(run_service(verb)),
    }
}

fn load_settings() -> SettingsSnapshot {
    let star_prompt = config::switch(config::Switch::StarPrompt);
    let cloud_model = config::cloud_model();
    // A legacy `clipboard` means different things in different sessions, and
    // this terminal may not be in the service's session, so it is never resolved
    // here.
    let legacy_delivery =
        config::stored_delivery() == Some(config::StoredDelivery::LegacyClipboard);
    SettingsSnapshot {
        engine: if crate::local_setup::is_local_mode() {
            AsrMode::Local
        } else {
            AsrMode::Cloud
        },
        delivery: if legacy_delivery {
            config::DeliveryMode::Paste
        } else {
            config::delivery_mode()
        },
        legacy_delivery,
        writing: config::writing_mode(),
        rendering: config::rendering_policy(),
        tone: config::tone(),
        deepgram: config::deepgram_enabled(),
        cloud_model,
        local_idle_unload: config::local_idle_unload(),
        local_device: config::local_device(),
        local_model: config::local_model(),
        overlay_position: config::overlay_position(),
        installed_tier: match crate::setup_consented::production_consented_status() {
            ConsentedStatus::Installed { entry_id, .. } => {
                crate::local_model::tier_of_entry_id(&entry_id)
            }
            _ => None,
        },
        update_check: config::switch(config::Switch::UpdateCheck),
        star_prompt,
        // Judged against today on every read, so a line closed 30 days ago
        // comes back without waiting for a dictation.
        star_line: crate::star_prompt::state_path()
            .is_some_and(|path| crate::star_prompt::line_shows(&path, star_prompt, &today())),
        instant_notice: crate::instant_notice::line_shows(
            crate::instant_notice::state_path().as_deref(),
            !crate::local_setup::is_local_mode(),
            cloud_model,
        ),
        // Two keyring lookups, so only while a failing Instant could use them.
        accurate_keys: cloud_model == config::CloudModel::Instant
            && accurate_keys_stored(&mut SecretToolStore),
    }
}

/// Accurate keys are stored, by the rule Setup uses: the condition for
/// switching back to Accurate from a failing Instant.
fn accurate_keys_stored(store: &mut dyn SecretStore) -> bool {
    let mut found = |provider| matches!(store.diagnose(provider), KeyDiagnosis::Found { .. });
    crate::setup::accurate_keys_ready(
        found(Provider::Groq),
        found(Provider::Deepgram),
        config::deepgram_enabled(),
    )
}

/// Records that the Instant introduction was answered. Quiet when it saves:
/// the Home line is already gone.
fn dismiss_instant_notice() -> Reply {
    let saved = crate::instant_notice::state_path()
        .ok_or_else(|| "no state folder".to_owned())
        .and_then(|path| {
            crate::instant_notice::mark_done(&path).map_err(|error| error.to_string())
        });
    match saved {
        Ok(()) => Reply::Settings(load_settings()),
        Err(error) => Reply::Applied {
            kind: Tone::Caution,
            text: format!("Couldn't save that: {error}"),
            refresh: &[Refresh::Settings],
        },
    }
}

/// The switch `voisu local-model` runs. Without `agreed`, a tier that is not
/// installed only asks; the TUI's `y` is the yes the CLI's prompt takes, and
/// it holds only for the download it named.
fn set_local_model(model: config::LocalModel, agreed: Option<AgreedDownload>) -> Reply {
    use crate::local_model::SilentProgress;
    use crate::setup_consented::{
        plan_local_model_probed, production_consented_status, production_install_with,
        production_save_local_model, production_sweep_replaced,
    };
    let installed = production_consented_status();
    let plan = plan_local_model_probed(
        model,
        config::local_device(),
        &installed,
        crate::local_worker::whisper_cpp_finds_gpu,
    );
    let mut io = AgreedIo::default();
    let status = match local_model_step(model, agreed, plan) {
        Ok(plan) => {
            let downloads = matches!(plan, LocalModelChange::Download { .. });
            let status = crate::setup_consented::run_local_model_switch(
                &mut io,
                true,
                model,
                plan,
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.as_secs()),
                production_save_local_model,
                // Never the terminal progress bar: it would draw over the TUI.
                |consent, device| {
                    production_install_with(consent, device, |_| Box::new(SilentProgress))
                },
                production_sweep_replaced,
            );
            (status, downloads)
        }
        Err(reply) => return reply,
    };
    local_model_reply(status, &io.lines)
}

/// Whether the planned switch may run now. A missing tier without consent
/// asks for it; consent to a different download than the plan needs now
/// (the device or the setting changed meanwhile) downloads nothing.
fn local_model_step(
    model: config::LocalModel,
    agreed: Option<AgreedDownload>,
    plan: LocalModelChange,
) -> Result<LocalModelChange, Reply> {
    use crate::setup_consented::local_model_question;
    if let LocalModelChange::Download { tier, device } = plan {
        let needed = AgreedDownload { tier, device };
        match agreed {
            None => {
                return Err(Reply::LocalModelConsent {
                    model,
                    download: needed,
                    text: local_model_question(tier, device),
                });
            }
            Some(agreed) if agreed != needed => {
                return Err(Reply::LocalModelDone {
                    kind: Tone::Caution,
                    text: format!(
                        "Nothing downloaded: {} now needs {}, not the download you agreed to. Pick it again.",
                        local_model_label(model),
                        tier.label(device.on_gpu())
                    ),
                });
            }
            Some(_) => {}
        }
    }
    Ok(plan)
}

/// The toast for a finished switch: a warning if the flow gave one, else
/// what it said last after a download, or first for an installed tier.
fn local_model_reply(
    (status, downloaded): (crate::setup_consented::LocalRemoveStatus, bool),
    lines: &[String],
) -> Reply {
    use crate::setup_consented::LocalRemoveStatus;
    let (kind, text) = match status {
        LocalRemoveStatus::Success => {
            match lines.iter().find(|line| line.starts_with("Warning:")) {
                Some(warning) => (Tone::Caution, warning.clone()),
                None => (
                    Tone::Success,
                    if downloaded {
                        lines.last()
                    } else {
                        lines.first()
                    }
                    .cloned()
                    .unwrap_or_default(),
                ),
            }
        }
        LocalRemoveStatus::Usage(message) => (Tone::Failure, message.to_owned()),
        LocalRemoveStatus::Failed(message) => (Tone::Failure, message),
    };
    Reply::LocalModelDone { kind, text }
}

/// The TUI's side of the CLI flow: it keeps what the flow says, and answers
/// yes, which the user already gave at the TUI's own prompt.
#[derive(Default)]
struct AgreedIo {
    lines: Vec<String>,
}

impl crate::setup::WizardIo for AgreedIo {
    fn writeln(&mut self, line: &str) {
        self.lines.push(line.to_owned());
    }

    fn prompt_line(&mut self, _prompt: &str) -> Option<String> {
        Some("y".to_owned())
    }

    fn prompt_secret(&mut self, _prompt: &str) -> Option<String> {
        None
    }
}

/// Opens the repository page and answers the star prompt for good.
fn star() -> Reply {
    use crate::star_prompt;
    let path = star_prompt::state_path();
    let starred = star_prompt::star(path.as_deref(), star_prompt::open_in_browser);
    let mut text = if starred.opened {
        "Opened GitHub. Thank you!".to_owned()
    } else {
        format!("Open {} to star Voisu. Thank you!", star_prompt::REPO_URL)
    };
    let kind = if starred.saved.is_ok() {
        Tone::Success
    } else {
        text.push_str(" Voisu could not save that, so it may ask again.");
        Tone::Caution
    };
    Reply::Applied {
        kind,
        text,
        refresh: &[Refresh::Settings],
    }
}

fn today() -> String {
    crate::star_prompt::local_date(crate::update_notice::unix_now())
}

/// Closes the Home star line: hidden for 30 days the first time, for good
/// the second.
fn close_star() -> Reply {
    use crate::star_prompt;
    let closed = star_prompt::state_path()
        .ok_or_else(|| "no state folder".to_owned())
        .and_then(|path| star_prompt::close(&path, &today()).map_err(|error| error.to_string()));
    let (kind, text) = match closed {
        Ok(state) if state.closes >= 2 => (Tone::Plain, "Voisu won't ask again.".to_owned()),
        Ok(_) => (
            Tone::Plain,
            format!(
                "Hidden. Voisu may ask once more in {} days.",
                star_prompt::RETURN_AFTER_DAYS
            ),
        ),
        Err(error) => (Tone::Caution, format!("Couldn't save that: {error}")),
    };
    Reply::Applied {
        kind,
        text,
        refresh: &[Refresh::Settings],
    }
}

/// Setup has not run when Cloud mode has no key stored for the chosen model:
/// neither Groq nor Deepgram on Accurate, the Nari Labs key on Instant. A
/// locked or missing keyring is a different problem, and the doctor reports it.
fn setup_needed() -> bool {
    if crate::local_setup::is_local_mode() {
        return false;
    }
    let providers: &[Provider] = match config::cloud_model() {
        config::CloudModel::Accurate => &[Provider::Groq, Provider::Deepgram],
        config::CloudModel::Instant => &[Provider::Narilabs],
    };
    keys_missing(&mut SecretToolStore, providers)
}

fn keys_missing(store: &mut dyn SecretStore, providers: &[Provider]) -> bool {
    providers
        .iter()
        .all(|provider| matches!(store.diagnose(*provider), KeyDiagnosis::Absent))
}

fn client_error_message(error: DaemonClientError) -> String {
    match error {
        DaemonClientError::Unavailable => {
            "Voisu isn't running, so your History can't be read yet.".to_owned()
        }
        DaemonClientError::Socket(message) | DaemonClientError::Failed { message, .. } => message,
    }
}

fn load_history() -> Result<Vec<HistoryItem>, String> {
    let response = send_command(Command::History).map_err(client_error_message)?;
    if !response.ok {
        return Err(response.message);
    }
    let now_ms = wall_clock_ms();
    let mut items: Vec<HistoryItem> = response
        .history
        .unwrap_or_default()
        .iter()
        .map(|record| history_item(record, now_ms))
        .collect();
    items.sort_by_key(|item| std::cmp::Reverse(item.recorded_at_ms));
    Ok(items)
}

/// Reduces a diagnostic record to what the tab shows, using the same wording
/// `voisu history` uses. Everything is sanitized here, once, at the boundary.
pub fn history_item(record: &DiagnosticRecord, now_ms: u64) -> HistoryItem {
    let value = serde_json::to_value(record).unwrap_or_default();
    let transcript = record
        .final_transcript
        .as_deref()
        .map(text::clean_block)
        .filter(|transcript| !transcript.trim().is_empty());
    let failure = transcript.is_none().then(|| {
        let reason = history_view::failure_reason(&value)
            .unwrap_or_else(|| "Voisu didn't say why.".to_owned());
        format!(
            "No Transcript. {}",
            text::capitalized(&text::clean_line(&reason))
        )
    });
    HistoryItem {
        recorded_at_ms: record.recorded_at_unix_ms,
        transcript,
        failure,
        providers: text::clean_line(&history_view::render_providers(
            &value,
            &RenderStyle::plain(now_ms),
        )),
        nari_failure: record
            .error
            .as_deref()
            .and_then(voisu_core::NarilabsFailure::from_runtime_message),
    }
}

/// `None` only when no daemon answered, so the row never sticks on `Checking…`
/// against a daemon that replied without a Trigger Key.
pub(crate) fn load_shortcut() -> Option<String> {
    match send_command(Command::Shortcut) {
        Ok(response) if response.ok => Some(trigger_key_value(&response.message)),
        Ok(_) | Err(DaemonClientError::Failed { .. }) => Some("Unknown".to_owned()),
        Err(DaemonClientError::Unavailable | DaemonClientError::Socket(_)) => None,
    }
}

/// Runs move mode through the same call `voisu overlay-position move` uses.
fn move_overlay(on_moving: impl FnOnce()) -> Reply {
    use crate::overlay::move_mode::{CancelReason, MoveOutcome};
    let (kind, text) = match crate::overlay::move_mode::move_overlay(on_moving) {
        Ok(MoveOutcome::Saved(position)) => (
            Tone::Success,
            format!("Overlay position saved at {position}."),
        ),
        Ok(MoveOutcome::Cancelled(CancelReason::Timeout)) => (
            Tone::Caution,
            "Move timed out after a minute; the pill stays where it was.".to_owned(),
        ),
        Ok(MoveOutcome::Cancelled(CancelReason::Recording)) => (
            Tone::Caution,
            "Move cancelled: a Recording started.".to_owned(),
        ),
        Ok(MoveOutcome::Cancelled(CancelReason::Unconfirmed)) => (
            Tone::Caution,
            "Move not saved: Voisu didn't answer, so a Recording may have started. \
             The pill stays where it was."
                .to_owned(),
        ),
        Ok(MoveOutcome::Cancelled(_)) => (
            Tone::Plain,
            "Move cancelled; the pill stays where it was.".to_owned(),
        ),
        Err(message) => (Tone::Failure, message),
    };
    Reply::Applied {
        kind,
        text,
        refresh: &[Refresh::Settings],
    }
}

fn applied_setting(
    result: Result<std::path::PathBuf, String>,
    done: String,
    applies: &str,
    refresh: &'static [Refresh],
) -> Reply {
    match result {
        Ok(_) => Reply::Applied {
            kind: Tone::Success,
            text: format!("{done} {applies}"),
            refresh,
        },
        Err(message) => Reply::Applied {
            kind: Tone::Failure,
            text: format!("Nothing changed. {message}"),
            refresh: &[Refresh::Settings],
        },
    }
}

fn set_engine(mode: AsrMode, local_ready: bool) -> Reply {
    if mode == AsrMode::Local
        && !local_switch_allowed(
            local_ready,
            consented_install(crate::setup_consented::production_consented_status()),
        )
    {
        return Reply::Applied {
            kind: Tone::Caution,
            text: "Local isn't ready yet. Choose Run setup to install it.".to_owned(),
            refresh: &[Refresh::Settings],
        };
    }
    match crate::asr_mode::apply_cli_mode(mode) {
        Ok(message) => Reply::Applied {
            kind: Tone::Success,
            text: engine_applied_text(mode, &message),
            refresh: &[Refresh::Settings, Refresh::Doctor],
        },
        Err(error) => Reply::Applied {
            kind: Tone::Failure,
            text: format!("Engine not changed. {}", error.message),
            refresh: &[Refresh::Settings],
        },
    }
}

fn consented_install(status: ConsentedStatus) -> bool {
    matches!(status, ConsentedStatus::Installed { .. })
}

/// An offline change waits for the next daemon start, and the words say so.
fn engine_applied_text(mode: AsrMode, message: &str) -> String {
    let name = engine_label(mode);
    if message.contains(crate::asr_mode::ENGINE_WAITS_FOR_START) {
        format!("Engine set to {name}. It applies when Voisu next starts.")
    } else {
        format!("Engine set to {name}.")
    }
}

fn dictionary_result(result: Result<bool, String>, changed: String, unchanged: String) -> Reply {
    let (kind, text) = match result {
        Ok(true) => (Tone::Success, changed),
        Ok(false) => (Tone::Caution, unchanged),
        Err(message) => (Tone::Failure, message),
    };
    Reply::Applied {
        kind,
        text,
        refresh: &[Refresh::Dictionary],
    }
}

/// Checks a key live and stores it only if the Provider accepts it, the same
/// order Setup uses. Library fallback notices go to a silenced stderr while the
/// interface is up, so where the key landed is reported here instead.
pub fn save_key(
    provider: Provider,
    credential: Credential,
    validator: &mut dyn KeyValidator,
    store: &mut dyn SecretStore,
) -> (Tone, String) {
    let name = text::capitalized(provider.cli_label());
    match validator.validate(provider, &credential) {
        ProviderKeyStatus::Valid => {}
        ProviderKeyStatus::InvalidKey => {
            return (
                Tone::Failure,
                format!("{name} rejected that key. Nothing was saved."),
            );
        }
        ProviderKeyStatus::RateLimited
        | ProviderKeyStatus::QuotaExhausted
        | ProviderKeyStatus::Unreachable => {
            return (
                Tone::Caution,
                format!("Couldn't check that key with {name} right now. Nothing was saved."),
            );
        }
    }
    if store.replace(provider, credential).is_err() {
        return (
            Tone::Failure,
            format!("{name} accepted that key, but it couldn't be stored. Try Run setup."),
        );
    }
    match store.diagnose(provider) {
        KeyDiagnosis::Found {
            location: KeyLocation::PlaintextFile,
            ..
        } => (
            Tone::Caution,
            format!(
                "{name} key saved to a private file, because no keyring is available. {KEY_APPLIES}"
            ),
        ),
        KeyDiagnosis::Found {
            location: KeyLocation::EnvOverride,
            ..
        }
        | KeyDiagnosis::EnvOverrideInvalid => (
            Tone::Caution,
            format!(
                "{name} key saved, but {} overrides it.",
                provider.environment_variable()
            ),
        ),
        _ => (Tone::Success, format!("{name} key saved. {KEY_APPLIES}")),
    }
}

/// Writes the Cloud model; the config in production, a stub in tests.
type CommitModel<'a> = &'a mut dyn FnMut(config::CloudModel) -> Result<std::path::PathBuf, String>;

/// Switches to Instant only when the stored Nari Labs key passes a live
/// check. A missing or failing key opens the key prompt and changes nothing.
fn use_instant(
    validator: &mut dyn KeyValidator,
    store: &mut dyn SecretStore,
    commit: CommitModel<'_>,
) -> Vec<Reply> {
    match instant_gate::check_stored(store, validator) {
        StoredKey::Missing => vec![Reply::InstantNeedsKey(None)],
        StoredKey::Unreadable(message) => vec![key_failed(message)],
        // The stored key is the problem, so the prompt takes a new one and
        // names the failure.
        StoredKey::Fails(failure) if failure != NarilabsFailure::Unreachable => {
            vec![Reply::InstantNeedsKey(Some(failure))]
        }
        StoredKey::Fails(failure) => vec![instant_refused(failure)],
        StoredKey::Passes => vec![instant_committed(commit, "Your next Recording uses it.")],
    }
}

/// Checks a typed Nari Labs key, stores it only if it passes, and then
/// switches to Instant. A key that fails is never stored and the model stays
/// where it was.
fn save_instant_key(
    credential: Credential,
    validator: &mut dyn KeyValidator,
    store: &mut dyn SecretStore,
    commit: CommitModel<'_>,
) -> Vec<Reply> {
    if let Some(failure) = instant_gate::check(validator, &credential) {
        return vec![instant_refused(failure)];
    }
    if store.replace(Provider::Narilabs, credential).is_err() {
        return vec![key_failed(
            "Nari Labs accepted that key, but it couldn't be stored. Try Run setup.",
        )];
    }
    vec![
        Reply::KeyChecked {
            kind: Tone::Success,
            text: format!("Nari Labs key saved. {KEY_APPLIES}"),
        },
        // The daemon may still hold an older key for a few minutes.
        instant_committed(commit, KEY_APPLIES),
    ]
}

/// A failed check ends the attempt; `KeyChecked` also clears the row's
/// `Checking…` and refreshes the doctor.
fn key_failed(text: &str) -> Reply {
    Reply::KeyChecked {
        kind: Tone::Failure,
        text: text.to_owned(),
    }
}

fn instant_refused(failure: NarilabsFailure) -> Reply {
    key_failed(failure.key_check_message())
}

fn instant_committed(commit: CommitModel<'_>, when: &str) -> Reply {
    applied_setting(
        commit(config::CloudModel::Instant),
        format!(
            "Cloud model set to {}.",
            config::CloudModel::Instant.label()
        ),
        when,
        &[Refresh::Settings, Refresh::Doctor],
    )
}

fn copy(transcript: String) -> Reply {
    let failed = |text: String| Reply::Applied {
        kind: Tone::Failure,
        text,
        refresh: &[],
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return failed("Couldn't copy that Transcript.".to_owned());
    };
    let mut clipboard = WlClipboard;
    match runtime.block_on(clipboard.preserve(&Transcript(transcript))) {
        Ok(()) => Reply::Applied {
            kind: Tone::Success,
            text: "Transcript copied.".to_owned(),
            refresh: &[],
        },
        Err(error) => failed(format!("Couldn't copy. {}.", error.public_message())),
    }
}

fn run_service(verb: ServiceVerb) -> Reply {
    let (action, done, verb_word) = match verb {
        ServiceVerb::Start => (UserServiceAction::Start, "Voisu started.", "start"),
        ServiceVerb::Restart => (UserServiceAction::Restart, "Voisu restarted.", "restart"),
    };
    let (kind, text) = match manage_user_service(action) {
        Ok(report) if report.exit_code == 0 => (Tone::Success, done.to_owned()),
        Ok(report) => (
            Tone::Failure,
            format!("Couldn't {verb_word} Voisu. {}", report.message),
        ),
        Err(message) => (
            Tone::Failure,
            format!("Couldn't {verb_word} Voisu. {message}"),
        ),
    };
    Reply::ServiceDone { kind, text }
}

fn wall_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use voisu_core::BoundaryError;

    struct Canned(ProviderKeyStatus);

    impl KeyValidator for Canned {
        fn validate(&mut self, _: Provider, _: &Credential) -> ProviderKeyStatus {
            self.0
        }
    }

    #[derive(Default)]
    struct Store {
        saved: Vec<Provider>,
        location: Option<KeyLocation>,
        refuse: bool,
        /// `load` finds no key, as with a locked or empty keyring.
        unreadable: bool,
        /// `diagnose` finds no key for these providers only.
        absent: Vec<Provider>,
        /// `diagnose` says the keyring is locked.
        locked: bool,
    }

    impl SecretStore for Store {
        fn load(&mut self, _: Provider) -> Result<Credential, BoundaryError> {
            if self.unreadable {
                return Err(BoundaryError::new(
                    voisu_core::BoundaryKind::SecretStorage,
                    "no key",
                ));
            }
            Credential::new("stored".to_owned())
        }

        fn replace(&mut self, provider: Provider, _: Credential) -> Result<(), BoundaryError> {
            if self.refuse {
                return Err(BoundaryError::new(
                    voisu_core::BoundaryKind::SecretStorage,
                    "refused",
                ));
            }
            self.saved.push(provider);
            Ok(())
        }

        fn diagnose(&mut self, provider: Provider) -> KeyDiagnosis {
            if self.locked {
                return KeyDiagnosis::Locked;
            }
            if self.unreadable || self.absent.contains(&provider) {
                return KeyDiagnosis::Absent;
            }
            KeyDiagnosis::Found {
                location: self.location.unwrap_or(KeyLocation::Keyring),
                credential: Credential::new("stored".to_owned()).expect("valid"),
            }
        }
    }

    fn key() -> Credential {
        Credential::new("gsk_secret".to_owned()).expect("valid")
    }

    #[test]
    fn a_valid_key_is_stored() {
        let mut store = Store::default();
        let (kind, text) = save_key(
            Provider::Groq,
            key(),
            &mut Canned(ProviderKeyStatus::Valid),
            &mut store,
        );
        assert_eq!(kind, Tone::Success);
        assert_eq!(store.saved, [Provider::Groq]);
        assert!(!text.contains("gsk_secret"));
        // The daemon caches keys for five minutes, so "saved" alone would overstate.
        assert!(
            text.ends_with("Applies within 5 min or on restart."),
            "{text}"
        );
    }

    #[test]
    fn a_rejected_or_unverifiable_key_is_never_stored() {
        for status in [
            ProviderKeyStatus::InvalidKey,
            ProviderKeyStatus::RateLimited,
            ProviderKeyStatus::QuotaExhausted,
            ProviderKeyStatus::Unreachable,
        ] {
            let mut store = Store::default();
            let (_, text) = save_key(Provider::Deepgram, key(), &mut Canned(status), &mut store);
            assert!(store.saved.is_empty(), "{status:?} stored the key");
            assert!(text.contains("Nothing was saved"), "{text}");
            assert!(!text.contains("gsk_secret"));
        }
    }

    #[test]
    fn a_key_outside_the_keyring_is_called_out() {
        let mut store = Store {
            location: Some(KeyLocation::PlaintextFile),
            ..Store::default()
        };
        let (kind, text) = save_key(
            Provider::Groq,
            key(),
            &mut Canned(ProviderKeyStatus::Valid),
            &mut store,
        );
        assert_eq!(kind, Tone::Caution);
        assert!(text.contains("private file"), "{text}");
        assert!(
            text.ends_with("Applies within 5 min or on restart."),
            "{text}"
        );
    }

    /// Records every model the commit step is asked to write.
    #[derive(Default)]
    struct Commits(Vec<config::CloudModel>);

    impl Commits {
        fn write(
            &mut self,
        ) -> impl FnMut(config::CloudModel) -> Result<std::path::PathBuf, String> {
            |model| {
                self.0.push(model);
                Ok(std::path::PathBuf::from("config.toml"))
            }
        }
    }

    fn only_reply(mut replies: Vec<Reply>) -> Reply {
        assert_eq!(replies.len(), 1, "{replies:?}");
        replies.remove(0)
    }

    #[test]
    fn instant_with_a_stored_key_commits_only_after_the_check_passes() {
        let mut commits = Commits::default();
        let reply = only_reply(use_instant(
            &mut Canned(ProviderKeyStatus::Valid),
            &mut Store::default(),
            &mut commits.write(),
        ));
        assert!(matches!(
            reply,
            Reply::Applied { kind: Tone::Success, ref text, .. } if text.starts_with("Cloud model set to Instant.")
        ));
        assert_eq!(commits.0, [config::CloudModel::Instant]);

        for (status, failure) in [
            (ProviderKeyStatus::InvalidKey, NarilabsFailure::Rejected),
            (
                ProviderKeyStatus::QuotaExhausted,
                NarilabsFailure::NoCredits,
            ),
            (ProviderKeyStatus::Unreachable, NarilabsFailure::Unreachable),
        ] {
            let mut commits = Commits::default();
            let replies = use_instant(
                &mut Canned(status),
                &mut Store::default(),
                &mut commits.write(),
            );
            let refused = Reply::KeyChecked {
                kind: Tone::Failure,
                text: failure.key_check_message().to_owned(),
            };
            // A key the provider turned down opens the prompt for a new one; an
            // unreachable provider says nothing about the key.
            if failure == NarilabsFailure::Unreachable {
                assert_eq!(replies, [refused]);
            } else {
                assert_eq!(replies, [Reply::InstantNeedsKey(Some(failure))]);
            }
            assert!(commits.0.is_empty(), "a failed check must not commit");
        }

        // No stored key asks for one; a locked keyring only says so, since a
        // key may be in there.
        let mut commits = Commits::default();
        let mut store = Store {
            unreadable: true,
            ..Store::default()
        };
        let reply = only_reply(use_instant(
            &mut Canned(ProviderKeyStatus::Valid),
            &mut store,
            &mut commits.write(),
        ));
        assert_eq!(reply, Reply::InstantNeedsKey(None));
        let mut store = Store {
            locked: true,
            ..Store::default()
        };
        let reply = only_reply(use_instant(
            &mut Canned(ProviderKeyStatus::Valid),
            &mut store,
            &mut commits.write(),
        ));
        assert!(
            matches!(reply, Reply::KeyChecked { kind: Tone::Failure, ref text } if text.contains("keyring")),
            "{reply:?}"
        );
        assert!(commits.0.is_empty());
    }

    #[test]
    fn a_typed_instant_key_is_stored_and_commits_only_when_it_passes() {
        // Returns what was stored, what was committed, and the replies.
        let save = |status, refuse| {
            let (mut commits, mut store) = (Commits::default(), Store::default());
            store.refuse = refuse;
            let replies =
                save_instant_key(key(), &mut Canned(status), &mut store, &mut commits.write());
            (store.saved, commits.0, replies)
        };
        let (saved, committed, replies) = save(ProviderKeyStatus::Valid, false);
        assert_eq!(
            (saved, committed),
            (
                [Provider::Narilabs].to_vec(),
                [config::CloudModel::Instant].to_vec()
            )
        );
        assert!(matches!(
            replies.last(),
            Some(Reply::Applied {
                kind: Tone::Success,
                ..
            })
        ));

        // A failing key is neither stored nor committed.
        let (saved, committed, replies) = save(ProviderKeyStatus::InvalidKey, false);
        assert!(saved.is_empty() && committed.is_empty());
        assert_eq!(replies, [instant_refused(NarilabsFailure::Rejected)]);

        // A key that passes but cannot be stored does not commit either.
        let (_, committed, replies) = save(ProviderKeyStatus::Valid, true);
        assert!(committed.is_empty());
        assert!(matches!(
            only_reply(replies),
            Reply::KeyChecked {
                kind: Tone::Failure,
                ..
            }
        ));
    }

    #[test]
    fn setup_is_needed_only_when_the_chosen_models_keys_are_all_absent() {
        let present = &mut Store::default();
        let absent = &mut Store {
            unreadable: true,
            ..Store::default()
        };
        let accurate = [Provider::Groq, Provider::Deepgram];
        let instant = [Provider::Narilabs];
        assert!(keys_missing(absent, &accurate));
        assert!(keys_missing(absent, &instant));
        // A present Nari Labs key is a set-up Instant, even with no Groq key.
        assert!(!keys_missing(present, &instant));
        assert!(!keys_missing(present, &accurate));
    }

    #[test]
    fn a_store_failure_is_reported_and_the_key_stays_out_of_the_words() {
        let mut store = Store {
            refuse: true,
            ..Store::default()
        };
        let (kind, text) = save_key(
            Provider::Groq,
            key(),
            &mut Canned(ProviderKeyStatus::Valid),
            &mut store,
        );
        assert_eq!(kind, Tone::Failure);
        assert!(!text.contains("gsk_secret"));
    }

    #[test]
    fn engine_toast_says_when_the_change_waits_for_a_restart() {
        assert_eq!(
            engine_applied_text(
                AsrMode::Cloud,
                &crate::asr_mode::engine_saved_for_next_start(AsrMode::Cloud)
            ),
            "Engine set to Cloud. It applies when Voisu next starts."
        );
        assert_eq!(
            engine_applied_text(
                AsrMode::Local,
                "Engine set to Local for your next Recording"
            ),
            "Engine set to Local."
        );
    }

    #[test]
    fn switching_back_to_accurate_needs_a_stored_accurate_key() {
        assert!(accurate_keys_stored(&mut Store::default()));
        let mut store = Store {
            absent: vec![Provider::Deepgram],
            ..Store::default()
        };
        assert!(accurate_keys_stored(&mut store), "Groq alone is enough");
        // A Nari Labs key alone is not Accurate's.
        let mut store = Store {
            absent: vec![Provider::Groq, Provider::Deepgram],
            ..Store::default()
        };
        assert!(!accurate_keys_stored(&mut store));
    }

    #[test]
    fn a_failed_instant_recording_is_classified_from_its_public_error() {
        let classified = |error: Option<&str>| {
            let mut record = DiagnosticRecord::new("failed".to_owned(), 1);
            record.error = error.map(str::to_owned);
            history_item(&record, 1).nari_failure
        };
        for failure in NarilabsFailure::ALL {
            assert_eq!(classified(Some(failure.runtime_message())), Some(failure));
        }
        assert_eq!(classified(Some("Groq timed out")), None);
        assert_eq!(classified(None), None);
    }

    #[test]
    fn a_silent_recording_reads_as_a_sentence_in_history() {
        let mut record = DiagnosticRecord::new("silent".to_owned(), 1);
        record.fallback_reason = Some("no words heard".to_owned());
        assert_eq!(
            history_item(&record, 1).failure.as_deref(),
            Some("No Transcript. No words heard")
        );
    }

    #[test]
    fn a_consent_holds_only_for_the_download_it_named() {
        use crate::config::LocalModel;
        use crate::local_model::LocalTier;
        use crate::setup_consented::SetupDevice;
        let fast_cpu = LocalModelChange::Download {
            tier: LocalTier::Fast,
            device: SetupDevice::CpuNoGpu,
        };
        let agreed = |tier, device| Some(AgreedDownload { tier, device });

        // No consent yet: ask for exactly this download.
        match local_model_step(LocalModel::Auto, None, fast_cpu.clone()) {
            Err(Reply::LocalModelConsent {
                model: LocalModel::Auto,
                download,
                ..
            }) => assert_eq!(
                download,
                AgreedDownload {
                    tier: LocalTier::Fast,
                    device: SetupDevice::CpuNoGpu
                }
            ),
            other => panic!("{other:?}"),
        }
        // The same download runs.
        assert!(matches!(
            local_model_step(
                LocalModel::Auto,
                agreed(LocalTier::Fast, SetupDevice::CpuNoGpu),
                fast_cpu.clone()
            ),
            Ok(LocalModelChange::Download { .. })
        ));
        // Consent to Accurate (auto saw a GPU then) does not download Fast now.
        match local_model_step(
            LocalModel::Auto,
            agreed(LocalTier::Accurate, SetupDevice::Gpu),
            fast_cpu,
        ) {
            Err(Reply::LocalModelDone {
                kind: Tone::Caution,
                text,
            }) => assert_eq!(
                text,
                "Nothing downloaded: Auto now needs Fast (small.en, CPU), not the download you agreed to. Pick it again."
            ),
            other => panic!("{other:?}"),
        }
        // A tier installed meanwhile switches without downloading.
        assert!(matches!(
            local_model_step(
                LocalModel::Fast,
                agreed(LocalTier::Fast, SetupDevice::Gpu),
                LocalModelChange::InUse {
                    tier: LocalTier::Fast,
                    device: SetupDevice::Gpu
                }
            ),
            Ok(LocalModelChange::InUse { .. })
        ));
    }

    #[test]
    fn only_an_installed_consented_model_counts_as_consent() {
        assert!(consented_install(ConsentedStatus::Installed {
            entry_id: "x".to_owned(),
            device: "cpu".to_owned(),
        }));
        assert!(!consented_install(ConsentedStatus::NotInstalled));
        assert!(!consented_install(ConsentedStatus::Unknown("x".to_owned())));
    }
}
