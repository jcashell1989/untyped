# Untyped Client

Ultra-lightweight native push-to-talk dictation client written in Rust for **macOS** (`Untyped.app` + `CGEventTap`) and **Linux Wayland** (Hyprland and KDE).

## Highlights

- **Single tiny native binary, zero Electron/WebView runtime:** pure-Rust HTTP (`ureq` + `rustls`), native OS keyring storage (`keyring`), and pure-Rust 16 kHz mono WAV resampling & encoding.
- **OIDC PKCE authentication:** works with any OIDC provider supporting public PKCE (`S256`) clients (Authelia, Authentik, Keycloak, Pocket ID, etc.) with a loopback callback (`http://127.0.0.1:42137/callback`).
- **Zero-latency active-app detection:** detects the focused window while you speak so the gateway picks the right style (`chat`, `email`, `notes`, `code`) and pastes cleanly (`Ctrl+Shift+V` in terminals on Linux, `Cmd+V` on macOS).
- **Prosody-aware dictation:** sends `emphasis=true`, `app_name`, and optional custom `preserve_terms` to `/v1/dictate`, preserving subtle `*word*` emphasis and rising `?` intonation when the server's prosody & cleanup sidecars are enabled.

## Quickstart (macOS)

Requires Xcode Command Line Tools and Rust (`rustup`), or use the Nix `darwinModules.default` from the root `flake.nix`.

```sh
cd client

# 1. Build and install /Applications/Untyped.app (ad-hoc signed, LSUIElement=true)
./scripts/build-macos-app.sh --install-launch-agent

# Optional: symlink CLI onto PATH
sudo ln -sf /Applications/Untyped.app/Contents/MacOS/untyped /usr/local/bin/untyped

# 2. Point Untyped at your gateway and OIDC issuer
untyped config set-gateway https://dictate.example.com
untyped config set-auth https://auth.example.com untyped-client untyped-api

# 3. Sign in once (stores tokens in macOS Keychain)
untyped login

# 4. Verify gateway and daemon status
untyped status
```

Grant permissions in **System Settings → Privacy & Security** on first use:
- **Microphone** (for `Untyped.app`)
- **Accessibility** and **Input Monitoring** (for push-to-talk `CGEventTap` + `Cmd+V` paste)

### Push-to-talk behavior on macOS

- Default hotkey: **hold `Right Option`** (`right_option`) to record, release to transcribe and paste into the focused app.
- Pressing any other key while holding `Right Option` cancels dictation cleanly so normal Option shortcuts still work.
- Switch hotkey anytime (restart daemon after changing):

```sh
untyped config set-hotkey right_command   # or right_option, left_option, fn
```

## Quickstart (Linux — Hyprland / KDE Wayland)

Runtime tools expected on PATH: `pw-record` / `pw-play` (PipeWire), `wl-copy` / `wl-paste` (`wl-clipboard`), `wtype` (or `ydotool`), and `hyprctl` / `kdotool` (optional, for per-app style detection and terminal `Ctrl+Shift+V` paste).

On NixOS / Home Manager, use `homeModules.default` from the root `flake.nix`. For manual Linux installation:

```sh
cd client

# 1. Build release binary (zero C header dependencies required)
cargo build --release
install -Dm755 target/release/untyped ~/.local/bin/untyped

# 2. Configure gateway & OIDC issuer, then sign in (stores tokens in Secret Service / KWallet)
untyped config set-gateway https://dictate.example.com
untyped config set-auth https://auth.example.com untyped-client untyped-api
untyped login

# 3. Enable the warm background daemon
install -Dm644 systemd/untyped.service ~/.config/systemd/user/untyped.service
systemctl --user daemon-reload
systemctl --user enable --now untyped.service
```

Bind hotkeys in Hyprland (`.conf` syntax):

```ini
bind  = , Alt_R, exec, untyped start
bindr = ALT, Alt_R, exec, untyped stop
bind  = SUPER, V, exec, untyped toggle
```

Or in KDE Global Shortcuts (**System Settings → Keyboard → Shortcuts → Add Command**):
- Toggle mode: `~/.local/bin/untyped toggle`
- Hold-to-talk (via keyd/evremap): `untyped start` on press, `untyped stop` on release.

## Useful CLI Commands

```sh
untyped status
untyped dictate sample.wav --show-raw
untyped config show
untyped config set-style auto            # auto, chat, email, notes, code, raw
untyped config set-terms "Kubernetes,PostgreSQL,WireGuard"
untyped config set-emphasis true
untyped logout
```
