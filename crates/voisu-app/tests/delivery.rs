use std::fs;
use std::io::{BufRead, BufReader};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use tempfile::TempDir;
use tokio::sync::Notify;

use voisu_app::focus::SharedFocusProbe;
use voisu_app::hyprland_bindings::{
    PasteBehavior, PasteBindKind, PasteShortcut, VerifiedPasteAction,
};
use voisu_app::system::{
    ClipboardBoundary, DirectDeliverySession, FedoraRemoteDesktopPortal, GuardedDelivery,
    HyprlandActiveWindow, HyprlandKeyEmitter, HyprlandPasteAction, NotificationBoundary,
    PasteBoundary, PortalClipboardDelivery, PortalPasteAction, RemoteDesktopPortal,
};
use voisu_core::{
    BoundaryError, BoundaryFuture, BoundaryKind, DeliveryAdapter, DeliveryMethod, DeliveryOutcome,
    FocusProbe, Transcript, WindowIdentity,
};

struct RecordingClipboard(Arc<Mutex<Vec<String>>>);

impl ClipboardBoundary for RecordingClipboard {
    fn preserve(&mut self, transcript: &Transcript) -> BoundaryFuture<'_, ()> {
        let text = transcript.0.clone();
        let events = Arc::clone(&self.0);
        Box::pin(async move {
            events.lock().unwrap().push(format!("clipboard:{text}"));
            Ok(())
        })
    }
}

struct FailingClipboard;

impl ClipboardBoundary for FailingClipboard {
    fn preserve(&mut self, _transcript: &Transcript) -> BoundaryFuture<'_, ()> {
        Box::pin(async {
            Err(BoundaryError::new(
                BoundaryKind::Delivery,
                "clipboard unavailable",
            ))
        })
    }
}

struct RecordingSession(Arc<Mutex<Vec<String>>>);

impl DirectDeliverySession for RecordingSession {
    fn deliver_text(&mut self, text: &str) -> BoundaryFuture<'_, ()> {
        let text = text.to_owned();
        let events = Arc::clone(&self.0);
        Box::pin(async move {
            events.lock().unwrap().push(format!("direct:{text}"));
            Ok(())
        })
    }
}

struct GrantedPortal(Arc<Mutex<Vec<String>>>);

impl RemoteDesktopPortal for GrantedPortal {
    fn connect(&mut self) -> BoundaryFuture<'_, Box<dyn DirectDeliverySession>> {
        let events = Arc::clone(&self.0);
        Box::pin(async move { Ok(Box::new(RecordingSession(events)) as _) })
    }
}

struct FailingPortal(&'static str);

impl RemoteDesktopPortal for FailingPortal {
    fn connect(&mut self) -> BoundaryFuture<'_, Box<dyn DirectDeliverySession>> {
        let reason = self.0;
        Box::pin(async move { Err(BoundaryError::new(BoundaryKind::Delivery, reason)) })
    }
}

struct CountingFailingPortal {
    reason: &'static str,
    attempts: Arc<AtomicUsize>,
}

impl RemoteDesktopPortal for CountingFailingPortal {
    fn connect(&mut self) -> BoundaryFuture<'_, Box<dyn DirectDeliverySession>> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let reason = self.reason;
        Box::pin(async move { Err(BoundaryError::new(BoundaryKind::Delivery, reason)) })
    }
}

struct FailingSession(&'static str);

impl DirectDeliverySession for FailingSession {
    fn deliver_text(&mut self, _text: &str) -> BoundaryFuture<'_, ()> {
        let reason = self.0;
        Box::pin(async move { Err(BoundaryError::new(BoundaryKind::Delivery, reason)) })
    }
}

struct PasteSession(Arc<Mutex<Vec<String>>>);

impl DirectDeliverySession for PasteSession {
    fn deliver_text(&mut self, _text: &str) -> BoundaryFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn deliver_shortcut(&mut self, shortcut: &str) -> BoundaryFuture<'_, ()> {
        let events = Arc::clone(&self.0);
        let shortcut = shortcut.to_owned();
        Box::pin(async move {
            events.lock().unwrap().push(format!("shortcut:{shortcut}"));
            Ok(())
        })
    }
}

struct PastePortal {
    attempts: Arc<AtomicUsize>,
    events: Arc<Mutex<Vec<String>>>,
    control: Option<Arc<PastePortalControl>>,
    failure: Option<&'static str>,
}

struct PastePortalControl {
    started: Notify,
    completed: Notify,
    release: Notify,
    wait_for_release: bool,
}

impl PastePortalControl {
    fn gated() -> Arc<Self> {
        Arc::new(Self {
            started: Notify::new(),
            completed: Notify::new(),
            release: Notify::new(),
            wait_for_release: true,
        })
    }

    fn immediate() -> Arc<Self> {
        Arc::new(Self {
            started: Notify::new(),
            completed: Notify::new(),
            release: Notify::new(),
            wait_for_release: false,
        })
    }
}

impl RemoteDesktopPortal for PastePortal {
    fn connect(&mut self) -> BoundaryFuture<'_, Box<dyn DirectDeliverySession>> {
        Box::pin(async {
            Err(BoundaryError::new(
                BoundaryKind::Delivery,
                "text portal path is not used by Paste Action",
            ))
        })
    }

    fn connect_paste(&mut self) -> BoundaryFuture<'_, Box<dyn DirectDeliverySession>> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let control = self.control.clone();
        let failure = self.failure;
        let events = Arc::clone(&self.events);
        Box::pin(async move {
            if let Some(control) = control {
                control.started.notify_one();
                if control.wait_for_release {
                    control.release.notified().await;
                }
                control.completed.notify_one();
            }
            match failure {
                Some(reason) => Err(BoundaryError::new(BoundaryKind::Delivery, reason)),
                None => Ok(Box::new(PasteSession(events)) as Box<dyn DirectDeliverySession>),
            }
        })
    }
}

