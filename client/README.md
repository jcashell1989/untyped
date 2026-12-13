# Untyped Client

Ultra-lightweight native push-to-talk dictation client written in Rust for **macOS** (`Untyped.app` + `CGEventTap`) and **Linux Wayland** (Hyprland and KDE).

## Highlights

- **Single tiny native binary, zero Electron/WebView runtime:** pure-Rust HTTP (`ureq` + `rustls`), native OS keyring storage (`keyring`), and pure-Rust 16 kHz mono WAV resampling & encoding.
- **OIDC PKCE authentication:** works with OIDC providers supporting public PKCE (`S256`) clients that issue JWT access tokens (RS256/ES256) with a loopback callback (`http://127.0.0.1:42137/callback`).
- **Active-window detection & wrong-window protection:** detects the focused window when recording starts and re-verifies it before pasting (`Ctrl+Shift+V` in terminals on Linux, `Cmd+V` on macOS). If focus moves to another window or cannot be confirmed, Untyped skips auto-paste and leaves the transcript on your clipboard so you can paste it safely without re-recording.
- **Live config reload & single-daemon lock:** only one daemon owns the desktop session control socket at a time, and gateway/auth/style/vocabulary updates take effect on the next push-to-talk session without restarting the daemon (only `macos_hotkey` requires a restart).

## Quickstart (macOS)

Requires Xcode Command Line Tools and Rust (`rustup`), or use the Nix `darwinModules.default` from the root `flake.nix`.

```sh
cd client

# 1. Build and install /Applications/Untyped.app (ad-hoc signed, LSUIElement=true)
./scripts/build-macos-app.sh

# Optional: symlink CLI onto PATH
sudo ln -sf /Applications/Untyped.app/Contents/MacOS/untyped /usr/local/bin/untyped

# 2. Configure your gateway and OIDC issuer, then sign in (stores tokens in macOS Keychain)
untyped config set-gateway https://dictate.example.com
untyped config set-auth https://auth.example.com untyped-client untyped-api
untyped login

# 3. Install and start the LaunchAgent background daemon
./scripts/build-macos-app.sh --install-launch-agent

# 4. Verify gateway, auth, and daemon status
untyped status
```

Grant permissions in **System Settings → Privacy & Security** on first use:
- **Microphone** (for `Untyped.app`)
- **Input Monitoring** and **Device Control and Data Access** (**Accessibility** on macOS 15 and earlier) for push-to-talk `CGEventTap` + `Cmd+V` paste

### Keeping macOS permissions across upgrades

Ad-hoc signatures (`codesign --sign -`) pin macOS TCC grants to the exact binary hash (`cdhash`), so unrelated `nix-darwin` rebuilds keep permissions intact, but any new Untyped binary resets them. To make Microphone, Accessibility, and Input Monitoring persist across **every** Untyped upgrade without an Apple Developer account, create a trusted local Code Signing certificate once in `/Library/Keychains/System.keychain`:

```sh
./scripts/setup-macos-signing-cert.sh "Untyped Local Code Signing"
```

Then sign with that identity (or an Apple Developer ID Application certificate):
- **nix-darwin:** set `services.untyped.codeSignIdentity = "Untyped Local Code Signing";`
- **Manual build:** `./scripts/build-macos-app.sh --sign-identity="Untyped Local Code Signing" --install-launch-agent`

After granting permissions once for the certificate-signed `Untyped.app`, macOS anchors TCC to `identifier "dev.untyped.client" and certificate leaf = H"..."`, so future binary upgrades keep all grants automatically. If you previously ran `untyped login` with an ad-hoc build, run `untyped logout && untyped login` once after switching to your signing certificate so the Keychain entry is recreated under the new certificate ACL (avoiding Keychain password prompts on future upgrades).

### Push-to-talk behavior on macOS

- Default hotkey: **hold `Right Option`** (`right_option`) to record, release to transcribe and paste into the focused app.
- Pressing any other key while holding `Right Option` cancels dictation cleanly so normal Option shortcuts still work.
- Switch hotkey anytime (restart daemon after changing `macos_hotkey`):

```sh
untyped config set-hotkey right_command   # or right_option, left_option, fn
```

## Quickstart (Linux — Hyprland / KDE Wayland)

Runtime tools expected on PATH: `pw-record` / `pw-play` (PipeWire), `wl-copy` / `wl-paste` (`wl-clipboard`), `wtype` (or `ydotool`), and `hyprctl` (Hyprland) or `kdotool` (KDE — strongly recommended for both per-app style detection and wrong-window paste protection).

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

# 4. Verify gateway, auth, and daemon status
untyped status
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

> **Privacy note on shortcut logs:** `untyped stop` and `untyped toggle` print the dictated transcript to stdout (so shell scripts can capture it). Avoid redirecting shortcut stdout to persistent log files if you do not want transcripts logged.

## Verify Your First Paste

1. **Check status:** run `untyped status`. Confirm `gateway` shows `[ready]` (not `not ready` or `unreachable`), `auth` shows `signed in`, and `daemon` shows `ready (gateway=...)` matching your configured gateway.
2. **Isolate server transcription from mic/paste:** test with a spoken 16 kHz mono WAV file:
   ```sh
   untyped dictate /path/to/sentence.wav --show-raw
   ```
   (`untyped dictate` validates locally that the file is a non-empty RIFF/WAVE file under 25 MiB before uploading.)
3. **Test live push-to-talk:** open a plain text editor, keep focus in that window, hold your push-to-talk key (or trigger `untyped toggle`), speak a short sentence, and release. The cleaned text should paste into the editor and your previous clipboard should be restored (or cleared if it was empty).

### Troubleshooting First Run

- **`gateway ... [not ready (online, transcription service unavailable)]`:** the gateway is reachable, but its upstream `whisper-server` is stopped or still loading its model.
- **`skipping upload: captured audio is silent` (in daemon stderr/logs):** check the active microphone, hardware mute, or macOS Microphone TCC permission.
- **`active window changed during dictation` or `could not confirm destination window`:** Untyped refused to paste into an uncertain/changed window and left your transcript on the clipboard so you can press `Cmd+V` / `Ctrl+V` manually. On KDE Wayland, install `kdotool`; on macOS, ensure a normal application window is focused when starting dictation.
- **`paste tool (ydotool/wtype/xdotool) failed; transcript copied to clipboard instead`:** `ydotool`/`wtype` (Wayland) or `xdotool` (X11) failed; your transcript remains on the clipboard for manual paste (if copying to the clipboard also failed, the error reports both failures).
- **`paste delivery was not confirmed ...; transcript copied to clipboard instead`:** the target app did not read the clipboard within 10 s, so Untyped skipped restoring the previous clipboard and left your transcript on the clipboard. If you run an aggressive clipboard manager or very slow remote apps and want to disable automatic clipboard restoration, set `"restore_clipboard": false` in `config.json`.

## Useful CLI Commands

```sh
untyped status
untyped dictate sample.wav --show-raw
untyped config show
untyped config set-style auto            # auto, general, chat, email, notes, code, raw
untyped config set-terms "Kubernetes,PostgreSQL,WireGuard"
untyped config set-emphasis true
untyped cancel                           # abort an active recording without uploading
untyped logout
```
