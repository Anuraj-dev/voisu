# Hyprland problems and intended fixes (historical)

> Historical record from August 2026, confirmed on Raja's Omarchy/Hyprland host. The problems and "intended fix" sections describe the packaging of that time; the release gates below still apply.

## Current state

`voisu setup` on Hyprland selects Paste Delivery unless you already chose Copy,
installs a compositor Trigger Key binding and the packaged user units, and checks
Delivery readiness. The Global Shortcuts portal path is still unsupported there.
Claiming out-of-box support still needs the clean-account
[release gate](hyprland-release-gate.md).

## Confirmed problems

### P0: packaged service creates an ordering cycle

The packaged daemon unit of that time had:

```ini
After=xdg-desktop-portal.service
Wants=xdg-desktop-portal.service
PartOf=graphical-session.target
WantedBy=graphical-session.target
```

On Omarchy/UWSM, the portal starts after `graphical-session.target`. This produces a cycle:

```text
voisu.service
  after xdg-desktop-portal.service
  after graphical-session.target
  after voisu.service
```

Systemd breaks the cycle by deleting a start job. On the observed cold login, it deleted `voisu.service/start`, so the Overlay ran while the daemon remained inactive.

#### Intended fix

- The desktop session owns the portal. Voisu must not add `After=` or `Wants=` dependencies on `xdg-desktop-portal.service`.
- Order Voisu `After=graphical-session.target` and, on Omarchy/UWSM, `wayland-session-waitenv.service`. `WantedBy=graphical-session.target` with that `After=` does not cycle; the cycle recorded above came from `After=xdg-desktop-portal.service`, since the portal itself starts after that target. Ordering alone does not prove the session display variables are already in the user manager (GNOME imports them on its own schedule), and a `ConditionEnvironment=` skip is never retried, so the daemon unit has no start condition. Under `--systemd` the daemon itself waits up to 20 s for `WAYLAND_DISPLAY` or `DISPLAY` to appear in the user manager: if they arrive late it exits 75 and `Restart=on-failure` respawns it with the manager's environment; if they never arrive it exits 78, which `RestartPreventExitStatus=78` leaves as a failed unit.
- Keep `PartOf=graphical-session.target` so Voisu stops with the compositor.
- Keep login enablement through `WantedBy=graphical-session.target`.
- Replace the complete packaged dependency set. Systemd cannot remove `After=` or `Wants=` dependencies from a drop-in by assigning an empty value.
- Verify the installed unit with `systemd-analyze --user verify` and a real cold-login journal.

The target shape is:

```ini
[Unit]
After=graphical-session.target wayland-session-waitenv.service dbus.socket pipewire.service
Wants=dbus.socket pipewire.service
PartOf=graphical-session.target

[Service]
Restart=on-failure
RestartPreventExitStatus=78

[Install]
WantedBy=graphical-session.target
```

### P0: daemon can start without Wayland

The failed cold-login daemon had none of these variables:

- `WAYLAND_DISPLAY`
- `DISPLAY`
- `XDG_SESSION_TYPE`
- `XDG_CURRENT_DESKTOP`
- `HYPRLAND_INSTANCE_SIGNATURE`

It could capture audio and produce a Transcript, but clipboard Delivery failed with `no working clipboard backend`. Restarting the service later worked because the user manager had received the Hyprland environment by then.

#### Intended fix

- Order startup after the session environment readiness boundary. Omarchy/UWSM provides `wayland-session-waitenv.service`, which imports Wayland variables before `graphical-session.target` completes.
- Require a display (`WAYLAND_DISPLAY` or `DISPLAY`) for graphical startup rather than starting a permanently degraded daemon; the daemon waits for it under `--systemd`.
- Make the daemon rediscover the active Wayland socket and session metadata after compositor changes. It must not trust its initial process environment forever.
- Recover after a compositor or portal restart without requiring `voisu service restart`.

### P1: the portal Trigger Key does not work on Hyprland

The daemon reports:

```text
portal CreateSession failed: org.freedesktop.portal.Error.NotAllowed: An app id is required
```

Hyprland does not provide the Global Shortcuts flow Voisu currently expects. Retrying the same portal request does not create a working Trigger Key.

#### Intended fix

- Detect Hyprland during setup and stop retrying the unsupported portal path.
- Offer a compositor keybinding that runs `voisu toggle`.
- Ask to use Caps Lock (`code:66`) first, default yes. Fall back to Right Alt (`code:108`) if the user declines or Caps Lock has an exact unmanaged binding. Do not auto-install Left Alt.
- Never overwrite a binding without explicit approval.
- When Caps Lock is accepted, disable lock-toggle on that key with a marked `kb_options` change (`caps:none,shift:both_capslock_cancel`) and skip that rewrite for Right Alt.
- Verify the installed binding through Hyprland after configuration reload.