struct SequenceFocusProbe(std::collections::VecDeque<Option<WindowIdentity>>);

impl FocusProbe for SequenceFocusProbe {
    fn current(&mut self) -> BoundaryFuture<'_, Option<WindowIdentity>> {
        let identity = self.0.pop_front().flatten();
        Box::pin(async move { Ok(identity) })
    }
}

struct RecordingDelivery {
    label: &'static str,
    events: Arc<Mutex<Vec<String>>>,
    outcome: DeliveryOutcome,
}

struct RecordingPaste {
    events: Arc<Mutex<Vec<String>>>,
    failure: Option<&'static str>,
}

impl PasteBoundary for RecordingPaste {
    fn invoke(&mut self, action: &VerifiedPasteAction) -> BoundaryFuture<'_, ()> {
        let event = format!("paste:{}", action.shortcut.binding);
        let events = Arc::clone(&self.events);
        let failure = self.failure;
        Box::pin(async move {
            events.lock().unwrap().push(event);
            match failure {
                Some(reason) => Err(BoundaryError::new(BoundaryKind::Delivery, reason)),
                None => Ok(()),
            }
        })
    }
}

fn verified_paste_action() -> VerifiedPasteAction {
    VerifiedPasteAction {
        shortcut: PasteShortcut {
            binding: "CTRL + SHIFT + P".to_owned(),
        },
        description: "Paste transcript".to_owned(),
        live_binding_identity: "test-live-binding".to_owned(),
        behavior: PasteBehavior::Simple,
        kind: PasteBindKind::Exec,
    }
}

fn omarchy_paste_action() -> VerifiedPasteAction {
    VerifiedPasteAction {
        shortcut: PasteShortcut {
            binding: "SUPER + V".to_owned(),
        },
        description: "Universal paste".to_owned(),
        live_binding_identity: "91".to_owned(),
        behavior: PasteBehavior::OmarchyUniversal {
            normal: PasteShortcut {
                binding: "CTRL + V".to_owned(),
            },
            terminal: PasteShortcut {
                binding: "SHIFT + Insert".to_owned(),
            },
        },
        kind: PasteBindKind::Lua {
            command: "<Lua dispatcher>".to_owned(),
        },
    }
}

struct RecordingEmitter {
    events: Arc<Mutex<Vec<String>>>,
    fail_on: Option<&'static str>,
}

impl HyprlandKeyEmitter for RecordingEmitter {
    fn send_key_state(&mut self, mods: &str, key: &str, down: bool) -> Result<(), BoundaryError> {
        let state = if down { "down" } else { "up" };
        self.events
            .lock()
            .unwrap()
            .push(format!("send_key_state:{mods}:{key}:{state}"));
        if self.fail_on == Some(state) {
            return Err(BoundaryError::new(
                BoundaryKind::Delivery,
                "Hyprland send_key_state failed",
            ));
        }
        Ok(())
    }
}

struct ScriptedWindow(Result<Vec<u8>, &'static str>);

impl HyprlandActiveWindow for ScriptedWindow {
    fn active_window_json(&mut self) -> Result<Vec<u8>, BoundaryError> {
        self.0
            .clone()
            .map_err(|reason| BoundaryError::new(BoundaryKind::Delivery, reason))
    }
}

struct UnusedWindow;

impl HyprlandActiveWindow for UnusedWindow {
    fn active_window_json(&mut self) -> Result<Vec<u8>, BoundaryError> {
        panic!("Simple Paste Action must not query the active window")
    }
}

fn hyprland_delivery(
    events: Arc<Mutex<Vec<String>>>,
    action: VerifiedPasteAction,
    window: Box<dyn HyprlandActiveWindow>,
    live_action: Option<VerifiedPasteAction>,
    fail_on: Option<&'static str>,
) -> PortalClipboardDelivery {
    let paste = HyprlandPasteAction::with_test_runtime(
        action.clone(),
        Box::new(RecordingEmitter {
            events: Arc::clone(&events),
            fail_on,
        }),
        window,
        live_action,
    );
    PortalClipboardDelivery::with_paste_boundaries(
        Box::new(RecordingClipboard(events)),
        action,
        Box::new(paste),
    )
}

impl DeliveryAdapter for RecordingDelivery {
    fn deliver(&mut self, transcript: Transcript) -> BoundaryFuture<'_, DeliveryOutcome> {
        let event = format!("{}:{}", self.label, transcript.0);
        let events = Arc::clone(&self.events);
        let outcome = self.outcome.clone();
        Box::pin(async move {
            events.lock().unwrap().push(event);
            Ok(outcome)
        })
    }
}

struct RecordingNotifier(Arc<Mutex<Vec<String>>>);

impl NotificationBoundary for RecordingNotifier {
    fn notify(&mut self, body: &str) -> BoundaryFuture<'_, ()> {
        let body = body.to_owned();
        let events = Arc::clone(&self.0);
        Box::pin(async move {
            events.lock().unwrap().push(format!("notify:{body}"));
            Ok(())
        })
    }
}

fn identity(stable_id: &str) -> WindowIdentity {
    WindowIdentity {
        stable_id: stable_id.to_owned(),
        process_id: Some(4242),
        app_id: Some("org.example.Editor".to_owned()),
    }
}

