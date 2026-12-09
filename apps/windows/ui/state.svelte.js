// What every screen of the settings window reads: the backend's state, the
// last Transcript and the current Recording phase. Only the backend writes
// settings; this mirrors them.
import { invoke } from '@tauri-apps/api/core';
import NOTES from './whats-new.json';
import { unseen, itemsFor } from './whats-new.js';

export const ui = $state({
  app: {
    groqSaved: false,
    deepgramSaved: false,
    narilabsSaved: false,
    // 'accurate' (Groq + Deepgram) | 'instant' (Nari Labs).
    cloudModel: 'accurate',
    // [{ id, label, subtitle }] and the key prompt, shared with Linux.
    cloudModels: [],
    instantKeyPrompt: '',
    // { reason: 'rejected' | 'no_credits' | 'unreachable', message } while
    // Instant runs and its last Recording failed at Nari Labs.
    instantFailure: null,
    instantFailureMessages: [],
    autostart: false,
    version: '',
    autoPaste: true,
    // { x, y }: the pill centre as fractions of the work area; null is the
    // default spot, bottom centre.
    overlayPosition: null,
    // Settings' "Move overlay" is under way.
    overlayMoving: false,
    // The latest move's id, on or ended; 0 before the first.
    lastOverlayMove: 0,
    boostWords: [],
    tone: 'formal',
    // Microphone (Windows): 'while_running' | 'for_five_minutes' | 'off'.
    keepMicReady: 'while_running',
    // Blank until get_state names this platform's Trigger Key; the presets
    // come from the backend too, the default first.
    trigger: { key: '', label: '', warnings: [], isDefault: true },
    triggerPresets: [],
    hookOk: true,
    // 'windows' | 'mac'
    platform: 'windows',
    // macOS only: { microphone: 'granted' | 'notAsked' | 'denied',
    // accessibility, inputMonitoring }; null on Windows.
    permissions: null,
    updateVersion: null,
    // The pending update's notes, the items of whats-new.json, when its
    // manifest carried them; null otherwise.
    updateNotes: null,
    // The version whose What's new was last shown; null before any was.
    seenVersion: null,
    // The Star prompt switch, and whether its banner is due.
    starPrompt: true,
    showStar: false,
    // The dictation under way when the window loaded: { state, elapsedMs }.
    phase: null,
    // 'cloud' | 'local'; always 'cloud' on macOS.
    mode: 'cloud',
    // Windows only: { available, detecting, device, onGpu, model, autoTier,
    // activeTier, tiers: [{ id, name, modelName, installed, bytes, note }],
    // engine, engineTier, engineDevice, installed, downloading, downloaded, total, error,
    // cloudUntilDownloaded }; null on macOS, which offers no Local mode.
    local: null,
  },
  // False until the first get_state, so nothing renders on guessed state.
  loaded: false,
  error: '',
  // Held in the backend's memory only; never written to disk.
  transcript: null,
  // idle | recording | handsFree | processing | error (the overlay's
  // `starting` leaves it as it was)
  phase: 'idle',
  phaseMessage: '',
  // Date.now() when the current Recording started; the hero ticks from it.
  recordingSince: 0,
  // One boost word per line; saved only on "Save words". Kept here so it
  // survives switching pages.
  wordsDraft: '',
  // The sidebar page: home | dictation | words | keys | general | whats-new
  page: 'home',
  // What's new's "Try Instant" was pressed: Dictation opens the Instant key
  // field once, then clears this.
  instantPrompt: false,
  // Setup was left for Local mode (Windows), which needs no keys. Until
  // Local is chosen, this launch shows the pages anyway.
  skipSetup: false,
  // "Restart to update" sits on the banner and on What's new; both share
  // one run and its error.
  updating: false,
  updateError: '',
  // Dictation's Microphone choice: a save in flight, the choice made during
  // it (sent next), and the last failure. Kept here so leaving the page
  // mid-save keeps them.
  micSaving: false,
  micPending: null,
  micError: '',
});

// Saves one Microphone choice at a time, the latest winning: a choice made
// while a save is in flight is sent when that save ends.
export async function chooseMicReady(mode) {
  if (ui.micSaving) {
    ui.micPending = mode;
    return;
  }
  ui.micSaving = true;
  ui.micError = '';
  let next = mode;
  try {
    while (next != null) {
      ui.micPending = null;
      if (next !== ui.app.keepMicReady) {
        try {
          const choice = await invoke('set_keep_mic_ready', { mode: next });
          ui.app.keepMicReady = choice.mode;
          // Applied for this run, but the settings file kept the old choice.
          ui.micError = choice.saved
            ? ''
            : "Changed for now, but Voisu couldn't save it, so it may change back after a restart.";
        } catch (e) {
          ui.micError = 'Could not change the Microphone setting.';
        }
      }
      next = ui.micPending;
    }
  } finally {
    ui.micSaving = false;
  }
}