Managed bind for Caps Lock (plain Hyprland Lua, so it loads with or without Omarchy; Omarchy's `o.bind` wraps the same call):

```lua
hl.bind("code:66", hl.dsp.exec_cmd("voisu toggle"), { description = "Voisu dictation" })
```

### P1: the default Delivery mode is unsupported

Voisu currently defaults to `type`. Type Delivery requires a RemoteDesktop portal implementation that is unavailable on this Hyprland setup.

#### Intended fix

- During Hyprland setup, select `clipboard` Delivery by default.
- Explain that clipboard mode preserves the final Transcript on the clipboard first. If a verified Hyprland Paste Action exists, Voisu then asks Hyprland to press that application paste chord once through `send_key_state`. Clipboard Delivery does not use the RemoteDesktop portal. Unverified or failed paste stays clipboard-only.
- Keep the setting persistent across service restarts and package upgrades.
- Do not silently fall back to simulated typing or an unverified paste.

Equivalent command:

```bash
voisu delivery paste
```

### P1: `voisu doctor` can report a false green

The interactive CLI inherited a healthy Wayland environment and passed its clipboard round trip while the already-running daemon had stale environment variables and could not deliver.

#### Intended fix

- Add daemon IPC fields for the daemon's session type, display variables, selected Delivery mode, and usable Delivery backend.
- Make `voisu doctor` compare the CLI environment with the running daemon's reported readiness.
- Distinguish "clipboard tool installed" from "clipboard usable by the daemon."
- Fail or warn when the daemon started without a display or holds stale session metadata.

### P1: Overlay can start before Wayland

The Overlay previously checked for a display once, selected journal-only feedback, and stayed degraded. One supervised GTK/Wayland child also crashed and restarted; the available stack did not identify whether Voisu, GTK, Mesa, or the driver caused it.

#### Intended fix

- Apply the same `After=graphical-session.target` ordering as the daemon and keep `ConditionEnvironment=WAYLAND_DISPLAY` on the Overlay unit (it only observes, so a skip is acceptable; the daemon unit has no condition).
- Retry display discovery after compositor changes instead of degrading permanently after one check.
- Keep supervision so a child crash does not affect Recording or Transcript Delivery.
- Investigate the GTK crash only if it repeats with a comparable or symbolized stack.

## Intended `voisu setup` flow

For a Hyprland session, `voisu setup` should:

1. Detect Hyprland and the session manager, including Omarchy/UWSM when present.
2. Install or select a service definition without a portal ownership dependency.
3. Enable the daemon and optional Overlay for the graphical session.
4. Select clipboard Delivery and explain that the Transcript is preserved on the clipboard before any verified Paste Action.
5. Ask to use Caps Lock as the Trigger Key (default yes), then install Caps Lock or Right Alt. Never overwrite an exact unmanaged bind.
6. Reload Hyprland and systemd, then start both services.
7. Query the running daemon and report its real capture, provider, display, and Delivery readiness.
8. Print one clear recovery command only when a step fails.

Setup must be re-runnable. It must preserve provider credentials, dictionary data, diagnostics, Delivery preference, unrelated Hyprland bindings, and other user units.

## Release gates

The executable collector and operator-owned evidence procedure live in
[`docs/hyprland-release-gate.md`](hyprland-release-gate.md) and
`packaging/hyprland-release-gate.sh`. The collector is fail-closed: it never
turns an unrun cold-login, recovery, stale-daemon, or upgrade check into a
passing release claim.

Do not claim Hyprland support until a packaged installation passes all of these on a clean user account:

1. Install Voisu and run only the documented setup flow.
2. Record Caps Lock and Right Alt occupancy with `hyprctl binds -j`, then prove Caps Lock accepted, Caps Lock rejected (Right Alt installed), Caps Lock occupied (unmanaged bind preserved, Right Alt fallback), both candidates occupied (fail closed, no overwrite), and existing managed Caps Lock/Right Alt reruns. Never auto-install Left Alt.
3. Reboot and log into Hyprland.
4. Confirm both services start without an ordering cycle or manual restart.
5. Confirm the daemon process has the active `WAYLAND_DISPLAY` before the first Recording.
6. Press Caps Lock (or the selected Trigger Key) to start and stop a controlled Recording.
7. Confirm exactly one final Transcript reaches the clipboard, then at most one verified Paste Action; paste failure must leave the Transcript on the clipboard.
8. Confirm the Overlay shows Recording, Processing, and terminal feedback, and record that result in the release evidence.
9. Restart Hyprland or its portal and confirm both Voisu processes recover.
10. Deliberately create a stale-daemon condition and confirm `voisu doctor` detects it.
11. Upgrade and reinstall the package, then confirm the settings, keybinding, credentials, and service behavior remain intact.

## Not confirmed as general Hyprland failures

- `wl-clipboard` works on this host. The observed failure came from the daemon's missing Wayland environment, not from a missing clipboard package.
- A quiet Voisu D-Bus monitor is expected. The Overlay reads daemon state through its Unix socket.
- The single Overlay crash does not identify a faulty component without a repeatable trigger or symbolized frame.

## Host result, 2026-08-25

On 2026-08-25 the source package `voisu` `0.38.0-1` passed `voisu doctor` on one
configured Omarchy/Hyprland host, with Recording and clipboard Delivery working.
That was host evidence, not proof of the packaged out-of-box flow.