fn guarded_delivery(
    focus: Vec<Option<WindowIdentity>>,
    events: Arc<Mutex<Vec<String>>>,
) -> GuardedDelivery {
    let probe: SharedFocusProbe = Arc::new(tokio::sync::Mutex::new(Box::new(SequenceFocusProbe(
        focus.into(),
    ))));
    GuardedDelivery::with_boundaries(
        probe,
        Box::new(RecordingDelivery {
            label: "direct",
            events: Arc::clone(&events),
            outcome: DeliveryOutcome::compositor_submitted(),
        }),
        Box::new(RecordingDelivery {
            label: "clipboard",
            events: Arc::clone(&events),
            outcome: DeliveryOutcome::clipboard_fallback("clipboard-only"),
        }),
        Box::new(RecordingNotifier(events)),
    )
}

#[tokio::test]
async fn guarded_delivery_auto_types_when_the_same_stable_window_remains_focused() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut delivery = guarded_delivery(
        vec![Some(identity("window-a")), Some(identity("window-a"))],
        Arc::clone(&events),
    );

    delivery.recording_started().await.unwrap();
    let outcome = delivery
        .deliver(Transcript("guarded text".to_owned()))
        .await
        .unwrap();

    assert_eq!(outcome.method, DeliveryMethod::CompositorSubmitted);
    assert_eq!(*events.lock().unwrap(), vec!["direct:guarded text"]);
}

#[tokio::test]
async fn guarded_delivery_falls_back_when_either_focus_snapshot_is_unavailable() {
    for focus in [
        vec![None, Some(identity("window-a"))],
        vec![Some(identity("window-a")), None],
    ] {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut delivery = guarded_delivery(focus, Arc::clone(&events));

        delivery.recording_started().await.unwrap();
        let outcome = delivery
            .deliver(Transcript("fail closed".to_owned()))
            .await
            .unwrap();

        assert_eq!(outcome.method, DeliveryMethod::ClipboardFallback);
        assert_eq!(
            outcome.fallback_reason.as_deref(),
            Some("focus changed during Recording")
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "clipboard:fail closed",
                "notify:focus changed — transcript preserved on the clipboard",
            ]
        );
    }
}

#[tokio::test]
async fn guarded_delivery_falls_back_and_notifies_when_the_stable_window_changes() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut delivery = guarded_delivery(
        vec![Some(identity("window-a")), Some(identity("window-b"))],
        Arc::clone(&events),
    );

    delivery.recording_started().await.unwrap();
    let outcome = delivery
        .deliver(Transcript("preserve me".to_owned()))
        .await
        .unwrap();

    assert_eq!(outcome.method, DeliveryMethod::ClipboardFallback);
    assert_eq!(
        outcome.fallback_reason.as_deref(),
        Some("focus changed during Recording")
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "clipboard:preserve me",
            "notify:focus changed — transcript preserved on the clipboard",
        ]
    );
}

struct SessionPortal(Option<Box<dyn DirectDeliverySession>>);

impl RemoteDesktopPortal for SessionPortal {
    fn connect(&mut self) -> BoundaryFuture<'_, Box<dyn DirectDeliverySession>> {
        let session = self.0.take().expect("test portal connects once");
        Box::pin(async move { Ok(session) })
    }
}

#[tokio::test]
async fn clipboard_is_preserved_before_unicode_multiline_compositor_submission() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut delivery = PortalClipboardDelivery::with_boundaries(
        Box::new(RecordingClipboard(Arc::clone(&events))),
        Box::new(GrantedPortal(Arc::clone(&events))),
    );
    let transcript = Transcript("Hello, दुनिया!\nSecond line — ¿sí?".to_owned());
    let expected = transcript.0.clone();

    let outcome = delivery.deliver(transcript).await.unwrap();

    assert_eq!(outcome.method, DeliveryMethod::CompositorSubmitted);
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            format!("clipboard:{expected}"),
            format!("direct:{expected}"),
        ]
    );
}

#[tokio::test]
async fn verified_paste_preserves_clipboard_then_attempts_one_paste_action() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let action = verified_paste_action();
    let mut delivery = PortalClipboardDelivery::with_paste_boundaries(
        Box::new(RecordingClipboard(Arc::clone(&events))),
        action,
        Box::new(RecordingPaste {
            events: Arc::clone(&events),
            failure: None,
        }),
    );

    let outcome = delivery
        .deliver(Transcript("final transcript".to_owned()))
        .await
        .unwrap();

    assert_eq!(outcome.method, DeliveryMethod::CompositorSubmitted);
    assert_eq!(
        events.lock().unwrap().as_slice(),
        ["clipboard:final transcript", "paste:CTRL + SHIFT + P",]
    );
}

#[tokio::test]
async fn paste_failure_keeps_the_final_transcript_on_clipboard_and_does_not_retry() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let action = verified_paste_action();
    let mut delivery = PortalClipboardDelivery::with_paste_boundaries(
        Box::new(RecordingClipboard(Arc::clone(&events))),
        action,
        Box::new(RecordingPaste {
            events: Arc::clone(&events),
            failure: Some("compositor rejected Paste Action"),
        }),
    );

    let outcome = delivery
        .deliver(Transcript("recoverable transcript".to_owned()))
        .await
        .unwrap();

    assert_eq!(outcome.method, DeliveryMethod::ClipboardFallback);
    assert!(
        outcome
            .fallback_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("compositor rejected Paste Action"))
    );
    assert_eq!(
        events.lock().unwrap().as_slice(),
        ["clipboard:recoverable transcript", "paste:CTRL + SHIFT + P",]
    );
}

