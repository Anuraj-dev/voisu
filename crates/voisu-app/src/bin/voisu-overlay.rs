//! Optional GTK feedback observer. It has no command path into the daemon.

use std::cell::{Cell, RefCell};
use std::env;
use std::process::Command as ProcessCommand;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use gtk::prelude::*;
use gtk4 as gtk;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use voisu_app::config::OverlayPosition;
use voisu_app::feedback::{
    FeedbackBackend, FeedbackCapabilities, FeedbackDegradation, FeedbackSelection,
    OverlayRestartPolicy, SessionKind, after_surface_creation, announcement_for_overlay,
    select_feedback_backend,
};
use voisu_app::local_overlay::TriggerRepeatLatch;
use voisu_app::overlay::focus::{self, FocusSource};
use voisu_app::overlay::move_mode::{
    CancelReason, MoveEnd, MoveKey, MoveListener, MoveMode, MoveReply, MoveRequester, settle_save,
};
use voisu_app::overlay::placement::{self, MOVE_PILL, PILL_BOX, Size};
use voisu_app::overlay::reveal::{
    Entered, MapToken, PaintToken, REVEAL_DEADLINE, RemapToken, ResolveToken, RevealHold,
};
use voisu_app::overlay::waveform::{Waveform, poll_target};
use voisu_app::overlay::{
    LIMIT_APPROACHING_CLASS, LIMIT_WARNING_CLASS, LevelPollAction, LevelPollLatch, LimitWarning,
    LimitWarningLatch, NoSpeechNotifyLatch, ObservedSignal, OverlayPhase, OverlayView,
    PILL_BAR_COUNT, PILL_BAR_GAP, PILL_BAR_WIDTH, PILL_HEIGHT, PILL_MAX_LINES, PILL_WIDTH,
    PositionWatch, PresentationController, PresentationTracker, RecordingNotifyLatch,
    RungNotification, STATUS_POLL_PERIOD, STATUS_ROUND_TRIP_DEADLINE, SavedPosition, StatusCadence,
    StatusWorker, TickAction, TickObservation, connect_within, edge_falloff_alpha, fetch_status,
    limit_notification_body, limit_warning_class, limit_warning_from_response, needs_fresh_map,
    notification_rung_choice, phase_glyph, pill_text, poll_tick, read_until_eof_within,
    recording_bar_height, recording_bar_rgb, recording_identity, recording_remaining,
    resting_floor, shows_idle, sweep_brightness, text_pill_text_width, text_pill_width,
    write_within,
};
use voisu_core::{Command, Request, Response, socket_path};

