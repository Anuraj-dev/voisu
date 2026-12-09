<script>
  import { invoke } from '@tauri-apps/api/core';
  import { ui, refresh, keyStoreHint, markVersionSeen } from './state.svelte.js';
  import Permissions from './Permissions.svelte';
  import Logo from './Logo.svelte';
  import { PROVIDERS, NARILABS, GLYPH, resultClass, openKeyPage, openGuide } from './keys.js';

  // True while this screen must stay up although both keys may be saved:
  // during the check and while "You're set" shows.
  let { finishing = $bindable(false) } = $props();

  // How long "You're set" stays before Home takes over.
  const DONE_MS = 2500;

  let values = $state({ groq: '', deepgram: '', narilabs: '' });
  let shown = $state({ groq: false, deepgram: false, narilabs: false });
  let results = $state({ groq: null, deepgram: null, narilabs: null });
  // A saved key that failed its live check (Instant rechecks a stored Nari
  // key) reopens its field for a replacement.
  let retry = $state({ groq: false, deepgram: false, narilabs: false });
  // Instant asks for one Nari Labs key in place of Accurate's two.
  let useInstant = $state(ui.app.cloudModel === 'instant');
  let busy = $state(false);
  let done = $state(false);
  let error = $state('');
  let startAtLogin = $state(true);

  const saved = $derived({ groq: ui.app.groqSaved, deepgram: ui.app.deepgramSaved, narilabs: ui.app.narilabsSaved });
  const cards = $derived(useInstant ? [NARILABS] : PROVIDERS);
  const open = (id) => !saved[id] || retry[id];
  const unsaved = $derived(cards.filter((p) => !saved[p.id]));
  // With every key of the model saved (a Nari key from before, say), Save
  // and start only saves the model.
  const canSubmit = $derived(!busy && !done && unsaved.every((p) => values[p.id].trim()));

  function swapModel() {
    useInstant = !useInstant;
    error = '';
  }

  // Local mode needs no keys: its download sits on the Dictation page.
  function useLocal() {
    ui.skipSetup = true;
    ui.page = 'dictation';
  }

  function showError(message) {
    error = typeof message === 'string' ? message : 'Could not open the browser.';
  }

  async function submit(event) {
    event.preventDefault();
    if (!canSubmit) return;
    busy = true;
    finishing = true;
    error = '';
    try {
      // null keeps a key that is already saved, or one this model doesn't use.
      const pasted = (id) => (cards.some((p) => p.id === id) && open(id) ? values[id].trim() || null : null);
      const res = await invoke('save_keys', {
        groq: pasted('groq'),
        deepgram: pasted('deepgram'),
        narilabs: pasted('narilabs'),
        cloudModel: useInstant ? 'instant' : 'accurate',
      });
      results = { groq: res.groq, deepgram: res.deepgram, narilabs: res.narilabs };
      for (const id in retry) retry[id] ||= saved[id] && results[id]?.state === 'invalid';
      if (res.saved) {
        values = { groq: '', deepgram: '', narilabs: '' };
        // Saving keys switches Start at login on by default; this applies
        // the user's choice after it. A failure here is not worth blocking
        // setup over: the General page can still change it.
        try {
          await invoke('set_autostart', { enabled: startAtLogin });
        } catch (e) {
          console.warn('set_autostart failed', e);
        }
        // A fresh install has nothing new to show: its first notes come with
        // the next update.
        await markVersionSeen();
        done = true;
        await refresh();
        setTimeout(() => (finishing = false), DONE_MS);
      } else {
        finishing = false;
      }
    } catch (e) {
      // The backend rejects with a user-facing sentence; anything else is unexpected.
      error = typeof e === 'string' ? e : 'Something went wrong while saving. Your input is kept; try again.';
      finishing = false;
    } finally {
      busy = false;
    }
  }
</script>