#[tokio::test]
async fn paste_portal_setup_is_backgrounded_and_later_delivers_the_shortcut() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let attempts = Arc::new(AtomicUsize::new(0));
    let control = PastePortalControl::gated();
    let action = verified_paste_action();
    let mut paste = PortalPasteAction::with_boundaries(
        action.clone(),
        Box::new(PastePortal {
            attempts: Arc::clone(&attempts),
            events: Arc::clone(&events),
            control: Some(Arc::clone(&control)),
            failure: None,
        }),
    );

    let first = paste
        .invoke(&action)
        .await
        .expect_err("setup should be pending");
    assert_eq!(
        first.diagnostic(),
        "waiting for you to allow keyboard control"
    );
    tokio::time::timeout(Duration::from_secs(1), control.started.notified())
        .await
        .expect("paste portal setup should start");
    control.release.notify_one();
    tokio::time::timeout(Duration::from_secs(1), control.completed.notified())
        .await
        .expect("paste portal setup should complete");
    paste.invoke(&action).await.unwrap();

    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(
        events.lock().unwrap().as_slice(),
        ["shortcut:CTRL + SHIFT + P"]
    );
}

#[tokio::test]
async fn paste_delivery_returns_before_permission_finishes_and_preserves_each_transcript() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let attempts = Arc::new(AtomicUsize::new(0));
    let control = PastePortalControl::gated();
    let action = verified_paste_action();
    let paste = PortalPasteAction::with_boundaries(
        action.clone(),
        Box::new(PastePortal {
            attempts: Arc::clone(&attempts),
            events: Arc::clone(&events),
            control: Some(Arc::clone(&control)),
            failure: None,
        }),
    );
    let mut delivery = PortalClipboardDelivery::with_paste_boundaries(
        Box::new(RecordingClipboard(Arc::clone(&events))),
        action,
        Box::new(paste),
    );

    let first = tokio::time::timeout(
        Duration::from_secs(1),
        delivery.deliver(Transcript("first transcript".to_owned())),
    )
    .await
    .expect("permission approval must not block Transcript completion")
    .unwrap();
    assert_eq!(first.method, DeliveryMethod::ClipboardFallback);
    assert!(
        first
            .fallback_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("allow keyboard control"))
    );

    tokio::time::timeout(Duration::from_secs(1), control.started.notified())
        .await
        .expect("paste portal setup should start");
    control.release.notify_one();
    tokio::time::timeout(Duration::from_secs(1), control.completed.notified())
        .await
        .expect("paste portal setup should complete");
    let second = delivery
        .deliver(Transcript("second transcript".to_owned()))
        .await
        .unwrap();
    assert_eq!(second.method, DeliveryMethod::CompositorSubmitted);
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(
        events.lock().unwrap().as_slice(),
        [
            "clipboard:first transcript",
            "clipboard:second transcript",
            "shortcut:CTRL + SHIFT + P"
        ]
    );
}

#[tokio::test]
async fn paste_portal_terminal_denial_is_not_retried() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let attempts = Arc::new(AtomicUsize::new(0));
    let control = PastePortalControl::immediate();
    let action = verified_paste_action();
    let mut paste = PortalPasteAction::with_boundaries(
        action.clone(),
        Box::new(PastePortal {
            attempts: Arc::clone(&attempts),
            events,
            control: Some(Arc::clone(&control)),
            failure: Some("permission denied"),
        }),
    );

    let _ = paste.invoke(&action).await;
    tokio::time::timeout(Duration::from_secs(1), control.completed.notified())
        .await
        .expect("paste portal denial should complete");
    let first = paste.invoke(&action).await.expect_err("denial must fail");
    let second = paste
        .invoke(&action)
        .await
        .expect_err("denial must stay terminal");

    assert_eq!(first.diagnostic(), "permission denied");
    assert_eq!(second.diagnostic(), "permission denied");
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn direct_delivery_opt_out_reports_its_actual_reason() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut delivery = PortalClipboardDelivery::clipboard_only_with_reason(
        Box::new(RecordingClipboard(Arc::clone(&events))),
        "pasting turned off by test",
    );

    let outcome = delivery
        .deliver(Transcript("opt out".to_owned()))
        .await
        .unwrap();

    assert_eq!(outcome.method, DeliveryMethod::ClipboardFallback);
    assert_eq!(
        outcome.fallback_reason.as_deref(),
        Some("pasting turned off by test")
    );
}

#[tokio::test]
async fn no_verified_paste_action_is_explicitly_clipboard_only() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut delivery = PortalClipboardDelivery::clipboard_only_with_boundary(Box::new(
        RecordingClipboard(Arc::clone(&events)),
    ));

    let outcome = delivery
        .deliver(Transcript("clipboard only".to_owned()))
        .await
        .unwrap();

    assert_eq!(outcome.method, DeliveryMethod::ClipboardFallback);
    assert_eq!(
        outcome.fallback_reason.as_deref(),
        Some("no paste shortcut found in your Hyprland config")
    );
    assert_eq!(
        events.lock().unwrap().as_slice(),
        ["clipboard:clipboard only"]
    );
}

#[tokio::test]
async fn with_hyprland_paste_preserves_clipboard_then_emits_one_send_key_state() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let action = verified_paste_action();
    let mut delivery = hyprland_delivery(
        Arc::clone(&events),
        action.clone(),
        Box::new(UnusedWindow),
        Some(action),
        None,
    );

    let outcome = delivery
        .deliver(Transcript("final transcript".to_owned()))
        .await
        .unwrap();

    assert_eq!(outcome.method, DeliveryMethod::CompositorSubmitted);
    assert_eq!(
        events.lock().unwrap().as_slice(),
        [
            "clipboard:final transcript",
            "send_key_state:CTRL + SHIFT:P:down",
            "send_key_state:CTRL + SHIFT:P:up",
        ]
    );
}

#[tokio::test]
async fn hyprland_omarchy_universal_emits_shift_insert_for_a_terminal_window() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let action = omarchy_paste_action();
    let mut delivery = hyprland_delivery(
        Arc::clone(&events),
        action.clone(),
        Box::new(ScriptedWindow(Ok(
            br#"{"address":"0x123","tags":["default-opacity*","terminal*"]}"#.to_vec(),
        ))),
        Some(action),
        None,
    );

    let outcome = delivery
        .deliver(Transcript("terminal transcript".to_owned()))
        .await
        .unwrap();

    assert_eq!(outcome.method, DeliveryMethod::CompositorSubmitted);
    assert_eq!(
        events.lock().unwrap().as_slice(),
        [
            "clipboard:terminal transcript",
            "send_key_state:SHIFT:Insert:down",
            "send_key_state:SHIFT:Insert:up",
        ]
    );
}