fn main() {
    let arguments: Vec<_> = env::args().skip(1).collect();
    // The released binary must answer the standard version/help probes with
    // exit 0 before any GTK/overlay work.
    match arguments.as_slice() {
        [flag] if flag == "--version" || flag == "-V" => {
            println!("voisu-overlay {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        [flag] if flag == "--help" || flag == "-h" => {
            println!(
                "voisu-overlay — the optional Voisu feedback observer.\n\nusage: voisu-overlay [--report-backend|--supervise|--version|-V|--help|-h]"
            );
            return;
        }
        _ => {}
    }
    let exit_code = if arguments.as_slice() == ["--supervise"] {
        supervise_overlay()
    } else {
        run_overlay(arguments.as_slice())
    };
    std::process::exit(exit_code);
}

/// Runs the observer under a bounded, process-local restart policy. It only
/// respawns this executable; the daemon is never addressed, signalled, or
/// restarted by this code.
fn supervise_overlay() -> i32 {
    let executable = match env::current_exe() {
        Ok(executable) => executable,
        Err(error) => {
            eprintln!(
                "overlay_feedback backend=none degradation=supervisor-current-exe-error error={error}"
            );
            return 1;
        }
    };
    let started = Instant::now();
    let mut policy = OverlayRestartPolicy::default();
    loop {
        let status = match ProcessCommand::new(&executable).status() {
            Ok(status) => status,
            Err(error) => {
                eprintln!(
                    "overlay_feedback backend=none degradation=supervisor-spawn-failure error={error}"
                );
                return 1;
            }
        };
        if status.success() {
            return 0;
        }
        if !policy.record_failure(started.elapsed()).should_restart() {
            eprintln!("overlay_feedback backend=none degradation=restart-limit-reached");
            // Exit cleanly so a systemd unit invoking --supervise cannot undo
            // this process's bounded policy with an outer failure restart.
            return 0;
        }
        eprintln!(
            "overlay_feedback backend=none degradation=overlay-process-failure action=restart"
        );
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn run_overlay(arguments: &[String]) -> i32 {
    let report_only = match arguments {
        [] => false,
        [flag] if flag == "--report-backend" => true,
        _ => {
            eprintln!("usage: voisu-overlay [--report-backend|--supervise]");
            return 2;
        }
    };

    // No graphical display at all: the persistent journal observer is the
    // truthful last-resort feedback backend, and GTK is never asked to init.
    let preflight = environment_capabilities(false);
    if !preflight.display_available {
        let selection = select_feedback_backend(preflight);
        report(selection);
        return if report_only {
            0
        } else {
            run_journal_feedback(selection)
        };
    }

    // Only a Wayland session can use Layer Shell (rung 1), and probing that
    // needs GTK. Every other display session goes straight to the
    // desktop-notification rung, which talks to org.freedesktop.Notifications
    // and needs no GTK display — so GTK is never initialized there (an X11 /
    // Cinnamon host must not be gated behind a GDK init it does not need).
    if preflight.session != SessionKind::Wayland {
        let selection = select_feedback_backend(preflight);
        report(selection);
        return if report_only {
            0
        } else {
            run_notification_feedback(selection)
        };
    }

    // A Wayland session: initialize GTK to probe Layer Shell. If GTK/GDK cannot
    // init, notifications still work over D-Bus, so fall to the notification
    // rung rather than the journal.
    if let Err(error) = gtk::init() {
        let selection = FeedbackSelection {
            backend: FeedbackBackend::DesktopNotification,
            degradation: Some(FeedbackDegradation::LayerShellUnavailable),
        };
        report_with_error(selection, &error.to_string());
        return if report_only {
            0
        } else {
            run_notification_feedback(selection)
        };
    }

    let capabilities = environment_capabilities(gtk4_layer_shell::is_supported());
    let selection = select_feedback_backend(capabilities);
    report(selection);
    if report_only {
        return 0;
    }

    if selection.backend == FeedbackBackend::LayerShell {
        let application = gtk::Application::builder()
            .application_id("org.voisu.Overlay")
            .build();
        application.connect_activate(move |application| build_feedback(application, selection));
        return i32::from(application.run());
    }

    // Wayland without Layer Shell: rung 2 is skipped, so use the notification
    // rung directly. GTK was initialized only to probe Layer Shell.
    run_notification_feedback(selection)
}

/// Inputs collected outside the pure selector. GTK and Layer Shell APIs stay
/// in this adapter so contract tests need neither a compositor nor a display.
fn environment_capabilities(layer_shell_supported: bool) -> FeedbackCapabilities {
    let wayland_display = env::var("WAYLAND_DISPLAY").ok();
    let x11_display = env::var("DISPLAY").ok();
    // Session detection is the single source of truth in voisu-core, shared with
    // the clipboard backend and doctor; the adapter only gathers the raw facts.
    // Empty values name no endpoint and count as absent.
    let session_type = env::var("XDG_SESSION_TYPE").ok();
    let resolution = voisu_core::resolve_session(
        wayland_display.as_deref(),
        x11_display.as_deref(),
        session_type.as_deref(),
    );
    let has_wayland = wayland_display
        .as_deref()
        .is_some_and(|value| !value.is_empty());
    let has_x11 = x11_display
        .as_deref()
        .is_some_and(|value| !value.is_empty());
    let display_available = match resolution.session {
        SessionKind::Wayland => has_wayland,
        SessionKind::X11 => has_x11,
        SessionKind::Unknown => has_wayland || has_x11,
    };
    FeedbackCapabilities {
        session: resolution.session,
        display_available,
        xwayland_fallback: resolution.xwayland_fallback,
        layer_shell_supported,
    }
}

fn report(selection: FeedbackSelection) {
    eprintln!("{}", selection.report_line());
}

fn report_with_error(selection: FeedbackSelection, error: &str) {
    eprintln!("{} error={error}", selection.report_line());
}

/// Keeps the observer useful where no graphical feedback backend can exist.
/// This has no GTK application or daemon control path: it only polls the
/// public OverlayStatus response and writes state transitions to the journal.
fn run_journal_feedback(selection: FeedbackSelection) -> i32 {
    let _moves =
        refuse_moves("The Overlay has no display to show the pill on, so it can't be moved here.");
    let mut controller = PresentationController::default();
    let mut previous = OverlayView::HIDDEN;
    loop {
        let now = Instant::now();
        let view = match read_status() {
            Some(response) => controller.observe(&response, now),
            None => controller.observe_unreachable(now),
        };
        if view != previous {
            eprintln!(
                "{} phase={}",
                selection.report_line(),
                overlay_phase_label(view.phase)
            );
            previous = view;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

const fn overlay_phase_label(phase: OverlayPhase) -> &'static str {
    match phase {
        OverlayPhase::Hidden => "hidden",
        OverlayPhase::Recording => "recording",
        OverlayPhase::Processing => "processing",
        OverlayPhase::Success => "success",
        OverlayPhase::Failure => "failure",
        OverlayPhase::Loading => "loading",
        OverlayPhase::Unavailable => "unavailable",
        OverlayPhase::NoSpeech => "no_speech",
        OverlayPhase::Copied => "copied",
    }
}

fn build_feedback(application: &gtk::Application, selection: FeedbackSelection) {
    if selection.backend == FeedbackBackend::DesktopNotification {
        install_notification_feedback(application);
        return;
    }

    let window = gtk::ApplicationWindow::builder()
        .application(application)
        .default_width(PILL_BOX.0)
        .default_height(PILL_BOX.1)
        .resizable(false)
        .decorated(false)
        .focusable(false)
        .can_focus(false)
        .build();

    if selection.backend == FeedbackBackend::LayerShell {
        window.init_layer_shell();
        window.set_namespace(Some("voisu-overlay"));
        window.set_layer(Layer::Overlay);
        // Anchored to the top-left corner only and pushed into place with
        // margins (see `PillPlacement`), so the pill can sit anywhere.
        for (edge, anchored) in [
            (Edge::Top, true),
            (Edge::Left, true),
            (Edge::Bottom, false),
            (Edge::Right, false),
        ] {
            window.set_anchor(edge, anchored);
        }
        window.set_keyboard_mode(KeyboardMode::None);
        window.set_exclusive_zone(-1);
    }
    // Move requests from `voisu overlay-position move` and the TUI. Without
    // the socket the pill still works; it just can't be dragged.
    let move_listener = match MoveListener::bind() {
        Ok(listener) => Some(Rc::new(listener)),
        Err(error) => {
            eprintln!("overlay_move listener=unavailable error={error}");
            None
        }
    };
    // Fallback (regular-surface) path, e.g. GNOME/Mutter which does not
    // implement zwlr_layer_shell_v1. The window is already frameless
    // (decorated(false)) and non-resizable at the capsule's default size, so it
    // reads as an overlay rather than a normal app window. Corner positioning is
    // best-effort only: Wayland gives a regular toplevel no global positioning
    // API, so we do NOT fight the compositor for a screen corner — it places the
    // window, and resurfacing (below) keeps it visible. Keep-above is likewise
    // impossible for a plain toplevel, so `install_surface_feedback` re-presents
    // the window on each transition into a visible phase instead.
    // Realization creates the GdkSurface on the first real show. A present
    // surface is honest proof of local surface creation, so install the
    // click-through input region. GTK realizing without a surface is the only
    // surface failure detectable in-process; fall back to a desktop
    // notification then. A compositor that REJECTS the surface — e.g. a Layer
    // Shell protocol error — instead terminates the process, and the bounded
    // `--supervise` policy converts that into explicit degraded behavior, never
    // a false in-process timer on a healthy compositor.
    let switched = Rc::new(Cell::new(false));
    let status_worker = Rc::new(StatusWorker::spawn());
    window.connect_realize({
        let application = application.clone();
        let switched = Rc::clone(&switched);
        let status_worker = Rc::clone(&status_worker);
        let move_listener = move_listener.clone();
        move |window| match window.surface() {
            Some(surface) => {
                let empty_region = gtk::cairo::Region::create();
                surface.set_input_region(Some(&empty_region));
            }
            None => {
                let effective = after_surface_creation(selection, false);
                report(effective);
                switched.set(true);
                window.set_visible(false);
                status_worker.stop();
                if let Some(listener) = &move_listener {
                    listener.refuse(NO_SURFACE_MOVE);
                }
                install_notification_feedback(&application);
            }
        }
    });

    let label = gtk::Label::builder()
        .label("")
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .justify(gtk::Justification::Center)
        .build();
    label.add_css_class("state-label");
    label.set_hexpand(true);
    label.set_vexpand(true);
    let meter = gtk::DrawingArea::builder()
        .content_height(METER_HEIGHT)
        .build();
    // Graphics-first phases (Recording/Processing/NoSpeech) hide the label and
    // glyph widgets entirely (see render_surface), so the meter is the only
    // visible child and must be free to fill the whole pill interior.
    meter.set_hexpand(true);
    meter.set_halign(gtk::Align::Fill);
    // The pre-waveform glyph slot ("⚠" on Failure, "✓" on Success). It is
    // hidden whenever empty (see render_surface) and centers itself when it
    // is the capsule's only visible child.
    let glyph = gtk::Label::builder().label("").build();
    glyph.add_css_class("meter");
    glyph.set_hexpand(true);
    glyph.set_halign(gtk::Align::Center);
    let waveform = Rc::new(RefCell::new(Waveform::default()));
    let reduced_motion = gtk::Settings::default()
        .map(|settings| !settings.is_gtk_enable_animations())
        .unwrap_or(true);
    // Reset on each entry into Processing so the sweep always enters from the
    // left, as on Windows.
    let sweep_started = Rc::new(Cell::new(Instant::now()));
    // What the meter is currently painted for. One cell, not two: the phase and
    // its warning stage are always set together, and the draw func runs on
    // GTK's schedule rather than the poll's, so it must never see a half-update.
    let rendered = Rc::new(Cell::new(MeterState::HIDDEN));
    meter.set_draw_func({
        let waveform = Rc::clone(&waveform);
        let rendered = Rc::clone(&rendered);
        let sweep_started = Rc::clone(&sweep_started);
        move |_, context, width, height| {
            draw_meter(
                context,
                width,
                height,
                &waveform.borrow(),
                rendered.get(),
                sweep_started.get(),
                reduced_motion,
            );
        }
    });
    let capsule = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    // The capsule must BE the 120x40 pill: its size request is the pill's
    // (see `size_pill`), and the fixed box below gives it exactly that. GTK
    // widget margins sit OUTSIDE the styled background, so set_margin_* would
    // shrink the drawn pill and let peak bars bleed past its rounded corners;
    // the interior spacing is CSS `padding` (which GTK paints INSIDE the
    // background) instead — see the CSS below. Result: capsule 120x40 (radius
    // 20), meter interior 104x28. A text state widens it.
    capsule.append(&label);
    capsule.append(&meter);
    capsule.append(&glyph);
    // While a fresh map is held (see `PillPlacement`) the capsule is at
    // opacity 0, which GTK doesn't draw at all, and a window that draws
    // nothing commits no frame. The holder, laid over the capsule but never
    // measured, then draws one empty Cairo node, so each held frame, and the
    // margins with it, still reaches the compositor.
    let holder = gtk::DrawingArea::new();
    holder.set_draw_func(|_, _, _, _| {});
    holder.set_can_target(false);
    holder.set_visible(false);
    let layers = gtk::Overlay::new();
    layers.set_child(Some(&capsule));
    layers.add_overlay(&holder);
    // The surface is one fixed, transparent box big enough for every pill
    // state (and click-through, see the realize handler above); the capsule
    // sits inside it at its own size, put where `PillPlacement` says. A state
    // change then never resizes the surface or moves its margins.
    let frame = gtk::Fixed::new();
    frame.set_size_request(PILL_BOX.0, PILL_BOX.1);
    frame.put(&layers, 0.0, 0.0);
    window.set_child(Some(&frame));
    window.set_visible(false);

    let css = gtk::CssProvider::new();
    css.load_from_data(
        "window, window.background, window.csd, window.background.csd, window decoration, window.background decoration { background: transparent; background-color: transparent; background-image: none; box-shadow: none; border: none; outline: none; }
         window * { background-color: transparent; background-image: none; box-shadow: none; }
         .capsule { background: rgba(23, 25, 29, 0.96); border-radius: 20px; border: 1px solid rgba(244, 245, 247, 0.28); padding: 5px 7px; }
         .capsule.failure, .capsule.loading, .capsule.unavailable, .capsule.copied, .capsule.limitsoon { padding: 4px 14px; }
         .capsule .state-label, .capsule .meter { color: #F4F5F7; font-size: 10pt; font-weight: 600; }
         .capsule.processing .state-label, .capsule.processing .meter { color: #8FB4FF; }
         .capsule.success .state-label, .capsule.success .meter { color: #65D6A0; font-size: 13pt; }
         .capsule.failure { border: 1px solid rgba(255, 138, 138, 0.9); box-shadow: 0 0 8px rgba(255, 138, 138, 0.35); }
         .capsule.failure .state-label, .capsule.failure .meter { color: #FF8A8A; }
         .capsule.loading .state-label, .capsule.loading .meter { color: #8FB4FF; }
         .capsule.unavailable .state-label, .capsule.unavailable .meter { color: #FFB454; }
         .capsule.nospeech .state-label, .capsule.nospeech .meter { color: #FFB454; }
         .capsule.copied .state-label { color: #FFB454; }
         .capsule.limitsoon .state-label { color: #FFB454; }
         .capsule.limitwarn { border: 1px solid rgba(255, 138, 138, 0.9); box-shadow: 0 0 8px rgba(255, 138, 138, 0.35); }
         .capsule.moving { border: 1px dashed rgba(244, 245, 247, 0.55); padding: 0 3px; }
         .move-button { min-width: 24px; min-height: 24px; padding: 0; margin: 0; border-radius: 12px; background: transparent; background-image: none; border: 0; box-shadow: none; outline: none; color: #F4F5F7; font-size: 11pt; font-weight: 700; }
         .move-button:hover { background: rgba(244, 245, 247, 0.14); }
         .move-button:active { background: rgba(244, 245, 247, 0.22); }
         .move-button.cancel { color: #FF8A8A; }
         .move-button.cancel:hover { background: rgba(255, 138, 138, 0.22); }
         .move-button.confirm { color: #65D6A0; }
         .move-button.confirm:hover { background: rgba(101, 214, 160, 0.28); }",
    );
    capsule.add_css_class("capsule");
    gtk::style_context_add_provider_for_display(
        &gtk::prelude::RootExt::display(&window),
        &css,
        // Above USER (800): a theme-generated ~/.config/gtk-4.0/gtk.css (e.g.
        // `window { background: @window_bg_color; }`) loads at USER priority
        // and would otherwise repaint the overlay surface as a solid box
        // behind the pill. Every window of this process (pill and move
        // window) shares this display, so one provider covers them all.
        gtk::STYLE_PROVIDER_PRIORITY_USER + 1,
    );

    // Hidden at Idle: no startup present() and no styled empty-capsule flash
    // (window.set_visible(false) above stays in effect). The window becomes
    // visible only when a visible phase arrives via render_surface, and the
    // realize probe above runs on that first real show — not on a startup
    // flash. Polling starts immediately so an early Recording is shown without
    // the old 500 ms + 200 ms grace.
    install_surface_feedback(
        application.clone(),
        selection,
        CapsuleFeedback {
            window,
            label,
            meter,
            glyph,
            capsule,
            frame,
            layers,
            holder,
            waveform,
            rendered,
            sweep_started,
            reduced_motion,
            switched,
            status_worker,
            move_listener,
        },
    );
}

/// Owned handles for the capsule's widgets and shared render state, moved into
/// the poll loop's closure. Grouping them keeps `install_surface_feedback` under
/// clippy's `too_many_arguments` limit; construction and destructuring are
/// plain moves — no behavior change. (The borrowed view handed to
/// `render_surface` each tick is `CapsuleSurface`.)
struct CapsuleFeedback {
    window: gtk::ApplicationWindow,
    label: gtk::Label,
    meter: gtk::DrawingArea,
    glyph: gtk::Label,
    capsule: gtk::Box,
    /// The fixed box the surface is, and the layers moved inside it; see
    /// `PillPlacement`.
    frame: gtk::Fixed,
    layers: gtk::Overlay,
    /// Draws the held frames of a fresh map; see `PillPlacement`.
    holder: gtk::DrawingArea,
    waveform: Rc<RefCell<Waveform>>,
    rendered: Rc<Cell<MeterState>>,
    sweep_started: Rc<Cell<Instant>>,
    reduced_motion: bool,
    switched: Rc<Cell<bool>>,
    status_worker: Rc<StatusWorker>,
    move_listener: Option<Rc<MoveListener>>,
}

fn install_surface_feedback(
    application: gtk::Application,
    // Rung 2 is gone, so the only windowed backend is Layer Shell and the
    // fallback branch below is inert; the selection is no longer consulted here.
    _selection: FeedbackSelection,
    feedback: CapsuleFeedback,
) {
    let CapsuleFeedback {
        window,
        label,
        meter,
        glyph,
        capsule,
        frame,
        layers,
        holder,
        waveform,
        rendered,
        sweep_started,
        reduced_motion,
        switched,
        status_worker,
        move_listener,
    } = feedback;
    let controller = Rc::new(RefCell::new(PresentationController::default()));
    // Rung 2 (a plain GTK window) is skipped, so the only windowed backend that
    // reaches here is Layer Shell, which the compositor keeps above and which
    // has no "buried window" problem. The resurface/notify fallback behavior is
    // therefore never needed on this path.
    let is_fallback = false;
    let tracker = Rc::new(RefCell::new(PresentationTracker::default()));
    let notify_latch = Rc::new(RefCell::new(RecordingNotifyLatch::default()));
    let no_speech_latch = Rc::new(RefCell::new(NoSpeechNotifyLatch::default()));
    let limit_latch = Rc::new(RefCell::new(LimitWarningLatch::default()));
    let level_latch = Rc::new(RefCell::new(LevelPollLatch::default()));
    let level_worker = Rc::new(RefCell::new(None::<LevelWorker>));
    let animation = MeterAnimation::default();
    let trigger_latch = Rc::new(RefCell::new(TriggerRepeatLatch::default()));
    let cadence = Rc::new(Cell::new(STATUS_POLL_PERIOD));
    let tick_cadence = Rc::clone(&cadence);
    let mut position_watch = PositionWatch::default();
    // Where the pill goes, and where it sits on the output it was given.
    let position = Rc::new(RefCell::new(SavedPosition::new(
        voisu_app::config::overlay_position(),
    )));
    let placement = PillPlacement::install(
        &window,
        &frame,
        &layers,
        capsule.upcast_ref(),
        &holder,
        &position,
    );
    // Set when the config file changes or a move is saved: re-read the
    // position, so a change lands even while a result pill is on screen.
    let reread = Rc::new(Cell::new(false));
    let config_monitor = watch_config(&reread);
    let busy = Rc::new(Cell::new(false));
    let idle_as_of = Rc::new(Cell::new(None::<Instant>));
    let moves = move_listener.map(|listener| {
        let moves = Rc::new(RefCell::new(MoveController {
            application: application.clone(),
            main_window: window.clone(),
            placement: Rc::clone(&placement),
            listener,
            position: Rc::clone(&position),
            reread: Rc::clone(&reread),
            busy: Rc::clone(&busy),
            idle_as_of: Rc::clone(&idle_as_of),
            session: None,
        }));
        // Its own clock, so ✓, ✗ and the timeouts never wait on a slow daemon.
        gtk::glib::timeout_add_local(MOVE_TICK, {
            let moves = Rc::clone(&moves);
            move || {
                moves.borrow_mut().tick();
                gtk::glib::ControlFlow::Continue
            }
        });
        moves
    });
    poll_at_cadence(cadence, move || {
        let _monitor = &config_monitor;
        if switched.get() {
            // A genuine surface-creation failure handed feedback to the
            // notification backend; stop driving the retired window.
            animation.stop();
            if let Some(worker) = level_worker.borrow_mut().take() {
                worker.stop();
            }
            status_worker.stop();
            return gtk::glib::ControlFlow::Break;
        }
        let Some(observation) = status_worker.take_latest() else {
            return gtk::glib::ControlFlow::Continue;
        };
        tick_cadence.set(observation.period);
        let idle_reply = shows_idle(observation.response.as_ref());
        let now = Instant::now();
        // Status I/O runs on StatusWorker. The GTK tick only takes the newest
        // finished round trip, so a stalled daemon cannot freeze the loop.
        let (view, signal, warning, identity, remaining) = match observation.response {
            Some(response) => {
                let view = controller.borrow_mut().observe(&response, now);
                // Headroom and identity are read off the same reply the phase
                // came from, so the capsule can never be amber for a Recording
                // that already ended, nor latched against a different one.
                (
                    view,
                    ObservedSignal::Reachable(view.phase),
                    limit_warning_from_response(&response),
                    recording_identity(&response).map(str::to_owned),
                    recording_remaining(&response),
                )
            }
            None => (
                controller.borrow_mut().observe_unreachable(now),
                ObservedSignal::Unreachable,
                None,
                None,
                None,
            ),
        };
        if view.phase == OverlayPhase::Processing
            && rendered.get().phase != OverlayPhase::Processing
        {
            sweep_started.set(Instant::now());
        }
        // A Recording ends move mode at once, so the pill shows it. A ✓
        // pressed meanwhile waits for a reply, to a status sent after it,
        // saying Voisu is idle (`idle_as_of`), so a Recording that started
        // first always wins over the save. A failed poll moves neither.
        busy.set(matches!(
            view.phase,
            OverlayPhase::Recording | OverlayPhase::Processing
        ));
        if busy.get() {
            idle_as_of.set(None);
        } else if idle_reply {
            idle_as_of.set(Some(observation.requested_at));
        }
        if let Some(moves) = &moves
            && busy.get()
        {
            moves.borrow_mut().cancel_for_recording();
        }
        // Re-read the position whenever a Recording begins, the pill comes up
        // from hidden or the config changes, off this thread; the answer is
        // applied below.
        if reread.take() {
            position_watch.refresh();
        }
        let before = rendered.get().phase;
        if view.phase != OverlayPhase::Hidden
            && (before == OverlayPhase::Hidden
                || (view.phase == OverlayPhase::Recording && before != OverlayPhase::Recording))
        {
            position_watch.refresh();
        }
        if let Some(saved) = position_watch.take() {
            position.borrow_mut().apply(saved);
        }
        // While the pill is being moved, the move window stands in for it.
        let moving = moves
            .as_ref()
            .is_some_and(|moves| moves.borrow().is_moving());
        if !moving
            && let Some(pill) = render_surface(
                CapsuleSurface {
                    window: &window,
                    label: &label,
                    meter: &meter,
                    glyph: &glyph,
                    container: &capsule,
                },
                &rendered,
                view,
                warning,
                remaining,
            )
        {
            // A new Recording over a pill still up, or still waiting on its
            // map, is mapped afresh, so it goes on the output focused now.
            let fresh = needs_fresh_map(before, view.phase);
            if fresh && window.is_visible() {
                window.set_visible(false);
            }
            // Placed before it is shown. A fresh map is mapped by the
            // placement once it knows the saved position and, where the
            // compositor says, the focused output; it never appears at a
            // stale spot or jumps once the output is known.
            if !window.is_layer_window() {
                window.set_visible(true);
            } else if window.is_visible() {
                placement.place(pill);
            } else {
                placement.request_map(pill, fresh);
            }
            meter.queue_draw();
        }
        // Hidden, or standing aside for move mode: a map still waiting on its
        // answer is dropped, and the next pill goes wherever the compositor
        // picks again.
        if (moving || view.phase == OverlayPhase::Hidden)
            && window.is_layer_window()
            && !window.is_visible()
        {
            placement.hidden();
        }
        match level_latch.borrow_mut().observe(signal) {
            LevelPollAction::Arm => {
                // A new Recording starts from silence, never from the last
                // one's tail.
                waveform.borrow_mut().reset();
                *level_worker.borrow_mut() = Some(LevelWorker::spawn());
            }
            LevelPollAction::Disarm => {
                if let Some(worker) = level_worker.borrow_mut().take() {
                    worker.stop();
                }
                waveform.borrow_mut().reset();
                meter.queue_draw();
            }
            LevelPollAction::Keep => {}
        }
        // Frames are drawn only while something on the meter moves: live
        // levels while Recording, the light sweep while Processing (static
        // under reduced motion). Every other phase, hidden included, has no
        // tick callback at all.
        let animating = match view.phase {
            OverlayPhase::Recording => true,
            OverlayPhase::Processing => !reduced_motion,
            _ => false,
        };
        if animating {
            animation.start(&meter, &waveform, &level_worker);
        } else {
            animation.stop();
        }
        // render_surface realizes the window on its first real show; the realize
        // callback may have found no surface and handed feedback to the
        // notification backend, setting `switched`. The pure `poll_tick` owns the
        // ordering: it breaks on that handoff BEFORE the tracker or latch observe
        // this tick, so a retired window is never re-presented and no duplicate
        // notification is sent. The bin only runs the resulting side effects.
        // Bind before matching: a `match` scrutinee keeps its temporary `RefMut`
        // guards alive for the whole block, and the warning arm below re-borrows
        // `limit_latch` to commit — inside this C callback that double borrow is
        // a non-unwinding panic that aborts the whole overlay process.
        let action = poll_tick(
            switched.get(),
            is_fallback,
            TickObservation {
                view,
                signal,
                identity: identity.as_deref(),
                warning,
            },
            &mut tracker.borrow_mut(),
            &mut notify_latch.borrow_mut(),
            &mut no_speech_latch.borrow_mut(),
            &mut limit_latch.borrow_mut(),
        );
        match action {
            TickAction::Break => {
                animation.stop();
                if let Some(worker) = level_worker.borrow_mut().take() {
                    worker.stop();
                }
                gtk::glib::ControlFlow::Break
            }
            TickAction::Continue {
                resurface,
                notify,
                notify_no_speech,
                notify_limit,
            } => {
                // Wayland denies a plain toplevel keep-above; re-present it on
                // each transition into a visible phase to resurface above
                // occluders.
                if resurface {
                    window.present();
                }
                // A buried fallback window may be missed on GNOME, so signal
                // Recording start with a bounded desktop notification. Failure
                // here never breaks the overlay — send_notification cannot panic
                // and its delivery is the compositor's concern.
                let first_identity = trigger_latch.borrow_mut().observe(identity.as_deref());
                if notify && (identity.is_none() || first_identity) {
                    let notification = gtk::gio::Notification::new("Voisu");
                    notification.set_body(Some(announcement_for_overlay(view)));
                    application.send_notification(Some("overlay-recording"), &notification);
                }
                if notify_no_speech {
                    let notification = gtk::gio::Notification::new("Voisu");
                    notification.set_body(Some(OverlayView::no_speech().visible_label));
                    application.send_notification(Some("overlay-nospeech"), &notification);
                }
                // Approaching-limit warning. Same fire-and-forget contract as
                // the notifications above: it cannot fail into, block, or
                // otherwise touch the Recording's delivery, which the daemon
                // owns and which this process only observes.
                if notify_limit.is_some() {
                    if let Some(body) = notify_limit
                        .zip(remaining)
                        .and_then(|(warning, left)| limit_notification_body(warning, left))
                    {
                        let notification = gtk::gio::Notification::new("Voisu");
                        notification.set_body(Some(body.as_str()));
                        application.send_notification(Some("overlay-limit"), &notification);
                    }
                    // send_notification cannot refuse and suppression is
                    // deliberate, so this path always settles the stage. Left
                    // outstanding it would be rollback-able by a later caller.
                    limit_latch.borrow_mut().commit();
                }
                gtk::glib::ControlFlow::Continue
            }
        }
    });
}

/// Runs `tick` on the GTK main loop at the period last stored in `cadence`.
/// A glib timeout's interval is fixed once added, so when the tick asks for a
/// different cadence (fast while Processing, slow otherwise) the current
/// source is retired and an identical one is re-added at the new period.
fn poll_at_cadence(
    cadence: Rc<Cell<Duration>>,
    tick: impl FnMut() -> gtk::glib::ControlFlow + 'static,
) {
    let tick: Rc<RefCell<dyn FnMut() -> gtk::glib::ControlFlow>> = Rc::new(RefCell::new(tick));
    schedule_at_cadence(cadence, tick);
}

fn schedule_at_cadence(
    cadence: Rc<Cell<Duration>>,
    tick: Rc<RefCell<dyn FnMut() -> gtk::glib::ControlFlow>>,
) {
    let period = cadence.get();
    gtk::glib::timeout_add_local(period, move || {
        let flow = (tick.borrow_mut())();
        if matches!(flow, gtk::glib::ControlFlow::Break) {
            return gtk::glib::ControlFlow::Break;
        }
        if cadence.get() != period {
            schedule_at_cadence(Rc::clone(&cadence), Rc::clone(&tick));
            return gtk::glib::ControlFlow::Break;
        }
        gtk::glib::ControlFlow::Continue
    });
}

/// How often move mode looks for requests, ✓/✗, a vanished client and the
/// idle timeout. Its own clock, independent of the status poll.
const MOVE_TICK: Duration = Duration::from_millis(100);

/// Why a move is refused on the notification fallback.
const NO_LAYER_SHELL_MOVE: &str = "This desktop has no layer-shell support (the Overlay is using notifications), so the pill can't be moved here.";

/// Why a move is refused after the pill's surface failed.
const NO_SURFACE_MOVE: &str = "The Overlay couldn't show its pill on this desktop (it is using notifications), so it can't be moved.";

/// One move-mode button, round, in logical pixels (Windows' size).
const MOVE_BUTTON: i32 = 24;

/// The sound bars' height in the pill (the 40 px pill less its 5 px padding
/// and 1 px border, top and bottom), in move mode too, so the bars look the
/// same in both.
const METER_HEIGHT: i32 = 28;

/// Space between each button and the bars.
const MOVE_BUTTON_GAP: i32 = 5;

/// Holds the move socket on a backend with no pill to drag, so a move request
/// gets a clear refusal instead of "isn't running". Keep the result alive.
fn refuse_moves(reason: &str) -> Option<MoveListener> {
    MoveListener::bind_refusing(reason)
        .map_err(|error| eprintln!("overlay_move listener=unavailable error={error}"))
        .ok()
}

/// Runs move mode on the GTK thread: takes requests off the move socket,
/// shows the move window in place of the pill, and reports how it ended.
struct MoveController {
    application: gtk::Application,
    main_window: gtk::ApplicationWindow,
    /// The main pill's placement, so a move drops a map still resolving.
    placement: Rc<PillPlacement>,
    listener: Rc<MoveListener>,
    /// Where the pill goes, as last read from the config. A move starts from
    /// it; a save reaches it only through the config, once the client has
    /// written it.
    position: Rc<RefCell<SavedPosition>>,
    /// Asks the status tick to re-read the saved position.
    reread: Rc<Cell<bool>>,
    /// A Recording or its processing is on screen.
    busy: Rc<Cell<bool>>,
    /// When the newest status whose reply said Voisu was idle was sent.
    idle_as_of: Rc<Cell<Option<Instant>>>,
    session: Option<MoveSession>,
}

/// One move in progress.
struct MoveSession {
    window: gtk::ApplicationWindow,
    requester: MoveRequester,
    state: Rc<RefCell<MoveState>>,
}

/// Shared between the move window's handlers and the controller's tick.
struct MoveState {
    mode: MoveMode,
    /// Set by ✓, ✗, Enter or Esc, with when; acted on at the next tick (a
    /// save once [`settle_save`] settles it). Once set, the pill takes no
    /// more drags, clicks or keys, so the spot saved is the spot shown.
    end: Option<(MoveEnd, Instant)>,
}

impl MoveController {
    fn is_moving(&self) -> bool {
        self.session.is_some()
    }

    fn tick(&mut self) {
        let now = Instant::now();
        while let Some(mut requester) = self.listener.take() {
            let refusal = if self.session.is_some() {
                Some("The Overlay is already being moved.")
            } else if self.busy.get() {
                Some("Voisu is busy with a Recording. Try again when it finishes.")
            } else if !self.main_window.is_layer_window() {
                Some(NO_LAYER_SHELL_MOVE)
            } else {
                None
            };
            match refusal {
                Some(reason) => {
                    requester.reply(&MoveReply::Error(reason.to_owned()));
                }
                None => self.start(requester, now),
            }
        }
        let end = self.session.as_ref().and_then(|session| {
            let state = session.state.borrow();
            match state.end {
                Some((MoveEnd::Save(position), pressed)) => settle_save(
                    position,
                    pressed,
                    self.idle_as_of.get(),
                    self.busy.get(),
                    session.requester.gone(),
                    now,
                ),
                Some((end, _)) => Some(end),
                None => state
                    .mode
                    .tick(now, self.busy.get(), session.requester.gone()),
            }
        });
        if let Some(end) = end {
            self.finish(end);
        }
    }

    /// A Recording started: drop the move so the pill can show it.
    fn cancel_for_recording(&mut self) {
        if self.session.is_some() {
            self.finish(MoveEnd::Cancel(CancelReason::Recording));
        }
    }

    fn start(&mut self, mut requester: MoveRequester, now: Instant) {
        let original = self.position.borrow().current();
        let state = Rc::new(RefCell::new(MoveState {
            mode: MoveMode::start(original, now),
            end: None,
        }));
        let window = build_move_window(&self.application, &state);
        if !requester.reply(&MoveReply::Moving) {
            window.destroy();
            return;
        }
        self.main_window.set_visible(false);
        // A fresh map still waiting on its answer must not map the pill
        // under the move window.
        if self.main_window.is_layer_window() {
            self.placement.hidden();
        }
        window.present();
        eprintln!("overlay_move start position={original}");
        self.session = Some(MoveSession {
            window,
            requester,
            state,
        });
    }

    fn finish(&mut self, end: MoveEnd) {
        let Some(mut session) = self.session.take() else {
            return;
        };
        // The client writes the config: the Overlay's sandbox can't.
        let told = session.requester.reply(&end.reply());
        session.window.destroy();
        match end {
            MoveEnd::Save(position) => {
                eprintln!("overlay_move end=save position={position} told={told}");
                // Nothing is adopted here: the pill takes the spot only by
                // re-reading the config (the file watch fires when the client
                // writes it), so a save that fails, or a client that left
                // before it could write, leaves the pill where the config
                // says. Which output it shows on stays the compositor's call.
                self.reread.set(true);
            }
            MoveEnd::Cancel(reason) => {
                eprintln!("overlay_move end=cancel reason={reason:?}");
            }
        }
        // The status tick shows the pill again, if there is one to show.
    }
}

/// The move-mode surface: a transparent Layer Shell window over the whole
/// output holding one wider pill, as on Windows: ✗, the idle bars and ✓,
/// with a dashed outline round the lot. Only the pill takes input; everywhere
/// else clicks through. The keyboard is on demand, for Enter and Esc, and only
/// while it exists. The window is left to the compositor's choice of output
/// (the focused one); the position saved is fractions of that output.
fn build_move_window(
    application: &gtk::Application,
    state: &Rc<RefCell<MoveState>>,
) -> gtk::ApplicationWindow {
    let window = gtk::ApplicationWindow::builder()
        .application(application)
        .decorated(false)
        // Resizable, or GTK keeps its 200x200 default instead of taking the
        // whole output the four anchors ask the compositor for.
        .title("Move the Voisu Overlay")
        .build();
    window.init_layer_shell();
    window.set_namespace(Some("voisu-overlay-move"));
    window.set_layer(Layer::Overlay);
    for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
        window.set_anchor(edge, true);
    }
    window.set_exclusive_zone(-1);
    window.set_keyboard_mode(KeyboardMode::OnDemand);
    window.connect_realize(|window| {
        if let Some(surface) = window.surface() {
            surface.set_input_region(Some(&gtk::cairo::Region::create()));
        }
    });

    let bars = gtk::DrawingArea::builder()
        .content_height(METER_HEIGHT)
        .build();
    bars.set_hexpand(true);
    bars.set_valign(gtk::Align::Center);
    bars.set_draw_func(|_, context, width, height| draw_resting(context, width, height));

    let button = |glyph: &str, class: &str, label: &str| {
        let button = gtk::Button::with_label(glyph);
        button.add_css_class("move-button");
        button.add_css_class(class);
        button.set_size_request(MOVE_BUTTON, MOVE_BUTTON);
        button.set_valign(gtk::Align::Center);
        button.set_focusable(false);
        button.set_cursor_from_name(Some("pointer"));
        button.update_property(&[gtk::accessible::Property::Label(label)]);
        button
    };
    let cancel = button("✗", "cancel", "Cancel moving the Overlay");
    let confirm = button("✓", "confirm", "Save the Overlay position");
    for (button, save) in [(&confirm, true), (&cancel, false)] {
        let state = Rc::clone(state);
        button.connect_clicked(move |_| {
            let mut state = state.borrow_mut();
            if state.end.is_some() {
                return;
            }
            let end = if save {
                state.mode.confirm()
            } else {
                state.mode.cancel()
            };
            state.end = Some((end, Instant::now()));
        });
    }

    // ✗ · bars · ✓ in one capsule, exactly MOVE_PILL in size (CSS border
    // and padding included), so what is painted, placed, saved and clickable
    // are the same rectangle.
    let pill = gtk::Box::new(gtk::Orientation::Horizontal, MOVE_BUTTON_GAP);
    pill.add_css_class("capsule");
    pill.add_css_class("moving");
    pill.set_size_request(MOVE_PILL.0, MOVE_PILL.1);
    pill.append(&cancel);
    pill.append(&bars);
    pill.append(&confirm);
    pill.set_cursor_from_name(Some("grab"));
    pill.update_property(&[gtk::accessible::Property::Label(
        "Voisu Overlay. Drag to move; Enter saves, Escape cancels.",
    )]);

    let fixed = gtk::Fixed::new();
    fixed.put(&pill, 0.0, 0.0);
    // Hidden until the output's size is known and the pill is in place.
    fixed.set_opacity(0.0);
    // The base child is only there to report the output's size.
    let base = gtk::DrawingArea::new();
    base.set_hexpand(true);
    base.set_vexpand(true);
    let layers = gtk::Overlay::new();
    layers.set_child(Some(&base));
    layers.add_overlay(&fixed);
    window.set_child(Some(&layers));

    let output = Rc::new(Cell::new(None::<Size>));
    // The pill's painted size: what GtkFixed allocates it, its minimum
    // request (MOVE_PILL, or more if its CSS ever asks for more). Placement,
    // the saved centre and the input region all use it.
    //
    // The closures below hold the move window's widgets weakly: the drag's
    // are owned by `fixed` itself, so a strong `fixed` or `pill` would keep
    // the whole tree alive after the session window is destroyed.
    let pill_size = {
        let pill = pill.downgrade();
        move || -> Size {
            let Some(pill) = pill.upgrade() else {
                return MOVE_PILL;
            };
            let (width, ..) = pill.measure(gtk::Orientation::Horizontal, -1);
            let (height, ..) = pill.measure(gtk::Orientation::Vertical, width);
            (width.max(MOVE_PILL.0), height.max(MOVE_PILL.1))
        }
    };
    // Puts the pill at the current position and the input region around
    // exactly it.
    let place: Rc<dyn Fn()> = Rc::new({
        let window = window.downgrade();
        let fixed = fixed.downgrade();
        let pill = pill.downgrade();
        let output = Rc::clone(&output);
        let state = Rc::clone(state);
        let pill_size = pill_size.clone();
        move || {
            let (Some(window), Some(fixed), Some(pill), Some(output)) = (
                window.upgrade(),
                fixed.upgrade(),
                pill.upgrade(),
                output.get(),
            ) else {
                return;
            };
            let size = pill_size();
            let origin = placement::pill_margins(state.borrow().mode.current(), output, size);
            fixed.move_(&pill, f64::from(origin.0), f64::from(origin.1));
            fixed.set_opacity(1.0);
            if let Some(surface) = window.surface() {
                let region = gtk::cairo::Region::create_rectangle(&gtk::cairo::RectangleInt::new(
                    origin.0, origin.1, size.0, size.1,
                ));
                surface.set_input_region(Some(&region));
            }
        }
    });
    base.connect_resize({
        let output = Rc::clone(&output);
        let place = Rc::clone(&place);
        move |_, width, height| {
            if width > 0 && height > 0 {
                output.set(Some((width, height)));
                place();
            }
        }
    });

    // Dragging: the gesture sits on the still Fixed, not the moving pill, so
    // its offsets stay true while the pill follows the pointer. A press on
    // ✓ or ✗ is theirs, never a drag.
    let drag = gtk::GestureDrag::new();
    let grabbed = Rc::new(Cell::new(None::<(f64, f64)>));
    drag.connect_drag_begin({
        let output = Rc::clone(&output);
        let state = Rc::clone(state);
        let grabbed = Rc::clone(&grabbed);
        let pill = pill.downgrade();
        let fixed = fixed.downgrade();
        let pill_size = pill_size.clone();
        move |gesture, x, y| {
            let (Some(pill), Some(fixed)) = (pill.upgrade(), fixed.upgrade()) else {
                gesture.set_state(gtk::EventSequenceState::Denied);
                return;
            };
            let picked = fixed.pick(x, y, gtk::PickFlags::DEFAULT);
            let on_pill = picked.as_ref().is_some_and(|widget| {
                (widget == pill.upcast_ref::<gtk::Widget>() || widget.is_ancestor(&pill))
                    && widget.ancestor(gtk::Button::static_type()).is_none()
            });
            // After ✓ (or Enter) the pill holds still until the save settles.
            let settling = state.borrow().end.is_some();
            let Some(output) = output.get().filter(|_| on_pill && !settling) else {
                gesture.set_state(gtk::EventSequenceState::Denied);
                return;
            };
            gesture.set_state(gtk::EventSequenceState::Claimed);
            let size = pill_size();
            let origin = placement::pill_margins(state.borrow().mode.current(), output, size);
            grabbed.set(Some((
                f64::from(origin.0) + f64::from(size.0) / 2.0,
                f64::from(origin.1) + f64::from(size.1) / 2.0,
            )));
            pill.set_cursor_from_name(Some("grabbing"));
        }
    });
    drag.connect_drag_update({
        let output = Rc::clone(&output);
        let state = Rc::clone(state);
        let grabbed = Rc::clone(&grabbed);
        let place = Rc::clone(&place);
        let pill_size = pill_size.clone();
        move |_, dx, dy| {
            let (Some(start), Some(output)) = (grabbed.get(), output.get()) else {
                return;
            };
            if state.borrow().end.is_some() {
                return;
            }
            let position =
                placement::position_at((start.0 + dx, start.1 + dy), output, pill_size());
            state.borrow_mut().mode.drag_to(position, Instant::now());
            place();
        }
    });
    drag.connect_drag_end({
        let grabbed = Rc::clone(&grabbed);
        let pill = pill.downgrade();
        move |_, _, _| {
            grabbed.set(None);
            if let Some(pill) = pill.upgrade() {
                pill.set_cursor_from_name(Some("grab"));
            }
        }
    });
    fixed.add_controller(drag);

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let state = Rc::clone(state);
        move |_, key, _, _| {
            let key = match key {
                gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter | gtk::gdk::Key::ISO_Enter => {
                    MoveKey::Enter
                }
                gtk::gdk::Key::Escape => MoveKey::Escape,
                _ => MoveKey::Other,
            };
            let mut state = state.borrow_mut();
            if state.end.is_some() {
                return gtk::glib::Propagation::Stop;
            }
            let now = Instant::now();
            match state.mode.key(key, now) {
                Some(end) => {
                    state.end = Some((end, now));
                    gtk::glib::Propagation::Stop
                }
                None => gtk::glib::Propagation::Proceed,
            }
        }
    });
    window.add_controller(keys);

    let motion = gtk::EventControllerMotion::new();
    motion.connect_motion({
        let state = Rc::clone(state);
        move |_, _, _| state.borrow_mut().mode.touch(Instant::now())
    });
    window.add_controller(motion);
    window
}

/// The idle pill's resting bars, in the pill's own white: the same thin
/// 2 px bars as the pill, as many as fit between ✗ and ✓.
fn draw_resting(context: &gtk::cairo::Context, width: i32, height: i32) {
    let centre = f64::from(height) / 2.0;
    let bar_height = resting_floor(f64::from(height) - 2.0);
    let pitch = PILL_BAR_WIDTH + PILL_BAR_GAP;
    let fits = ((f64::from(width) + PILL_BAR_GAP) / pitch).floor().max(0.0) as usize;
    let count = PILL_BAR_COUNT.min(fits);
    if count == 0 {
        return;
    }
    let row = PILL_BAR_WIDTH * count as f64 + PILL_BAR_GAP * (count - 1) as f64;
    let left = ((f64::from(width) - row) / 2.0).max(0.0);
    for index in 0..count {
        let x = left + index as f64 * (PILL_BAR_WIDTH + PILL_BAR_GAP);
        context.set_source_rgba(0.957, 0.961, 0.969, edge_falloff_alpha(index, count));
        rounded_rectangle(
            context,
            x,
            centre - bar_height / 2.0,
            PILL_BAR_WIDTH,
            bar_height,
        );
        let _ = context.fill();
    }
}

/// Drive the desktop-notification rung from a plain (non-GTK) poll loop.
/// `org.freedesktop.Notifications` needs no GTK display, so this backend never
/// initializes GTK — the caller reaches it directly for X11/Unknown sessions
/// and for a Wayland session without Layer Shell.
fn run_notification_feedback(selection: FeedbackSelection) -> i32 {
    let _moves = refuse_moves(NO_LAYER_SHELL_MOVE);
    let notifier = Notifier::start(selection);
    let mut controller = PresentationController::default();
    let mut tick = NotificationTickState::default();
    let mut cadence = StatusCadence::default();
    loop {
        let observation = read_status();
        let period = cadence.next(observation.as_ref(), Instant::now());
        notification_tick(&mut controller, &mut tick, &notifier, observation);
        std::thread::sleep(period);
    }
}

/// The GTK-context notification driver, used only when a Layer Shell surface was
/// selected but then failed to realize locally. It shares the same `Notifier`;
/// the glib timeout only hands it the label to show. The status fetch runs on
/// a dedicated worker thread so a slow daemon reply can never stall this GTK
/// main loop — the tick only takes the newest finished round trip
/// nonblockingly, and keeps the current state when none has landed yet.
fn install_notification_feedback(application: &gtk::Application) {
    // A notification backend has no window. Keep its GApplication alive for
    // the source lifetime so the polling timeout can actually run.
    let hold = application.hold();
    let notifier = Notifier::start(FeedbackSelection {
        backend: FeedbackBackend::DesktopNotification,
        degradation: Some(FeedbackDegradation::SurfaceCreationFailure),
    });
    let status_worker = StatusWorker::spawn();
    let controller = Rc::new(RefCell::new(PresentationController::default()));
    let tick = Rc::new(RefCell::new(NotificationTickState::default()));
    let cadence = Rc::new(Cell::new(STATUS_POLL_PERIOD));
    let tick_cadence = Rc::clone(&cadence);
    poll_at_cadence(cadence, move || {
        let _hold = &hold;
        if let Some(observation) = status_worker.take_latest() {
            tick_cadence.set(observation.period);
            notification_tick(
                &mut controller.borrow_mut(),
                &mut tick.borrow_mut(),
                &notifier,
                observation.response,
            );
        }
        gtk::glib::ControlFlow::Continue
    });
}

/// One poll of the daemon status: on a transition into a visible phase, hand the
/// new label to the notifier (which fires a desktop notification, or logs the
/// transition to the journal when the bus is unavailable). `observation` is the
/// round trip this tick renders — pre-fetched off the caller's thread by the
/// status worker, or read inline by the non-GTK loop. NoSpeech is gated
/// through `NoSpeechNotifyLatch` instead of the plain phase-transition check:
/// a retained NoSpeech capsule can span an unreachable blip that recovers
/// before the terminal window expires, which would otherwise look like two
/// separate transitions into NoSpeech and fire a duplicate notification for
/// one episode. The latch fires once per episode and does not re-arm on an
/// `Unreachable` observation.
struct NotificationTickState {
    previous_phase: OverlayPhase,
    previous_label: &'static str,
    no_speech_latch: NoSpeechNotifyLatch,
    limit_latch: LimitWarningLatch,
    trigger_latch: TriggerRepeatLatch,
}

impl Default for NotificationTickState {
    fn default() -> Self {
        Self {
            previous_phase: OverlayView::HIDDEN.phase,
            previous_label: OverlayView::HIDDEN.visible_label,
            no_speech_latch: NoSpeechNotifyLatch::default(),
            limit_latch: LimitWarningLatch::default(),
            trigger_latch: TriggerRepeatLatch::default(),
        }
    }
}

fn notification_tick(
    controller: &mut PresentationController,
    tick: &mut NotificationTickState,
    notifier: &Notifier,
    observation: Option<Response>,
) {
    let now = Instant::now();
    let (view, signal, warning, identity, remaining) = match observation {
        Some(response) => {
            let view = controller.observe(&response, now);
            (
                view,
                ObservedSignal::Reachable(view.phase),
                limit_warning_from_response(&response),
                recording_identity(&response).map(str::to_owned),
                recording_remaining(&response),
            )
        }
        None => (
            controller.observe_unreachable(now),
            ObservedSignal::Unreachable,
            None,
            None,
            None,
        ),
    };
    // Both latches observe every tick: they are state machines, not senders,
    // and skipping one would corrupt the next tick's decision.
    let announced = tick
        .limit_latch
        .observe(signal, identity.as_deref(), warning);
    let limit_body = announced
        .zip(remaining)
        .and_then(|(warning, left)| limit_notification_body(warning, left));
    if announced.is_some() && limit_body.is_none() {
        // Deliberately suppressed (no headroom left to report): the stage is
        // spent on purpose, not lost, so settle it rather than leaving it
        // outstanding.
        tick.limit_latch.commit();
    }
    let fire_no_speech = tick.no_speech_latch.observe(signal);
    let first_identity = tick.trigger_latch.observe(identity.as_deref());
    // This rung sends at most one bubble per tick; the pure chooser decides
    // which. This rung has no capsule to turn amber, so the notification is
    // the whole warning.
    match notification_rung_choice(
        view,
        tick.previous_phase,
        tick.previous_label,
        limit_body.is_some(),
        fire_no_speech,
    ) {
        Some(RungNotification::Limit) => {
            // One attempt, no retry loop: if the queue is busy with a call
            // already in flight, hand the stage back so the NEXT tick re-selects
            // it. Committing a warning the sink refused would be silence for
            // the rest of the Recording.
            if let Some(body) = limit_body {
                if notifier.notify(&body) {
                    tick.limit_latch.commit();
                } else {
                    tick.limit_latch.rollback();
                }
            }
        }
        Some(RungNotification::Label(label))
            if view.phase != OverlayPhase::Recording || identity.is_none() || first_identity =>
        {
            let _ = notifier.notify(label);
        }
        Some(RungNotification::Label(_)) | None => {}
    }
    // Always advances, whichever bubble won: the transition has been observed
    // either way, and a stale previous_phase would re-announce it later.
    tick.previous_phase = view.phase;
    tick.previous_label = view.visible_label;
}

/// The desktop-notification sink. Rung 3 talks to `org.freedesktop.Notifications`
/// directly over the session bus (not through GNotification): the service is
/// present on Cinnamon, GNOME, KDE, and XFCE without a registered desktop entry
/// or D-Bus activation. The zbus connection lives on its own thread with a
/// contained tokio runtime (the overlay's loops are not tokio); requests cross a
/// bounded, coalescing channel. If the bus/service is not reachable within a
/// bounded startup handshake, or a call later fails, the notifier degrades to
/// logging transitions to the journal — never a silent success.
struct Notifier {
    sender: Option<std::sync::mpsc::SyncSender<String>>,
    selection: FeedbackSelection,
}

impl Notifier {
    fn start(selection: FeedbackSelection) -> Self {
        // Depth-1 so a stalled Notify call cannot make requests accumulate: a
        // send while one is pending is dropped (the next transition coalesces).
        let (sender, receiver) = std::sync::mpsc::sync_channel::<String>(1);
        let (ready_sender, ready_receiver) = std::sync::mpsc::channel::<bool>();
        let spawned = std::thread::Builder::new()
            .name("voisu-overlay-notify".to_owned())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    let _ = ready_sender.send(false);
                    return;
                };
                runtime.block_on(async move {
                    let connection = match zbus::Connection::session().await {
                        Ok(connection) => connection,
                        Err(_) => {
                            let _ = ready_sender.send(false);
                            return;
                        }
                    };
                    // Prove the notification SERVICE is reachable, not just the
                    // bus, before reporting success.
                    let reachable = notification_service_reachable(&connection).await;
                    let _ = ready_sender.send(reachable);
                    if !reachable {
                        return;
                    }
                    let mut replaces_id = 0_u32;
                    while let Ok(body) = receiver.recv() {
                        match notify_call(&connection, replaces_id, &body).await {
                            Ok(id) => replaces_id = id,
                            // A call failure after a healthy start: fall back to
                            // the journal for this transition rather than losing it.
                            Err(()) => journal_transition(selection, &body),
                        }
                    }
                });
            })
            .is_ok();
        // Bounded startup handshake: only claim the bus path once the service has
        // answered; otherwise degrade to journal logging.
        let bus_ready = spawned
            && matches!(
                ready_receiver.recv_timeout(Duration::from_secs(2)),
                Ok(true)
            );
        if bus_ready {
            Self {
                sender: Some(sender),
                selection,
            }
        } else {
            Self {
                sender: None,
                selection,
            }
        }
    }

    /// Returns whether the message was ACCEPTED. A phase transition may
    /// coalesce away on a full channel without anyone caring, but a limit
    /// warning is announced once and never again, so its caller has to know
    /// whether it actually got in.
    #[must_use]
    fn notify(&self, label: &str) -> bool {
        match &self.sender {
            // try_send is non-blocking: a full channel means a request is
            // already in flight, so this transition coalesces away.
            Some(sender) => sender.try_send(label.to_owned()).is_ok(),
            None => {
                // The journal rung always lands: it is a write to stderr, not a
                // queue, so there is nothing to refuse.
                journal_transition(self.selection, label);
                true
            }
        }
    }
}

/// Log a state transition to the journal (stderr under systemd) — the honest
/// fallback when the notification bus is unavailable.
fn journal_transition(selection: FeedbackSelection, label: &str) {
    eprintln!(
        "{} degradation=notification-unavailable phase={label}",
        selection.report_line()
    );
}

/// Whether `org.freedesktop.Notifications` answers — a real service probe, not
/// just a bus connection.
async fn notification_service_reachable(connection: &zbus::Connection) -> bool {
    connection
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "GetServerInformation",
            &(),
        )
        .await
        .is_ok()
}

/// Send (or replace) a Voisu desktop notification. Returns the server-assigned
/// id so the next transition replaces this notification in place rather than
/// stacking; `Err(())` signals the caller to fall back to the journal.
async fn notify_call(
    connection: &zbus::Connection,
    replaces_id: u32,
    body: &str,
) -> Result<u32, ()> {
    use std::collections::HashMap;
    use zbus::zvariant::Value;

    let actions: Vec<&str> = Vec::new();
    let hints: HashMap<&str, Value<'_>> = HashMap::new();
    // Notify(app_name, replaces_id, app_icon, summary, body, actions, hints,
    //        expire_timeout) -> u32
    let arguments = (
        "Voisu",
        replaces_id,
        "",
        "Voisu",
        body,
        actions,
        hints,
        3000_i32,
    );
    match connection
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &arguments,
        )
        .await
    {
        // A malformed reply is a failure too: map it to Err so the caller logs
        // the transition to the journal rather than silently counting success.
        Ok(reply) => reply.body().deserialize::<u32>().map_err(|_| ()),
        Err(_) => Err(()),
    }
}

/// The capsule's widget set, grouped so rendering one tick reads as "this
/// surface, this state" rather than a positional list of five widgets.
struct CapsuleSurface<'a> {
    window: &'a gtk::ApplicationWindow,
    label: &'a gtk::Label,
    meter: &'a gtk::DrawingArea,
    glyph: &'a gtk::Label,
    container: &'a gtk::Box,
}

/// What the meter paints for: the phase, and how close its Recording is to the
/// Deadline. The two always change together, so they travel together.
#[derive(Clone, Copy, Debug)]
struct MeterState {
    phase: OverlayPhase,
    warning: Option<LimitWarning>,
}

impl MeterState {
    const HIDDEN: Self = Self {
        phase: OverlayPhase::Hidden,
        warning: None,
    };
}

fn render_surface(
    surface: CapsuleSurface<'_>,
    rendered: &Cell<MeterState>,
    view: OverlayView,
    warning: Option<LimitWarning>,
    remaining: Option<Duration>,
) -> Option<Size> {
    let CapsuleSurface {
        window,
        label,
        meter,
        glyph,
        container: capsule,
    } = surface;
    for class in [
        "recording",
        "processing",
        "success",
        "failure",
        "loading",
        "unavailable",
        "nospeech",
        "copied",
        LIMIT_WARNING_CLASS,
        LIMIT_APPROACHING_CLASS,
    ] {
        capsule.remove_css_class(class);
    }
    let class = match view.phase {
        OverlayPhase::Recording => "recording",
        OverlayPhase::Processing => "processing",
        OverlayPhase::Success => "success",
        OverlayPhase::Failure => "failure",
        OverlayPhase::Loading => "loading",
        OverlayPhase::Unavailable => "unavailable",
        OverlayPhase::NoSpeech => "nospeech",
        OverlayPhase::Copied => "copied",
        OverlayPhase::Hidden => "",
    };
    if !class.is_empty() {
        capsule.add_css_class(class);
    }
    // The warn border rides on top of the phase class, and only while the phase
    // it belongs to is still on screen.
    let warning = (view.phase == OverlayPhase::Recording)
        .then_some(warning)
        .flatten();
    if let Some(warn_class) = limit_warning_class(warning) {
        capsule.add_css_class(warn_class);
    }
    rendered.set(MeterState {
        phase: view.phase,
        warning,
    });
    if view.phase == OverlayPhase::Hidden {
        window.set_visible(false);
        return None;
    }
    let text = pill_text(view, warning, remaining);
    if view.phase == OverlayPhase::Recording && !text.is_empty() {
        capsule.add_css_class(LIMIT_APPROACHING_CLASS);
    }
    label.set_label(&text);
    label.set_visible(!text.is_empty());
    // The accessible description lives on the capsule box, not the label: the
    // label is hidden for every graphics-first phase (Recording/Processing/
    // Success/NoSpeech), and a hidden widget is excluded from assistive
    // presentation. The capsule is visible in every non-Hidden phase, so it
    // is the one widget that can always carry the announcement.
    capsule.update_property(&[gtk::accessible::Property::Description(
        announcement_for_overlay(view),
    )]);
    meter.set_visible(
        text.is_empty()
            && matches!(
                view.phase,
                OverlayPhase::Recording | OverlayPhase::Processing | OverlayPhase::NoSpeech
            ),
    );
    let glyph_text = phase_glyph(view.phase);
    glyph.set_label(glyph_text);
    glyph.set_visible(!glyph_text.is_empty());
    Some(size_pill(capsule, label, glyph))
}

/// Places the pill on the output it shows on, without ever moving the mapped
/// surface in normal use. The surface is one fixed, transparent,
/// click-through [`placement::PILL_BOX`], placed once per map by margins that
/// never depend on the pill's size; a state change only moves the capsule
/// inside it (`frame`), so a wider text pill never shifts the surface and
/// Hyprland, which animates a mapped layer's margin changes, has nothing to
/// slide.
///
/// Which output, before the map: a fresh map waits, unmapped, for the saved
/// position (read afresh) and for the compositor to name its focused output
/// (Hyprland's IPC, or KWin's D-Bus), each within a short budget. The surface
/// is then bound to that output at its margins before it is mapped, so the
/// pill shows at once and in place. With no answer (another compositor, or
/// one that didn't answer in time) a fresh map is unbound and the Overlay
/// only learns its output when the surface enters it, after its first frame.
/// Each such map gets a new `wl_surface` (the window is unrealized first),
/// since hiding and showing the same one brings no new enter. Until the enter
/// the pill is held transparent at [`placement::safe_margins`], and
/// [`RevealHold`] decides what the enter does: show after one more frame if
/// the margins are right, or unmap, bind to that output at its margins and
/// map again, still held. At [`REVEAL_DEADLINE`] it shows anyway, where it
/// is; an enter after that re-places it (a snap, on a compositor that doesn't
/// animate layers). Only the capsule is hidden, so status, levels and the
/// meter's animation run on through the hold.
struct PillPlacement {
    window: gtk::ApplicationWindow,
    /// The fixed box's content, where the capsule is put.
    frame: gtk::Fixed,
    /// The capsule and its holder, moved inside `frame`.
    layers: gtk::Overlay,
    /// The drawn pill: transparent while held.
    capsule: gtk::Widget,
    /// Drawn only while held, so a held frame is still committed.
    holder: gtk::DrawingArea,
    /// The saved position, shared with the status tick, which alone applies
    /// the watch's answers. A fresh map reads it afresh before it is mapped
    /// and pins its read for that map.
    position: Rc<RefCell<SavedPosition>>,
    /// Who names the focused output before a map, if anyone.
    source: Option<FocusSource>,
    /// The lookup for the map being resolved. Dropped (which cancels its I/O)
    /// when that map is superseded or hidden, so at most one is out.
    lookup: RefCell<Option<gtk::glib::JoinHandle<()>>>,
    /// The output this map is placed by: the one it was bound to, or the
    /// one it entered. `None` until known, and from each fresh map.
    on: RefCell<Option<gtk::gdk::Monitor>>,
    /// Whether the window is bound to an output (`set_monitor`).
    bound: Cell<bool>,
    reveal: RefCell<RevealHold>,
    /// The transparent paint the reveal waits for.
    pending: Cell<Option<PaintToken>>,
    /// The position and pill size last placed, to re-place on enter.
    wanted: Cell<Option<(OverlayPosition, Size)>>,
    /// The box margins last applied.
    placed: Cell<Option<(i32, i32)>>,
    /// The capsule's offset inside the box last applied.
    offset: Cell<Option<(i32, i32)>>,
}

/// The longest a fresh map waits on the saved position before it is mapped
/// with the one last read.
const POSITION_READ_DEADLINE: Duration = Duration::from_millis(50);

impl PillPlacement {
    fn install(
        window: &gtk::ApplicationWindow,
        frame: &gtk::Fixed,
        layers: &gtk::Overlay,
        capsule: &gtk::Widget,
        holder: &gtk::DrawingArea,
        position: &Rc<RefCell<SavedPosition>>,
    ) -> Rc<Self> {
        let source = focus::focus_source(
            env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some(),
            env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
        );
        let placement = Rc::new(Self {
            window: window.clone(),
            frame: frame.clone(),
            layers: layers.clone(),
            capsule: capsule.clone(),
            holder: holder.clone(),
            position: Rc::clone(position),
            source,
            lookup: RefCell::new(None),
            on: RefCell::new(None),
            bound: Cell::new(false),
            reveal: RefCell::new(RevealHold::default()),
            pending: Cell::new(None),
            wanted: Cell::new(None),
            placed: Cell::new(None),
            offset: Cell::new(None),
        });
        let watch = {
            let placement = Rc::downgrade(&placement);
            move |surface: &gtk::gdk::Surface| {
                surface.connect_enter_monitor({
                    let placement = placement.clone();
                    move |_, monitor| {
                        if let Some(placement) = placement.upgrade() {
                            placement.entered(monitor);
                        }
                    }
                });
                surface.frame_clock().connect_after_paint({
                    let placement = placement.clone();
                    move |_| {
                        if let Some(placement) = placement.upgrade() {
                            placement.painted();
                        }
                    }
                });
            }
        };
        if let Some(surface) = window.surface() {
            watch(&surface);
        }
        // Every realize brings a new surface (a fresh unbound map unrealizes
        // the window), whose signals are watched afresh.
        window.connect_realize(move |window| {
            if let Some(surface) = window.surface() {
                watch(&surface);
            }
        });
        // Hidden (Idle, or move mode) or about to be remapped: every callback
        // armed for the last map is dead. The Overlay's own unmap for a rebind
        // keeps the pill held for the map that follows.
        window.connect_unmap({
            let placement = Rc::downgrade(&placement);
            move |window| {
                if let Some(placement) = placement.upgrade() {
                    let rebinding = placement.reveal.borrow_mut().unmap();
                    placement.pending.set(None);
                    // Unmapped while still meant to be up: gtk4-layer-shell
                    // remapping it itself, as when its bound output goes.
                    let remapped = !rebinding && window.is_visible();
                    trace(format_args!(
                        "unmap rebinding={rebinding} remapped={remapped}"
                    ));
                    if remapped {
                        placement.replaced_by_compositor();
                    } else if !rebinding {
                        placement.show();
                    }
                }
            }
        });
        placement
    }

    /// Called on each tick while a pill should be up and the window is not
    /// mapped. The first call for a pill asks, off the GTK thread or
    /// asynchronously, for the saved position and the focused output; the
    /// window is mapped once both are in or out of time (see
    /// [`Self::resolved`]). Later calls for the same pill only update the
    /// pill to place; a `fresh` pill (a new Recording) asks again, dropping
    /// the earlier lookup, so it never maps on an output looked up for the
    /// last pill.
    fn request_map(self: &Rc<Self>, pill: Size, fresh: bool) {
        self.wanted
            .set(Some((self.position.borrow().current(), pill)));
        let Some(token) = self.reveal.borrow_mut().request_resolve(fresh) else {
            return;
        };
        self.pending.set(None);
        let asked_at = self.position.borrow().version();
        // Started now, so it runs alongside the output lookup.
        let saved = gtk::gio::spawn_blocking(voisu_app::config::overlay_position);
        let saved = async move {
            gtk::glib::future_with_timeout(POSITION_READ_DEADLINE, saved)
                .await
                .ok()
                .and_then(Result::ok)
        };
        let answer = focused_output(self.source, self.session_bus());
        let placement = Rc::downgrade(self);
        let lookup = gtk::glib::MainContext::default().spawn_local(async move {
            // Each within its own budget, waited on together.
            let (answer, saved) = futures_util::future::join(answer, saved).await;
            if let Some(placement) = placement.upgrade() {
                placement.resolved(token, saved.map(|read| (read, asked_at)), answer.as_deref());
            }
        });
        if let Some(earlier) = self.lookup.replace(Some(lookup)) {
            earlier.abort();
        }
    }

    /// The application's own session bus connection, the KWin lookup's. It
    /// is never opened here: on the GTK thread that could block on finding
    /// the bus. GTK's registration made it, and a closed one ends the
    /// process (GIO's exit-on-close), so there is nothing to reopen.
    fn session_bus(&self) -> Option<gtk::gio::DBusConnection> {
        if self.source != Some(FocusSource::KWin) {
            return None;
        }
        self.window
            .application()
            .and_then(|application| application.dbus_connection())
            .filter(|bus| !bus.is_closed())
    }

    /// The answers for the map asked for by `token` are in: binds the window
    /// to the named output at its margins and shows it; or, with no such
    /// answer, maps it unbound on a new surface, held at safe margins, with
    /// the deadline armed. An answer for a map since hidden or superseded is
    /// dropped.
    fn resolved(
        self: &Rc<Self>,
        token: ResolveToken,
        saved: Option<(OverlayPosition, u64)>,
        answer: Option<&str>,
    ) {
        if !self.reveal.borrow().resolved(token) {
            trace(format_args!("resolve dropped answer={answer:?}"));
            return;
        }
        // This map's own read, unless the watch has applied a newer one.
        if let Some((read, asked_at)) = saved {
            self.position.borrow_mut().pin(read, asked_at);
        }
        if let Some((_, pill)) = self.wanted.get() {
            self.wanted
                .set(Some((self.position.borrow().current(), pill)));
        }
        let monitor = answer.and_then(|name| self.monitor_named(name));
        if let (Some(source), Some(monitor)) = (self.source, monitor) {
            self.bind(&monitor);
            self.reveal.borrow_mut().show_bound();
            self.show();
            self.replace();
            trace(format_args!(
                "resolved output via {} {}={} margins={:?}",
                source.name(),
                match source {
                    FocusSource::Hyprland => "ipc",
                    FocusSource::KWin => "dbus",
                },
                monitor.connector().unwrap_or_default(),
                self.placed.get()
            ));
            self.window.set_visible(true);
            return;
        }
        trace(format_args!(
            "resolved output via fallback source={} answer={}",
            self.source.map_or("none", FocusSource::name),
            answer.unwrap_or("none")
        ));
        self.unbind();
        self.on.replace(None);
        // A new wl_surface, so the compositor sends this map its enter.
        if self.window.is_realized() {
            WidgetExt::unrealize(&self.window);
        }
        let token = self.reveal.borrow_mut().begin_map();
        self.hold();
        self.replace();
        trace(format_args!("map probe margins={:?}", self.placed.get()));
        self.arm_deadline(token);
        self.window.set_visible(true);
    }

    /// The pill is off screen (or move mode stands in for it): drops a map
    /// still waiting on its answers, and the binding, so the compositor
    /// picks the next map's output. Called only while the window is
    /// unmapped.
    fn hidden(&self) {
        self.reveal.borrow_mut().cancel_resolve();
        if let Some(lookup) = self.lookup.take() {
            lookup.abort();
        }
        self.unbind();
    }

    /// gtk4-layer-shell unmapped a pill still meant to be up and maps it
    /// again itself (its bound output went away). That map is unbound and
    /// outside the reveal, so it is held transparent and, once it is up,
    /// replaced by a fresh map of the Overlay's own.
    fn replaced_by_compositor(self: &Rc<Self>) {
        self.hold();
        let placement = Rc::downgrade(self);
        gtk::glib::idle_add_local_once(move || {
            let Some(placement) = placement.upgrade() else {
                return;
            };
            let window = &placement.window;
            // A hide, or a map of the Overlay's own, came first.
            if !window.is_visible() || !placement.reveal.borrow().unmapped() {
                return;
            }
            window.set_visible(false);
            if let Some((_, pill)) = placement.wanted.get() {
                placement.request_map(pill, true);
            }
        });
    }

    /// The connected output with this connector name.
    fn monitor_named(&self, name: &str) -> Option<gtk::gdk::Monitor> {
        let monitors = gtk::prelude::RootExt::display(&self.window).monitors();
        let monitors: Vec<gtk::gdk::Monitor> = (0..monitors.n_items())
            .filter_map(|index| monitors.item(index)?.downcast::<gtk::gdk::Monitor>().ok())
            .collect();
        let connectors: Vec<_> = monitors
            .iter()
            .map(|monitor| (monitor.connector(), monitor_size(monitor)))
            .collect();
        let outputs: Vec<_> = connectors
            .iter()
            .map(|(connector, size)| (connector.as_deref(), *size))
            .collect();
        focus::output_named(name, &outputs).map(|index| monitors[index].clone())
    }

    /// Binds the window to `monitor`, which then places it. Called only
    /// while the window is unmapped: Layer Shell remaps a mapped window whose
    /// output changes.
    fn bind(&self, monitor: &gtk::gdk::Monitor) {
        self.window.set_monitor(Some(monitor));
        self.bound.set(true);
        self.on.replace(Some(monitor.clone()));
    }

    /// Drops the binding, so the compositor picks the next map's output.
    /// Called only while the window is unmapped.
    fn unbind(&self) {
        if self.bound.replace(false) {
            self.window.set_monitor(None);
            trace(format_args!("unbind"));
        }
    }

    /// The capsule goes transparent and click-through from the next map's
    /// first frame.
    fn hold(&self) {
        self.capsule.set_opacity(0.0);
        self.holder.set_visible(true);
        if let Some(surface) = self.window.surface() {
            // GDK skips a region equal to the one it has, so clear it first
            // to send it again.
            surface.set_input_region(None);
            surface.set_input_region(Some(&gtk::cairo::Region::create()));
        }
    }

    fn arm_deadline(self: &Rc<Self>, token: MapToken) {
        let placement = Rc::downgrade(self);
        gtk::glib::timeout_add_local_once(REVEAL_DEADLINE, move || {
            if let Some(placement) = placement.upgrade()
                && placement.reveal.borrow_mut().deadline(token)
            {
                placement.pending.set(None);
                // Where it is: moving it now would slide it on Hyprland.
                trace(format_args!(
                    "reveal by=deadline bound={} margins={:?}",
                    placement.reveal.borrow().bound(),
                    placement.placed.get()
                ));
                placement.show();
            }
        });
    }

    /// Puts a pill of `pill` size at the saved position. Called on every
    /// visible tick; a new pill size only moves the capsule inside the box,
    /// and the surface is only touched when the box's margins change (a new
    /// position or output geometry).
    fn place(&self, pill: Size) {
        self.wanted
            .set(Some((self.position.borrow().current(), pill)));
        self.replace();
    }

    fn entered(self: &Rc<Self>, monitor: &gtk::gdk::Monitor) {
        let there = self.layout(Some(monitor)).map(|(margins, _)| margins);
        let moves = there.is_some() && there != self.placed.get();
        let action = self.reveal.borrow_mut().output_known(moves);
        trace(format_args!(
            "enter output={} size={:?} margins={there:?} action={action:?}",
            monitor.connector().unwrap_or_default(),
            monitor_size(monitor)
        ));
        match action {
            // A transparent frame at these margins, even though they are
            // unchanged, before the pill is shown.
            // A deadline of its own too: the map's may have fired already,
            // ignored while a remap was queued.
            Entered::Paint(paint, map) => {
                self.on.replace(Some(monitor.clone()));
                self.replace();
                self.arm(paint);
                self.arm_deadline(map);
            }
            // Not from inside the enter signal: the remap unmaps the surface
            // that is sending it. The output is kept now, so nothing that
            // runs first loses it.
            Entered::Remap(token, map) => {
                self.on.replace(Some(monitor.clone()));
                self.arm_deadline(map);
                let placement = Rc::downgrade(self);
                let monitor = monitor.clone();
                gtk::glib::idle_add_local_once(move || {
                    if let Some(placement) = placement.upgrade() {
                        placement.remap(token, &monitor);
                    }
                });
            }
            // Shown unbound before its output was known: placed by it now.
            Entered::Place => {
                self.on.replace(Some(monitor.clone()));
                self.replace();
            }
            Entered::Ignore => {}
        }
    }

    /// Maps the probe again, bound to `monitor` at its margins and still
    /// held, so the pill is never moved while mapped.
    fn remap(self: &Rc<Self>, token: RemapToken, monitor: &gtk::gdk::Monitor) {
        if !self.reveal.borrow_mut().rebind(token) {
            return;
        }
        // Unplugged since its enter: never bind a gone output (KWin would
        // close the surface). Resolve afresh instead, still held.
        if monitor_size(monitor).is_none() {
            trace(format_args!(
                "remap output={} gone",
                monitor.connector().unwrap_or_default()
            ));
            self.window.set_visible(false);
            self.on.replace(None);
            if let Some((_, pill)) = self.wanted.get() {
                self.request_map(pill, true);
            }
            return;
        }
        let layout = self.layout(Some(monitor));
        self.window.set_visible(false);
        self.bind(monitor);
        if let Some((margins, offset)) = layout {
            self.apply(margins, offset);
        }
        let Some((map, paint)) = self.reveal.borrow_mut().remapped() else {
            // Unreachable: only a rebind's own unmap ran in between. Never
            // leave a live pill unmapped, though.
            self.show();
            self.window.set_visible(true);
            return;
        };
        self.hold();
        self.arm(paint);
        trace(format_args!(
            "map bound output={} margins={:?}",
            monitor.connector().unwrap_or_default(),
            self.placed.get()
        ));
        self.window.set_visible(true);
        self.arm_deadline(map);
    }

    /// After each frame: shows a held pill once the frame it waited for is
    /// painted, so the next frame draws it where that one placed it.
    fn painted(&self) {
        let Some(paint) = self.pending.get() else {
            return;
        };
        if self.reveal.borrow_mut().painted(paint) {
            self.pending.set(None);
            trace(format_args!(
                "reveal by=paint bound={} margins={:?}",
                self.reveal.borrow().bound(),
                self.placed.get()
            ));
            self.show();
        }
    }

    fn arm(&self, paint: PaintToken) {
        self.pending.set(Some(paint));
        self.holder.queue_draw();
    }

    /// At once, under either motion setting.
    fn show(&self) {
        self.capsule.set_opacity(1.0);
        self.holder.set_visible(false);
    }

    /// The box margins and capsule offset for the wanted pill on `on`, or on
    /// no known output.
    fn layout(&self, on: Option<&gtk::gdk::Monitor>) -> Option<((i32, i32), (i32, i32))> {
        let (position, pill) = self.wanted.get()?;
        let monitors = gtk::prelude::RootExt::display(&self.window).monitors();
        let connected: Vec<Size> = (0..monitors.n_items())
            .filter_map(|index| monitors.item(index)?.downcast::<gtk::gdk::Monitor>().ok())
            .filter_map(|monitor| monitor_size(&monitor))
            .collect();
        Some(placement::box_placement(
            position,
            pill,
            on.and_then(monitor_size),
            &connected,
        ))
    }

    fn replace(&self) {
        if self.reveal.borrow().margins_frozen() {
            return;
        }
        let on = self.on.borrow().clone();
        let Some((margins, offset)) = self.layout(on.as_ref()) else {
            return;
        };
        let moved = self.placed.get() != Some(margins);
        self.apply(margins, offset);
        // A held pill waits for a frame at the new spot instead.
        if moved && let Some(paint) = self.reveal.borrow_mut().moved() {
            self.arm(paint);
        }
    }

    /// Applies what changed: the box's margins on the surface, the capsule's
    /// offset inside it.
    fn apply(&self, margins: (i32, i32), offset: (i32, i32)) {
        if self.placed.replace(Some(margins)) != Some(margins) {
            self.window.set_margin(Edge::Left, margins.0);
            self.window.set_margin(Edge::Top, margins.1);
            trace(format_args!("margins {margins:?}"));
        }
        if self.offset.replace(Some(offset)) != Some(offset) {
            self.frame
                .move_(&self.layers, f64::from(offset.0), f64::from(offset.1));
            trace(format_args!("offset {offset:?}"));
        }
    }
}

/// Asks `source` for its focused output's connector name, within its budget.
/// Nothing here blocks or holds a worker thread: dropping the future (on
/// timeout, or when its map is superseded) cancels the I/O.
async fn focused_output(
    source: Option<FocusSource>,
    bus: Option<gtk::gio::DBusConnection>,
) -> Option<String> {
    match source? {
        FocusSource::Hyprland => gtk::glib::future_with_timeout(
            voisu_app::overlay::hyprland::IPC_DEADLINE,
            hyprland_focused_output(),
        )
        .await
        .ok()
        .flatten(),
        FocusSource::KWin => gtk::glib::future_with_timeout(focus::KWIN_DEADLINE, async {
            let reply = bus?
                .call_future(
                    Some(focus::KWIN_BUS),
                    focus::KWIN_PATH,
                    focus::KWIN_INTERFACE,
                    focus::KWIN_ACTIVE_OUTPUT,
                    None,
                    Some(gtk::glib::VariantTy::new("(s)").ok()?),
                    gtk::gio::DBusCallFlags::NO_AUTO_START,
                    i32::try_from(focus::KWIN_DEADLINE.as_millis()).unwrap_or(i32::MAX),
                )
                .await
                .ok()?;
            reply.get::<(String,)>().map(|(name,)| name)
        })
        .await
        .ok()
        .flatten(),
    }
}

/// Asks Hyprland's request socket `j/monitors` on the GTK main context, with
/// a nonblocking connect (a full backlog fails at once rather than waiting).
async fn hyprland_focused_output() -> Option<String> {
    use voisu_app::overlay::hyprland;
    let path = hyprland::socket_path()?;
    let client = gtk::gio::SocketClient::new();
    // A Unix socket needs no proxy lookup, which would use a thread.
    client.set_enable_proxy(false);
    let connection = client
        .connect_future(&gtk::gio::UnixSocketAddress::new(&path))
        .await
        .ok()?;
    let (_, _, partial) = connection
        .output_stream()
        .write_all_future(b"j/monitors", gtk::glib::Priority::DEFAULT)
        .await
        .ok()?;
    if partial.is_some() {
        return None;
    }
    let input = connection.input_stream();
    let mut reply = Vec::new();
    loop {
        let chunk = input
            .read_bytes_future(64 * 1024, gtk::glib::Priority::DEFAULT)
            .await
            .ok()?;
        if chunk.is_empty() {
            break;
        }
        if reply.len() + chunk.len() > hyprland::MAX_REPLY_BYTES {
            return None;
        }
        reply.extend_from_slice(&chunk);
    }
    hyprland::focused_monitor(&reply)
}

/// An output's logical size, while it is still connected.
fn monitor_size(monitor: &gtk::gdk::Monitor) -> Option<Size> {
    let geometry = monitor.geometry();
    (monitor.is_valid() && geometry.width() > 0 && geometry.height() > 0)
        .then_some((geometry.width(), geometry.height()))
}

/// With `VOISU_OVERLAY_TRACE=1`, logs one placement event to stderr (the
/// journal, under the user unit) with a monotonic timestamp in microseconds.
/// A dev aid for first-show placement; off by default.
fn trace(event: std::fmt::Arguments<'_>) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| env::var_os("VOISU_OVERLAY_TRACE").is_some_and(|value| value == "1")) {
        eprintln!("overlay_trace t_us={} {event}", gtk::glib::monotonic_time());
    }
}

/// Watches the config file, so a position set by the CLI or the TUI moves the
/// pill without waiting for the next Recording. The returned monitor must be
/// kept alive.
fn watch_config(reread: &Rc<Cell<bool>>) -> Option<gtk::gio::FileMonitor> {
    let file = gtk::gio::File::for_path(voisu_app::config::config_path());
    let monitor = file
        .monitor_file(
            gtk::gio::FileMonitorFlags::WATCH_MOVES,
            None::<&gtk::gio::Cancellable>,
        )
        .map_err(|error| eprintln!("overlay_position config_watch=unavailable error={error}"))
        .ok()?;
    let reread = Rc::clone(reread);
    monitor.connect_changed(move |_, _, _, _| reread.set(true));
    Some(monitor)
}

/// Sizes the pill for what it shows: 120x40 for bars and the check mark, and
/// for text widened to fit, up to `PILL_MAX_WIDTH`, wrapping to two lines
/// (one, if two would not fit the surface's fixed box). The label's own
/// width request is the text width, so the capsule is exactly the pill. The
/// surface around it keeps its fixed size.
fn size_pill(capsule: &gtk::Box, label: &gtk::Label, glyph: &gtk::Label) -> Size {
    if !label.is_visible() {
        // Back to the bare pill, so a wide text state never leaves it wider
        // than the bars.
        label.set_size_request(-1, -1);
        capsule.set_size_request(PILL_WIDTH, PILL_HEIGHT);
        return (PILL_WIDTH, PILL_HEIGHT);
    }
    // Measure the text on one line to know how wide it wants to be.
    label.set_wrap(false);
    label.set_size_request(-1, -1);
    label.set_max_width_chars(-1);
    let natural = label.measure(gtk::Orientation::Horizontal, -1).1;
    let glyph_width = if glyph.is_visible() {
        glyph.measure(gtk::Orientation::Horizontal, -1).1
    } else {
        0
    };
    let width = text_pill_width(natural, glyph_width);
    let text_width = text_pill_text_width(width, glyph_width);
    // Wrapped, ellipsized at the second line, with the width pinned: the
    // label's natural width then is the request, not its unwrapped length.
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_max_width_chars(1);
    label.set_width_chars(1);
    // As many lines as fit the fixed surface box: a large text scale gets
    // fewer, so the pill never grows the surface (which would move it).
    let mut lines = PILL_MAX_LINES;
    let height = loop {
        label.set_lines(lines);
        let height = label
            .measure(gtk::Orientation::Vertical, text_width)
            .1
            .max(0);
        if lines <= 1 || height + TEXT_PILL_PAD_Y <= PILL_BOX.1 {
            break height;
        }
        lines -= 1;
    };
    label.set_size_request(text_width, height);
    // Never shorter than the bar pill: one line of text sits centred in it.
    capsule.set_size_request(width, PILL_HEIGHT);
    // A text state's CSS padding (4 px) and border (1 px) above and below.
    (width, (height + TEXT_PILL_PAD_Y).max(PILL_HEIGHT))
}

/// Vertical padding plus border around a text pill's label, both sides.
const TEXT_PILL_PAD_Y: i32 = 2 * (4 + 1);

/// Cadence of the Level poll on its dedicated worker thread. The meter itself
/// repaints on the frame clock, independent of this.
const LEVEL_POLL_PERIOD: Duration = Duration::from_millis(20);
/// One absolute deadline for a whole Level round trip — connect, write, and
/// read together. A skipped frame is invisible; a stalled poll must never be.
const LEVEL_POLL_DEADLINE: Duration = Duration::from_millis(10);
/// A Level response is at most 8 frames of ~120 bytes; anything past this
/// bound is a malformed peer and the poll fails closed.
const MAX_LEVEL_RESPONSE_BYTES: usize = 64 * 1024;

/// The dedicated Level-poll worker. ALL Level IPC runs on this thread; the
/// GTK main thread only ever takes the latest target level nonblockingly, so
/// a stalled socket backlog or trickling peer can never freeze drawing, the
/// 200 ms status poll, or timer disarming. The worker owns the stateless
/// cursor and turns each poll into one target: the loudest new frame (a
/// coalesced peak survives), or silence after a failed poll. The hand-off slot
/// holds at most one value; the easing itself runs on the frame clock.
struct LevelWorker {
    stop: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<f64>>>,
}

impl LevelWorker {
    fn spawn() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let latest = Arc::new(Mutex::new(None));
        let thread_stop = Arc::clone(&stop);
        let thread_latest = Arc::clone(&latest);
        thread::spawn(move || {
            let mut cursor = 0_u64;
            while !thread_stop.load(Ordering::Relaxed) {
                let poll = read_levels(cursor, Instant::now() + LEVEL_POLL_DEADLINE);
                if let Some(last) = poll.as_ref().and_then(|frames| frames.last()) {
                    cursor = last.seq;
                }
                // Isolation rule: a failed Level poll only decays the bars.
                // Daemon liveness belongs to the status poll alone.
                if let Some(target) = poll_target(poll.as_deref()) {
                    *thread_latest.lock().unwrap() = Some(target);
                }
                thread::sleep(LEVEL_POLL_PERIOD);
            }
        });
        Self { stop, latest }
    }

    /// Nonblocking: the newest published target, if any arrived since the
    /// last take. `try_lock` keeps the GTK thread from ever waiting on the
    /// worker.
    fn take_latest(&self) -> Option<f64> {
        self.latest.try_lock().ok().and_then(|mut slot| slot.take())
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for LevelWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The meter's frame-clock animation. While installed, GTK calls it once per
/// display frame: it takes the newest level target, advances the waveform by
/// the real frame interval, and repaints. Removing it leaves the overlay with
/// no per-frame work at all.
#[derive(Default)]
struct MeterAnimation {
    tick: RefCell<Option<gtk::TickCallbackId>>,
}

impl MeterAnimation {
    fn start(
        &self,
        meter: &gtk::DrawingArea,
        waveform: &Rc<RefCell<Waveform>>,
        level_worker: &Rc<RefCell<Option<LevelWorker>>>,
    ) {
        let mut tick = self.tick.borrow_mut();
        if tick.is_some() {
            return;
        }
        let waveform = Rc::clone(waveform);
        let level_worker = Rc::clone(level_worker);
        // Frame time of the previous tick, in the clock's microseconds. The
        // first tick after a start advances nothing, so a re-armed meter
        // never fast-forwards over the time it was stopped.
        let previous_frame = Cell::new(None::<i64>);
        *tick = Some(meter.add_tick_callback(move |meter, clock| {
            let now = clock.frame_time();
            let frame_secs = previous_frame
                .replace(Some(now))
                .map_or(0.0, |previous| (now - previous) as f64 / 1_000_000.0);
            let mut waveform = waveform.borrow_mut();
            if let Some(target) = level_worker
                .borrow()
                .as_ref()
                .and_then(LevelWorker::take_latest)
            {
                waveform.set_target(target);
            }
            waveform.advance(frame_secs);
            meter.queue_draw();
            gtk::glib::ControlFlow::Continue
        }));
    }

    fn stop(&self) {
        if let Some(tick) = self.tick.borrow_mut().take() {
            tick.remove();
        }
    }
}

fn draw_meter(
    context: &gtk::cairo::Context,
    width: i32,
    height: i32,
    waveform: &Waveform,
    state: MeterState,
    sweep_started: Instant,
    reduced_motion: bool,
) {
    let MeterState { phase, warning } = state;
    let centre = f64::from(height) / 2.0;
    // content_height 28 minus a 2px inset -> 26px drawable (floor 2.6, max swing 23.4).
    let drawable = f64::from(height) - 2.0;
    let gap = PILL_BAR_GAP;
    let count = PILL_BAR_COUNT;
    // Fixed thin bars, the row centred in the meter.
    let bar_width = PILL_BAR_WIDTH;
    let row = bar_width * count as f64 + gap * (count - 1) as f64;
    let left = ((f64::from(width) - row) / 2.0).max(0.0);
    // Corner-fit proof (no explicit clip needed): the 104x28 meter sits inside
    // the 120x40 pill (radius 20) at 8px horizontal / 6px vertical (padding plus
    // border), centred on the window's mid-line (y=20). The tightest point is the
    // first/last bar's outer edge at window x>=8, <=12px from the corner arc's
    // centre; there the pill's half-height is sqrt(20^2 - 12^2) = 16px versus
    // a 26px max bar (13px each side). 13 < 16, so even a full-height peak bar
    // stays inside the rounded corner.
    let elapsed = sweep_started.elapsed().as_secs_f64();
    for index in 0..count {
        let (bar_height, alpha, colour) = match phase {
            OverlayPhase::Recording => (
                recording_bar_height(waveform.bar_level(index, count), drawable),
                edge_falloff_alpha(index, count),
                // Amber from the moment the limit is approaching; the colour is
                // decided purely in `overlay.rs` so it stays testable.
                recording_bar_rgb(warning),
            ),
            OverlayPhase::Processing => (
                resting_floor(drawable),
                edge_falloff_alpha(index, count)
                    * sweep_brightness(index, count, elapsed, reduced_motion),
                (0.949, 0.949, 0.949),
            ),
            OverlayPhase::NoSpeech => (
                resting_floor(drawable),
                edge_falloff_alpha(index, count),
                (1.0, 0.706, 0.329), // #FFB454
            ),
            // Meter is hidden in every other phase; draw nothing defensively.
            _ => return,
        };
        let x = left + index as f64 * (bar_width + gap);
        context.set_source_rgba(colour.0, colour.1, colour.2, alpha);
        rounded_rectangle(context, x, centre - bar_height / 2.0, bar_width, bar_height);
        let _ = context.fill();
    }
}

fn rounded_rectangle(context: &gtk::cairo::Context, x: f64, y: f64, width: f64, height: f64) {
    let radius = (width / 2.0).min(height / 2.0);
    context.new_sub_path();
    context.arc(
        x + width - radius,
        y + radius,
        radius,
        -std::f64::consts::FRAC_PI_2,
        0.0,
    );
    context.arc(
        x + width - radius,
        y + height - radius,
        radius,
        0.0,
        std::f64::consts::FRAC_PI_2,
    );
    context.arc(
        x + radius,
        y + height - radius,
        radius,
        std::f64::consts::FRAC_PI_2,
        std::f64::consts::PI,
    );
    context.arc(
        x + radius,
        y + radius,
        radius,
        std::f64::consts::PI,
        std::f64::consts::PI * 1.5,
    );
    context.close_path();
}

/// One poll of the daemon status: the bounded round trip (total deadline plus
/// reply byte cap, shared with the status worker) against the observer socket.
/// Synchronous callers — the journal loop and this file's non-GTK notification
/// loop — run on their own threads; the GTK status tick consumes the worker's
/// published observations instead.
fn read_status() -> Option<Response> {
    fetch_status(Instant::now() + STATUS_ROUND_TRIP_DEADLINE)
}

/// One Level round trip bounded by a single absolute deadline across
/// connect, write, and read. The socket is nonblocking from creation and
/// every readiness wait goes through poll(2) with the REMAINING time — a
/// per-syscall timeout only bounds one syscall, so a trickling peer could
/// otherwise stretch the round trip far past its budget. Runs only on the
/// worker thread.
fn read_levels(after_seq: u64, deadline: Instant) -> Option<Vec<voisu_core::LevelFrame>> {
    let path = socket_path().ok()?;
    let mut stream = connect_within(&path, deadline)?;
    let mut request = serde_json::to_vec(&Request::new(Command::Level { after_seq })).ok()?;
    request.push(b'\n');
    write_within(&mut stream, &request, deadline)?;
    let response = read_until_eof_within(&mut stream, deadline, MAX_LEVEL_RESPONSE_BYTES)?;
    serde_json::from_slice::<Response>(&response)
        .ok()?
        .level_frames
}