<div class="setup">
<aside class="brand">
  <Logo size={44} />
  <header>
    <h1>Set up Voisu</h1>
    <p class="muted">
      {useInstant
        ? 'Instant needs one Nari Labs key.'
        : 'Voisu needs two free API keys: one from Groq, one from Deepgram.'}
    </p>
  </header>
  <ol class="outline">
    {#each cards as p, i (p.id)}
      <li class:complete={!open(p.id)}>
        <span class="num" aria-hidden="true">{!open(p.id) ? '✓' : i + 1}</span>
        <span>{p.name} key{#if !open(p.id)}<span class="sr">, saved</span>{/if}</span>
      </li>
    {/each}
    <li class:complete={done}>
      <span class="num" aria-hidden="true">{done ? '✓' : cards.length + 1}</span>
      <span>Hold the Trigger Key and speak</span>
    </li>
  </ol>
  <footer>
    <button type="button" class="link" onclick={() => openGuide().catch(showError)}>How to set up (step-by-step guide)</button>
    <p class="hint">{keyStoreHint()}</p>
  </footer>
</aside>

<form onsubmit={submit} autocomplete="off">
  {#each cards as p, i (p.id)}
    <section class="card step" aria-labelledby="step-{p.id}">
      <div class="step-head">
        <h2 id="step-{p.id}">{i + 1}. {p.name}</h2>
        {#if !open(p.id)}
          <span class="ok"><span aria-hidden="true">✓</span> Saved</span>
        {:else}
          <button type="button" class="pill" onclick={() => openKeyPage(p.id).catch(showError)}>
            <!-- Whether Nari Labs has a free tier is not confirmed. -->
            {p.id === 'narilabs' ? 'Get an API key' : 'Get a free API key'}
          </button>
        {/if}
      </div>
      {#if open(p.id)}
        <div class="input-wrap">
          <input
            id="key-{p.id}"
            name="{p.id}-key"
            type={shown[p.id] ? 'text' : 'password'}
            autocomplete="off"
            autocapitalize="off"
            spellcheck="false"
            aria-labelledby="step-{p.id}"
            placeholder="Paste your {p.name} key"
            bind:value={values[p.id]}
            oninput={() => (results[p.id] = null)}
            disabled={busy}
          />
          <button
            type="button"
            class="reveal"
            aria-pressed={shown[p.id]}
            aria-label="{shown[p.id] ? 'Hide' : 'Show'} {p.name} key"
            onclick={() => (shown[p.id] = !shown[p.id])}
          >
            {shown[p.id] ? 'Hide' : 'Show'}
          </button>
        </div>
      {/if}
      {#if results[p.id] && (!saved[p.id] || results[p.id].state === 'invalid')}
        <p class="hint {resultClass(results[p.id].state)}" role="status">
          <span aria-hidden="true">{GLYPH[results[p.id].state] ?? '•'}</span>
          {results[p.id].message}
        </p>
      {/if}
    </section>
  {/each}

  {#if !done}
    <!-- One button, relabelled, so focus stays on it across the swap. -->
    <button type="button" class="link swap" disabled={busy} onclick={swapModel}>
      {useInstant ? 'Use two keys instead' : 'Prefer one key? Use Instant instead: faster, a little less accurate.'}
    </button>
    <label class="card login" for="start-at-login">
      <span class="login-text">
        <span>Start Voisu when I sign in</span>
        <span class="hint">So it's ready after every restart.</span>
      </span>
      <span class="switch">
        <input id="start-at-login" type="checkbox" role="switch" bind:checked={startAtLogin} disabled={busy} />
        <span class="track" aria-hidden="true"><span class="thumb"></span></span>
      </span>
    </label>
  {/if}

  <Permissions />

  {#if done}
    <p class="done ok" role="status">
      <span aria-hidden="true">✓</span> You're set. Hold <kbd>{ui.app.trigger.label}</kbd> and speak.
    </p>
  {:else}
    <button type="submit" class="primary" class:busy disabled={!canSubmit}>
      {busy ? 'Checking…' : 'Save and start'}
    </button>
    {#if ui.app.local?.available}
      <button type="button" class="link" disabled={busy} onclick={useLocal}>
        No keys? Transcribe on this PC instead{ui.app.local.onGpu ? `, on your ${ui.app.local.device}` : ''}
      </button>
    {/if}
  {/if}
  {#if error}<p class="error" role="alert"><span aria-hidden="true">✕</span> {error}</p>{/if}
</form>
</div>

<style>
  .setup {
    display: grid;
    grid-template-columns: 244px 1fr;
    min-height: 100vh;
  }
  .brand {
    position: sticky;
    top: 0;
    height: 100vh;
    display: flex;
    flex-direction: column;
    gap: 18px;
    padding: 28px 24px 22px;
    background:
      radial-gradient(140% 80% at 0% 0%, color-mix(in srgb, var(--accent) 10%, transparent), transparent 62%),
      var(--sidebar);
    border-right: 1px solid var(--hairline);
  }
  header {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  h1 {
    font-size: 22px;
  }
  .outline {
    list-style: none;
    margin: 4px 0 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .outline li {
    display: flex;
    align-items: center;
    gap: 10px;
    color: var(--text-2);
  }
  .num {
    flex: none;
    display: grid;
    place-items: center;
    width: 22px;
    height: 22px;
    border-radius: 50%;
    border: 1px solid var(--border);
    font-size: 12px;
    font-weight: 600;
    font-variant-numeric: tabular-nums;
  }
  .outline .complete {
    color: var(--text);
  }
  .complete .num {
    color: var(--accent);
    border-color: color-mix(in srgb, var(--accent) 50%, transparent);
    background: color-mix(in srgb, var(--accent) 12%, transparent);
  }
  .sr {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
    white-space: nowrap;
  }
  form {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 20px 26px 16px;
    min-width: 0;
    /* One readable column, even in a maximized window. */
    box-sizing: border-box;
    width: 100%;
    max-width: 620px;
    margin-inline: auto;
  }
  .step {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .step-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    min-height: 28px;
  }
  h2 {
    font-size: 15px;
    font-weight: 600;
  }
  .swap {
    align-self: flex-start;
    margin: 2px 2px 4px;
  }
  .login {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    cursor: pointer;
  }
  .login-text {
    display: flex;
    flex-direction: column;
  }
  .primary {
    margin-top: 4px;
  }
  .done {
    margin-top: 4px;
    padding: 10px 0;
    text-align: center;
  }
  footer {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 6px;
    margin-top: auto;
  }
  /* The default portrait window stacks the intro above the form. The form
     numbers the steps itself, so the outline goes. */
  @media (max-width: 620px) {
    .setup {
      grid-template-columns: 1fr;
      grid-template-rows: auto 1fr;
    }
    .brand {
      position: static;
      height: auto;
      gap: 12px;
      padding: 22px 22px 16px;
      border-right: 0;
      border-bottom: 1px solid var(--hairline);
    }
    .outline {
      display: none;
    }
    footer {
      margin-top: 0;
    }
    form {
      padding: 16px 22px;
    }
  }
</style>