#[tokio::test]
async fn hyprland_omarchy_universal_emits_the_terminal_chord_from_the_verified_action() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut action = omarchy_paste_action();
    action.behavior = PasteBehavior::OmarchyUniversal {
        normal: PasteShortcut {
            binding: "CTRL + V".to_owned(),
        },
        terminal: PasteShortcut {
            binding: "CTRL + SHIFT + V".to_owned(),
        },
    };
    let mut delivery = hyprland_delivery(
        Arc::clone(&events),
        action.clone(),
        Box::new(ScriptedWindow(Ok(
            br#"{"address":"0x123","tags":["terminal*"]}"#.to_vec(),
        ))),
        Some(action),
        None,
    );

    delivery
        .deliver(Transcript("terminal transcript".to_owned()))
        .await
        .unwrap();

    assert_eq!(
        events.lock().unwrap().as_slice(),
        [
            "clipboard:terminal transcript",
            "send_key_state:CTRL + SHIFT:V:down",
            "send_key_state:CTRL + SHIFT:V:up",
        ]
    );
}

async fn standard_paste_events(window_json: &str, fail_on: Option<&'static str>) -> Vec<String> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let action = VerifiedPasteAction::standard_chords();
    let mut delivery = hyprland_delivery(
        Arc::clone(&events),
        action.clone(),
        Box::new(ScriptedWindow(Ok(window_json.as_bytes().to_vec()))),
        Some(action),
        fail_on,
    );
    delivery.deliver(Transcript("t".to_owned())).await.unwrap();
    events.lock().unwrap().clone()
}

#[tokio::test]
async fn hyprland_standard_paste_uses_ctrl_shift_v_in_a_terminal_by_tag_or_class() {
    let terminal_chord = [
        "clipboard:t",
        "send_key_state:CTRL + SHIFT:V:down",
        "send_key_state:CTRL + SHIFT:V:up",
    ];
    for window in [
        r#"{"address":"0x1","class":"org.example.Plain","tags":["terminal*"]}"#,
        r#"{"address":"0x1","class":"kitty","tags":[]}"#,
        r#"{"address":"0x1","class":"Alacritty"}"#,
        r#"{"address":"0x1","class":"","initialClass":"com.mitchellh.ghostty"}"#,
    ] {
        assert_eq!(
            standard_paste_events(window, None).await,
            terminal_chord,
            "{window}"
        );
    }
}

#[tokio::test]
async fn hyprland_standard_paste_uses_ctrl_v_outside_terminals() {
    for window in [
        r#"{"address":"0x1","class":"firefox","initialClass":"firefox","tags":[]}"#,
        r#"{"address":"0x1","class":"code"}"#,
        r#"{"address":"0x1"}"#,
    ] {
        assert_eq!(
            standard_paste_events(window, None).await,
            [
                "clipboard:t",
                "send_key_state:CTRL:V:down",
                "send_key_state:CTRL:V:up"
            ],
            "{window}"
        );
    }
}

#[tokio::test]
async fn hyprland_standard_paste_releases_the_key_even_when_key_up_fails_once() {
    // The PendingUp guard retries the key-up so no chord is left held.
    let events = standard_paste_events(r#"{"address":"0x1","class":"firefox"}"#, Some("up")).await;
    assert_eq!(
        events,
        [
            "clipboard:t",
            "send_key_state:CTRL:V:down",
            "send_key_state:CTRL:V:up",
            "send_key_state:CTRL:V:up",
        ]
    );
}

#[tokio::test]
async fn hyprland_standard_paste_without_a_focused_window_keeps_the_clipboard() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let action = VerifiedPasteAction::standard_chords();
    let mut delivery = hyprland_delivery(
        Arc::clone(&events),
        action.clone(),
        Box::new(ScriptedWindow(Ok(br#"{"address":"0x0"}"#.to_vec()))),
        Some(action),
        None,
    );
    let outcome = delivery.deliver(Transcript("t".to_owned())).await.unwrap();
    assert_eq!(outcome.method, DeliveryMethod::ClipboardFallback);
    assert_eq!(events.lock().unwrap().as_slice(), ["clipboard:t"]);
}

#[tokio::test]
async fn hyprland_omarchy_universal_ignores_the_window_class_of_an_untagged_terminal() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let action = omarchy_paste_action();
    let mut delivery = hyprland_delivery(
        Arc::clone(&events),
        action.clone(),
        Box::new(ScriptedWindow(Ok(
            br#"{"address":"0x123","class":"konsole","initialClass":"konsole","tags":[]}"#.to_vec(),
        ))),
        Some(action),
        None,
    );

    delivery.deliver(Transcript("t".to_owned())).await.unwrap();

    assert_eq!(
        events.lock().unwrap().as_slice(),
        [
            "clipboard:t",
            "send_key_state:CTRL:V:down",
            "send_key_state:CTRL:V:up",
        ]
    );
}

#[tokio::test]
async fn hyprland_omarchy_universal_emits_ctrl_v_for_a_non_terminal_window() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let action = omarchy_paste_action();
    let mut delivery = hyprland_delivery(
        Arc::clone(&events),
        action.clone(),
        Box::new(ScriptedWindow(Ok(
            br#"{"address":"0x123","tags":["default-opacity*"]}"#.to_vec(),
        ))),
        Some(action),
        None,
    );

    let outcome = delivery
        .deliver(Transcript("editor transcript".to_owned()))
        .await
        .unwrap();

    assert_eq!(outcome.method, DeliveryMethod::CompositorSubmitted);
    assert_eq!(
        events.lock().unwrap().as_slice(),
        [
            "clipboard:editor transcript",
            "send_key_state:CTRL:V:down",
            "send_key_state:CTRL:V:up",
        ]
    );
}

#[tokio::test]
async fn hyprland_active_window_query_failure_keeps_clipboard_and_does_not_retry() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let action = omarchy_paste_action();
    let mut delivery = hyprland_delivery(
        Arc::clone(&events),
        action.clone(),
        Box::new(ScriptedWindow(Err("active window unavailable"))),
        Some(action),
        None,
    );

    let first = delivery
        .deliver(Transcript("kept transcript".to_owned()))
        .await
        .unwrap();
    let second = delivery
        .deliver(Transcript("second transcript".to_owned()))
        .await
        .unwrap();

    assert_eq!(first.method, DeliveryMethod::ClipboardFallback);
    assert_eq!(second.method, DeliveryMethod::ClipboardFallback);
    assert!(
        first
            .fallback_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("active window"))
    );
    assert_eq!(
        events.lock().unwrap().as_slice(),
        ["clipboard:kept transcript", "clipboard:second transcript",]
    );
}