export async function installUpdate() {
  if (ui.updating) return;
  ui.updating = true;
  ui.updateError = '';
  try {
    // Ends this process when the installer starts.
    await invoke('install_update');
  } catch (e) {
    ui.updateError = typeof e === 'string' ? e : 'Could not start the update.';
  } finally {
    ui.updating = false;
  }
}

// The pending update's notes for this platform, or [] when it has none.
export const pendingNotes = () => itemsFor(ui.app.updateNotes, ui.app.platform);

// The keys the chosen Cloud model dictates with are all saved.
export const keysReady = () =>
  ui.app.cloudModel === 'instant' ? ui.app.narilabsSaved : ui.app.groqSaved && ui.app.deepgramSaved;

// "Try Instant" shows only where switching would change what dictation uses.
export const offerInstant = () => ui.app.cloudModel !== 'instant' && ui.app.mode !== 'local';

// What's new's "Try Instant": Dictation with the Instant key field open.
export function tryInstant() {
  ui.instantPrompt = true;
  ui.page = 'dictation';
}

// Local mode dictates without the Cloud keys, so it skips Setup too.
export const dictationReady = () => keysReady() || ui.app.mode === 'local';

export const isMac = () => ui.app.platform === 'mac';

// The releases since the last What's new the user saw, up to this version.
// Empty during Setup: a fresh install never sees notes for itself.
export const unseenReleases = () =>
  keysReady() && ui.app.version && ui.app.seenVersion !== ui.app.version
    ? unseen(NOTES, ui.app.seenVersion, ui.app.version, ui.app.platform)
    : [];

// Records this version's What's new as seen; the backend's state-changed
// event then rereads seenVersion, which clears the sidebar dot.
export async function markVersionSeen() {
  try {
    await invoke('mark_version_seen');
  } catch (e) {
    // Not worth an error line: the notes simply show again next launch.
    console.warn('mark_version_seen failed', e);
  }
}

export const keyStoreHint = () =>
  isMac() ? 'Keys stay on this Mac, in the macOS Keychain.' : 'Keys stay on this PC, in Windows Credential Manager.';

// The macOS permissions still to grant, in the order they matter. A mic not
// yet asked is left out: the first Recording asks for it.
export function missingPermissions() {
  const p = ui.app.permissions;
  if (!p) return [];
  return [
    !p.inputMonitoring && {
      pane: 'inputMonitoring',
      name: 'Input Monitoring',
      why: 'So Voisu hears the Trigger Key.',
    },
    !p.accessibility && {
      pane: 'accessibility',
      name: 'Accessibility',
      why: 'So Voisu can paste. Without it the Transcript is only copied.',
    },
    p.microphone === 'denied' && {
      pane: 'microphone',
      name: 'Microphone',
      why: 'So Voisu can record you.',
    },
  ].filter(Boolean);
}

// Refreshes can overlap; one answered after a newer one has applied is
// older news and is dropped.
let refreshes = 0;
let applied = 0;

export async function refresh() {
  const seq = ++refreshes;
  try {
    const stored = ui.app.boostWords.join('\n');
    const wasReady = keysReady();
    const next = await invoke('get_state');
    if (seq < applied) return;
    applied = seq;
    // Never overwrite boost words the user is editing, including any typed
    // while this call was in flight.
    if (ui.wordsDraft === stored) ui.wordsDraft = next.boostWords.join('\n');
    ui.app = next;
    if (!ui.loaded) {
      seedPhase(next.phase);
    } else if (!wasReady && keysReady() && ui.phase === 'error') {
      // Saving the missing keys resolves a "keys missing" refusal; any other
      // failure stays until the next dictation.
      ui.phase = 'idle';
    }
    ui.loaded = true;
  } catch (e) {
    ui.error = 'Could not read app state.';
  }
}

export async function refreshTranscript() {
  try {
    ui.transcript = await invoke('last_transcript');
  } catch (e) {
    // Leave the last shown Transcript in place.
  }
}

// Events only report changes, so a window opened mid-dictation starts from
// the backend's phase. A past failure is not replayed.
function seedPhase(phase) {
  if (!phase || ui.phase !== 'idle') return;
  if (phase.state === 'recording' || phase.state === 'handsFree' || phase.state === 'processing') {
    ui.phase = phase.state;
    ui.recordingSince = Date.now() - phase.elapsedMs;
  }
}

export function onRecordingState({ state, message }) {
  // The mic is still opening: the overlay shows that; the window waits for
  // the Recording itself.
  if (state === 'starting') return;
  if (state === 'recording' || state === 'handsFree') {
    // Hands-free continues the Recording that is already running.
    if (ui.phase !== 'recording' && ui.phase !== 'handsFree') ui.recordingSince = Date.now();
    ui.phase = state;
  } else if (state === 'processing') {
    ui.phase = 'processing';
  } else if (state === 'error') {
    ui.phase = 'error';
    ui.phaseMessage = message ?? 'Dictation failed.';
  } else {
    // idle, done or copied
    ui.phase = 'idle';
    refreshTranscript();
  }
}
