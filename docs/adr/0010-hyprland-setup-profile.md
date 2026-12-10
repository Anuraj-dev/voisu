# Use one Hyprland setup profile with verified paste actions

Hyprland and Omarchy use one Hyprland Setup profile. `voisu setup` supports the
current Lua configuration format, configures a Caps Lock Trigger Key (`code:66`)
with Right Alt (`code:108`) as the fallback, and selects `clipboard` Delivery.
After writing the Clipboard Transcript, Voisu uses a Paste Action only when
setup can verify the user's Hyprland binding; otherwise it preserves the
Transcript on the clipboard and reports clipboard-only behavior.

Fedora KDE and GNOME keep the Global Shortcuts portal. Those users choose a
Trigger Key in the desktop dialog. Setup does not install Hyprland compositor
binds or prompt for Caps Lock on that path.

The shipped daemon and Overlay units are corrected at package level so setup
does not need to leave a hidden user-unit replacement behind. Existing exact
key bindings are never overwritten automatically, and a failed Hyprland reload
restores the previous configuration.

## Update (2026-11-26)

Setup selects Paste Delivery unless the user already chose Copy; `clipboard` is a
legacy value. The Transcript still reaches the clipboard first, and stays there
when no paste is verified.

## Update (2026-12-10)

Paste on Hyprland no longer needs a paste bind in the user's config. Non-Omarchy
Lua setups (for example CachyOS with end-4 dots-hyprland) have none, so Paste
never worked there. When discovery runs on a Hyprland Lua session and finds no
paste bind, Voisu presses Ctrl+V, or Ctrl+Shift+V when the focused window is a
terminal (the Omarchy `terminal` tag, or a known terminal window class). The keys
go through the same `send_key_state` down/up path as a discovered bind;
`sendshortcut` is not used because it left keys stuck. A discovered Omarchy
Universal paste or Simple bind still wins. `voisu delivery copy` remains the
opt-out. Setup, doctor and the daemon log say which paste path is active. A
legacy `clipboard` value is still migrated to Paste only when a real bind exists.