#[tokio::test]
async fn hyprland_unusable_active_window_keeps_clipboard_without_keys() {
    for (label, payload) in [
        ("zero address", br#"{"address":"0x0"}"#.as_slice()),
        ("empty address", br#"{"address":""}"#.as_slice()),
        ("invalid json", br#"not-json"#.as_slice()),
    ] {
        let events = Arc::new(Mutex::new(Vec::new()));
        let action = omarchy_paste_action();
        let mut delivery = hyprland_delivery(
            Arc::clone(&events),
            action.clone(),
            Box::new(ScriptedWindow(Ok(payload.to_vec()))),
            Some(action),
            None,
        );

        let outcome = delivery
            .deliver(Transcript("kept transcript".to_owned()))
            .await
            .unwrap();

        assert_eq!(outcome.method, DeliveryMethod::ClipboardFallback, "{label}");
        assert!(
            outcome
                .fallback_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("window")),
            "{label}"
        );
        assert_eq!(
            events.lock().unwrap().as_slice(),
            ["clipboard:kept transcript"],
            "{label}"
        );
    }
}

#[tokio::test]
async fn hyprland_live_revalidation_mismatch_keeps_clipboard() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let action = verified_paste_action();
    let mut stale = action.clone();
    stale.shortcut.binding = "CTRL + ALT + P".to_owned();
    let mut delivery = hyprland_delivery(
        Arc::clone(&events),
        action,
        Box::new(UnusedWindow),
        Some(stale),
        None,
    );

    let outcome = delivery
        .deliver(Transcript("stale binding".to_owned()))
        .await
        .unwrap();

    assert_eq!(outcome.method, DeliveryMethod::ClipboardFallback);
    assert!(
        outcome
            .fallback_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("your paste shortcut changed"))
    );
    assert_eq!(
        events.lock().unwrap().as_slice(),
        ["clipboard:stale binding"]
    );
}

fn lua_paste_action(identity: &str, command: &str) -> VerifiedPasteAction {
    VerifiedPasteAction {
        live_binding_identity: identity.to_owned(),
        kind: PasteBindKind::Lua {
            command: command.to_owned(),
        },
        ..verified_paste_action()
    }
}

async fn deliver_after_revalidation(
    cached: VerifiedPasteAction,
    live: VerifiedPasteAction,
) -> (DeliveryOutcome, Vec<String>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut delivery = hyprland_delivery(
        Arc::clone(&events),
        cached,
        Box::new(UnusedWindow),
        Some(live),
        None,
    );
    let outcome = delivery
        .deliver(Transcript("after reload".to_owned()))
        .await
        .unwrap();
    let events = events.lock().unwrap().clone();
    (outcome, events)
}

/// Hyprland hands every Lua bind a fresh callback id on each config reload
/// (and on 0.57 a fresh callback address), so a reload alone must not demote
/// the same paste bind to clipboard-only.
#[tokio::test]
async fn hyprland_reload_renumbering_the_lua_bind_still_pastes() {
    const COMMAND: &str = "hyprctl dispatch sendshortcut CTRL SHIFT, P,";
    let reloads = [
        ("94", "100"),
        (
            "function: 0x55d040173220#94",
            "function: 0x55d03ffb1440#100",
        ),
        (
            "function: 0x55d040173220#100",
            "function: 0x55d03de1dbd0#100",
        ),
    ];
    for (before, after) in reloads {
        let (outcome, events) = deliver_after_revalidation(
            lua_paste_action(before, COMMAND),
            lua_paste_action(after, COMMAND),
        )
        .await;

        assert_eq!(
            outcome.method,
            DeliveryMethod::CompositorSubmitted,
            "{before} -> {after}"
        );
        assert_eq!(
            events,
            [
                "clipboard:after reload",
                "send_key_state:CTRL + SHIFT:P:down",
                "send_key_state:CTRL + SHIFT:P:up",
            ],
            "{before} -> {after}"
        );
    }
}

#[tokio::test]
async fn hyprland_reload_with_a_changed_lua_command_keeps_clipboard() {
    let (outcome, events) = deliver_after_revalidation(
        lua_paste_action("94", "hyprctl dispatch sendshortcut CTRL SHIFT, P,"),
        lua_paste_action("100", "notify-send hello"),
    )
    .await;

    assert_eq!(outcome.method, DeliveryMethod::ClipboardFallback);
    assert_eq!(events, ["clipboard:after reload"]);
}

#[tokio::test]
async fn numeric_exec_commands_are_compared_exactly() {
    let exec = |command: &str| VerifiedPasteAction {
        live_binding_identity: command.to_owned(),
        ..verified_paste_action()
    };

    let (outcome, events) = deliver_after_revalidation(exec("94"), exec("100")).await;
    assert_eq!(outcome.method, DeliveryMethod::ClipboardFallback);
    assert_eq!(events, ["clipboard:after reload"]);

    let (outcome, _) = deliver_after_revalidation(exec("94"), lua_paste_action("94", "94")).await;
    assert_eq!(outcome.method, DeliveryMethod::ClipboardFallback);
}

#[tokio::test]
async fn hyprland_emitter_error_after_clipboard_write_is_clipboard_fallback() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let action = verified_paste_action();
    let mut delivery = hyprland_delivery(
        Arc::clone(&events),
        action.clone(),
        Box::new(UnusedWindow),
        Some(action),
        Some("down"),
    );

    let outcome = delivery
        .deliver(Transcript("preserved transcript".to_owned()))
        .await
        .unwrap();

    assert_eq!(outcome.method, DeliveryMethod::ClipboardFallback);
    assert!(
        outcome
            .fallback_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("send_key_state failed"))
    );
    assert_eq!(
        events.lock().unwrap().as_slice(),
        [
            "clipboard:preserved transcript",
            "send_key_state:CTRL + SHIFT:P:down",
        ]
    );
}

#[tokio::test]
async fn direct_delivery_is_never_attempted_when_clipboard_preservation_fails() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut delivery = PortalClipboardDelivery::with_boundaries(
        Box::new(FailingClipboard),
        Box::new(GrantedPortal(Arc::clone(&events))),
    );

    let error = delivery
        .deliver(Transcript("must remain recoverable".to_owned()))
        .await
        .unwrap_err();

    assert_eq!(
        error.public_message(),
        "Couldn't put the text in your window"
    );
    assert!(events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn portal_denial_and_unavailable_input_capability_fall_back_explicitly() {
    for reason in ["permission denied", "libei capability unavailable"] {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut delivery = PortalClipboardDelivery::with_boundaries(
            Box::new(RecordingClipboard(Arc::clone(&events))),
            Box::new(FailingPortal(reason)),
        );

        let outcome = delivery
            .deliver(Transcript("final only".to_owned()))
            .await
            .unwrap();

        assert_eq!(outcome.method, DeliveryMethod::ClipboardFallback);
        assert_eq!(outcome.fallback_reason.as_deref(), Some(reason));
        assert_eq!(*events.lock().unwrap(), vec!["clipboard:final only"]);
    }
}

#[tokio::test]
async fn permission_denial_is_terminal_for_the_daemon_lifetime() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut delivery = PortalClipboardDelivery::with_boundaries(
        Box::new(RecordingClipboard(Arc::clone(&events))),
        Box::new(CountingFailingPortal {
            reason: "permission denied",
            attempts: Arc::clone(&attempts),
        }),
    );

    for text in ["first", "second"] {
        let outcome = delivery.deliver(Transcript(text.to_owned())).await.unwrap();
        assert_eq!(outcome.method, DeliveryMethod::ClipboardFallback);
        assert_eq!(
            outcome.fallback_reason.as_deref(),
            Some("permission denied")
        );
    }

    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(
        *events.lock().unwrap(),
        vec!["clipboard:first", "clipboard:second"]
    );
}

#[tokio::test]
async fn revocation_disconnection_and_compositor_rejection_fall_back_explicitly() {
    for reason in [
        "permission revoked",
        "libei disconnected",
        "compositor rejected libei submission",
    ] {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut delivery = PortalClipboardDelivery::with_boundaries(
            Box::new(RecordingClipboard(Arc::clone(&events))),
            Box::new(SessionPortal(Some(Box::new(FailingSession(reason))))),
        );

        let outcome = delivery
            .deliver(Transcript("final only".to_owned()))
            .await
            .unwrap();

        assert_eq!(outcome.method, DeliveryMethod::ClipboardFallback);
        assert_eq!(outcome.fallback_reason.as_deref(), Some(reason));
        assert_eq!(*events.lock().unwrap(), vec!["clipboard:final only"]);
    }
}

struct PrivateBus {
    child: Child,
    address: String,
    _config: TempDir,
}

impl PrivateBus {
    fn start() -> Self {
        let config = TempDir::new().unwrap();
        let path = config.path().join("bus.conf");
        fs::write(
            &path,
            format!(
                r#"<busconfig>
<type>session</type><listen>unix:dir={}</listen><auth>EXTERNAL</auth>
<policy context="default"><allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/><allow own="*"/></policy>
</busconfig>"#,
                config.path().display()
            ),
        )
        .unwrap();
        let mut child = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", path.display()))
            .args(["--nofork", "--print-address"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut address = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        Self {
            child,
            address: address.trim().to_owned(),
            _config: config,
        }
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct RemoteDesktopCalls {
    selected_types: u32,
    persist_mode: u32,
    restore_tokens: Vec<Option<String>>,
    started: usize,
    connected_to_eis: usize,
}

struct SessionService;

#[zbus::interface(name = "org.freedesktop.portal.Session")]
impl SessionService {
    async fn close(&self) {}
}

struct RemoteDesktopService(Arc<Mutex<RemoteDesktopCalls>>);

fn sender(header: &zbus::message::Header<'_>) -> String {
    header
        .sender()
        .unwrap()
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_")
}

fn token(
    options: &std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
    name: &str,
) -> String {
    options[name]
        .downcast_ref::<zbus::zvariant::Str<'_>>()
        .unwrap()
        .as_str()
        .to_owned()
}

async fn respond(
    connection: &zbus::Connection,
    path: &str,
    results: std::collections::HashMap<&str, zbus::zvariant::Value<'_>>,
) {
    connection
        .emit_signal(
            None::<zbus::names::BusName<'_>>,
            path,
            "org.freedesktop.portal.Request",
            "Response",
            &(0_u32, results),
        )
        .await
        .unwrap();
}

#[zbus::interface(name = "org.freedesktop.portal.RemoteDesktop")]
impl RemoteDesktopService {
    async fn create_session(
        &self,
        options: std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> zbus::zvariant::OwnedObjectPath {
        let sender = sender(&header);
        let request = format!(
            "/org/freedesktop/portal/desktop/request/{sender}/{}",
            token(&options, "handle_token")
        );
        let session = format!(
            "/org/freedesktop/portal/desktop/session/{sender}/{}",
            token(&options, "session_handle_token")
        );
        connection
            .object_server()
            .at(session.as_str(), SessionService)
            .await
            .unwrap();
        respond(
            connection,
            &request,
            std::collections::HashMap::from([(
                "session_handle",
                zbus::zvariant::Value::from(session.as_str()),
            )]),
        )
        .await;
        zbus::zvariant::OwnedObjectPath::try_from(request).unwrap()
    }

    async fn select_devices(
        &self,
        _session: zbus::zvariant::OwnedObjectPath,
        options: std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> zbus::zvariant::OwnedObjectPath {
        {
            let mut calls = self.0.lock().unwrap();
            calls.selected_types = options["types"].downcast_ref::<u32>().unwrap();
            calls.persist_mode = options["persist_mode"].downcast_ref::<u32>().unwrap();
            calls.restore_tokens.push(
                options
                    .get("restore_token")
                    .and_then(|value| value.downcast_ref::<zbus::zvariant::Str<'_>>().ok())
                    .map(|value| value.as_str().to_owned()),
            );
        }
        let request = format!(
            "/org/freedesktop/portal/desktop/request/{}/{}",
            sender(&header),
            token(&options, "handle_token")
        );
        respond(connection, &request, std::collections::HashMap::new()).await;
        zbus::zvariant::OwnedObjectPath::try_from(request).unwrap()
    }

    async fn start(
        &self,
        _session: zbus::zvariant::OwnedObjectPath,
        _parent_window: String,
        options: std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> zbus::zvariant::OwnedObjectPath {
        let restore_token = {
            let mut calls = self.0.lock().unwrap();
            calls.started += 1;
            format!("restore-{}", calls.started)
        };
        let request = format!(
            "/org/freedesktop/portal/desktop/request/{}/{}",
            sender(&header),
            token(&options, "handle_token")
        );
        respond(
            connection,
            &request,
            std::collections::HashMap::from([
                ("devices", zbus::zvariant::Value::from(1_u32)),
                (
                    "restore_token",
                    zbus::zvariant::Value::from(restore_token.as_str()),
                ),
            ]),
        )
        .await;
        zbus::zvariant::OwnedObjectPath::try_from(request).unwrap()
    }

    #[zbus(name = "ConnectToEIS")]
    async fn connect_to_eis(
        &self,
        _session: zbus::zvariant::OwnedObjectPath,
        _options: std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
    ) -> zbus::zvariant::OwnedFd {
        let (client, server) = UnixStream::pair().unwrap();
        drop(server);
        let client: OwnedFd = client.into();
        let mut calls = self.0.lock().unwrap();
        calls.connected_to_eis += 1;
        client.into()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn production_portal_rotates_persistent_permission_and_connects_libei() {
    let bus = PrivateBus::start();
    let calls = Arc::new(Mutex::new(RemoteDesktopCalls::default()));
    let (ready_tx, ready_rx) = mpsc::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let address = bus.address.clone();
    let service_calls = Arc::clone(&calls);
    let service = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let _connection = zbus::connection::Builder::address(address.as_str())
                .unwrap()
                .name("org.freedesktop.portal.Desktop")
                .unwrap()
                .serve_at(
                    "/org/freedesktop/portal/desktop",
                    RemoteDesktopService(service_calls),
                )
                .unwrap()
                .build()
                .await
                .unwrap();
            ready_tx.send(()).unwrap();
            // Await the stop signal asynchronously so the current-thread runtime
            // keeps driving zbus's executor; a blocking recv here would park the
            // only worker thread and starve the mock portal's method dispatch.
            let _ = stop_rx.await;
        });
    });
    ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let token_dir = TempDir::new().unwrap();
    let token_file = token_dir.path().join("restore-token");

    let events = Arc::new(Mutex::new(Vec::new()));
    for text in ["first", "second"] {
        // The portal is bound to the private bus and the token file
        // explicitly, so the harness never mutates this process's
        // environment (which concurrently running tests read).
        let mut delivery = PortalClipboardDelivery::with_boundaries(
            Box::new(RecordingClipboard(Arc::clone(&events))),
            Box::new(FedoraRemoteDesktopPortal::with_endpoints(
                bus.address.clone(),
                token_file.clone(),
            )),
        );
        let outcome = delivery.deliver(Transcript(text.to_owned())).await.unwrap();
        assert_eq!(outcome.method, DeliveryMethod::ClipboardFallback);
    }

    let _ = stop_tx.send(());
    let _ = service.join();
    let calls = calls.lock().unwrap();
    assert_eq!(calls.selected_types, 1);
    assert_eq!(calls.persist_mode, 2);
    assert_eq!(
        calls.restore_tokens,
        vec![None, Some("restore-1".to_owned())]
    );
    assert_eq!(calls.started, 2);
    assert_eq!(calls.connected_to_eis, 2);
    assert_eq!(fs::read_to_string(token_file).unwrap(), "restore-2");
    assert_eq!(
        fs::metadata(token_dir.path().join("restore-token"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}
