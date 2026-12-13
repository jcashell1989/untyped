<p align="center">
  <img src="assets/logo-lockup.svg" alt="untyped" height="96" />
</p>

<p align="center">
  Self-hosted, prosody-aware push-to-talk dictation for macOS and Linux Wayland — write without typing.
</p>

## Why

Most cloud dictation tools ship your voice and active window context to third-party servers, bundle heavy runtimes, and flatten how you actually speak — dropping vocal emphasis, rising-intonation questions, and project-specific terminology.

`untyped` pairs a tiny, native Rust desktop client (zero Electron or WebView runtime) with a self-hosted GPU dictation gateway built on `whisper.cpp` and optional prosody and cleanup sidecars.

```text
Hold push-to-talk (macOS CGEventTap · Linux Wayland / Hyprland / KDE)
        │  16 kHz mono WAV + active app + OIDC Bearer JWT (PKCE)
        ▼
  untyped gateway (FastAPI · OIDC JWKS · deterministic corrections)
        ├── whisper.cpp            ──▶  low-latency GPU transcription
        ├── prosody sidecar (opt.) ──▶  word emphasis (*word*) & rising `?`
        └── cleanup LLM (opt.)     ──▶  filler removal, self-corrections & app style
        │
        ▼
  Cleaned text pasted into your focused window (clipboard restored)
```

## Highlights

- **Tiny native Rust client** — zero Electron or WebView runtime, pure-Rust HTTP (`ureq` + `rustls`), OS keyring storage (macOS Keychain / Secret Service, including KWallet via its Secret Service API), and pure-Rust 16 kHz mono WAV resampling and encoding. On Linux Wayland, the Nix package wraps the required PipeWire/clipboard/typing utilities automatically.
- **Safe push-to-talk & paste** — hold `Right Option` on macOS (configurable to `left_option`, `right_command`, or `fn`; cancels cleanly if another key is pressed so normal Option shortcuts still work), or bind `start`/`stop`/`toggle` in Hyprland or KDE. Verifies the focused window has not changed before pasting via `Cmd+V` (macOS) or `Ctrl+V` / `Ctrl+Shift+V` (Linux); if focus changes or paste fails, your transcript stays on the clipboard for manual recovery instead of pasting into the wrong window.
- **App-aware cleanup & styles** — detects your focused window (`chat`, `email`, `notes`, `code`, or `general`; plus a manual `raw` override that bypasses cleanup). When an optional local cleanup LLM is enabled, it strips fillers and false starts, resolves mid-sentence self-corrections, formats spoken paths and identifiers as inline code in terminals/editors, and preserves custom vocabulary (`preserve_terms`).
- **Prosody-aware dictation (optional, experimental)** — optional `MMS_FA` + `WavLM-Base+` acoustic sidecar with published lightweight head weights ([`Jcashell/untyped-prosody`](https://huggingface.co/Jcashell/untyped-prosody), ~1.1 MB, CC BY-NC 4.0) detects genuinely stressed words (`*word*`) and declarative rising-intonation questions (`?`) directly from your audio (basic dictation works without it).
- **Self-hosted & OIDC-authenticated** — works with OIDC providers supporting public PKCE (`S256`) clients that issue RS256/ES256 JWT access tokens with `aud`/`iss` claims (e.g. Authelia, Authentik, Keycloak, Pocket ID). Discovers signing keys automatically via `/.well-known/openid-configuration` (or an explicit `OIDC_JWKS_URL`), degrades gracefully when optional sidecars are offline, and self-heals cached JWKS on transient outages.
- **First-class Nix modules** — includes `packages.default`, `overlays.default`, `homeModules.default` (systemd user daemon, declarative `settings`, and Hyprland bindings when `wayland.windowManager.hyprland.enable` is on), and `darwinModules.default` (root-owned, ad-hoc signed `/Applications/Untyped.app` + LaunchAgent that preserves macOS TCC grants across rebuilds).

## Quickstart

Requires a running dictation gateway — see [`server/README.md`](server/README.md) to deploy `untyped_gateway` and `whisper.cpp` — and a public OIDC PKCE client allowing the redirect URI `http://127.0.0.1:42137/callback`.

### Nix Flake

Add `untyped` as a flake input:

```nix
inputs.untyped = {
  url = "git+https://tangled.org/julian.levhicks.com/untyped";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

**Home Manager (Linux Wayland):**

```nix
imports = [ inputs.untyped.homeModules.default ];

services.untyped = {
  enable = true;
  systemdTarget = "hyprland-session.target"; # default: graphical-session.target
  hyprland = {
    enable = true;
    format = "conf"; # or "lua"
  };
  settings = {
    gateway_url = "https://dictate.example.com";
    oidc_issuer = "https://auth.example.com";
    oidc_client_id = "untyped-client";
    oidc_audience = "untyped-api";
  };
};
```

**nix-darwin (macOS):**

```nix
imports = [ inputs.untyped.darwinModules.default ];

services.untyped = {
  enable = true; # defaults `user` to `system.primaryUser`
  # Optional: set to a local trusted Code Signing cert (see client/scripts/setup-macos-signing-cert.sh)
  # or Developer ID cert so macOS TCC permissions survive every binary upgrade.
  # codeSignIdentity = "Untyped Local Code Signing";
  settings = {
    gateway_url = "https://dictate.example.com";
    oidc_issuer = "https://auth.example.com";
    oidc_client_id = "untyped-client";
    oidc_audience = "untyped-api";
  };
};
```

For manual installation without Nix, see [`client/README.md`](client/README.md).

### Sign In & First Dictation

After installing (whether via Nix or manually), configure your gateway (if not declared via Nix), sign in once to store OIDC tokens in your OS keyring, and verify end-to-end transcription and paste:

```bash
# Skip the two `config` lines if you declared `services.untyped.settings` in Nix
untyped config set-gateway https://dictate.example.com
untyped config set-auth https://auth.example.com untyped-client untyped-api

untyped login
untyped status
# Expect: gateway [...] [ready], auth: signed in, daemon: ready (gateway=...)

# 1. Isolate auth + gateway transcription from microphone/paste issues:
untyped dictate path/to/speech.wav --show-raw

# 2. Focus a plain text editor, hold your push-to-talk key (Right Option on macOS,
#    or your bound Hyprland/KDE shortcut), speak a sentence, and release to paste.
```

On macOS, grant **Microphone**, **Input Monitoring**, and **Device Control and Data Access** (**Accessibility** on macOS 15 and earlier) to `Untyped.app` in **System Settings → Privacy & Security** on first use. See [`client/README.md`](client/README.md) if your first paste does not land in the editor.

## Data Flow & Privacy

- **What leaves your desktop:** each dictation sends a 16 kHz mono WAV recording, the focused application class/name (`app_name`, when detected), your configured `style` and `preserve_terms`, and your OIDC Bearer token over HTTPS (`http://` is permitted only for loopback testing) to your own gateway.
- **What each server component receives:** `whisper.cpp` receives only the audio and optional `preserve_terms` prompt. If enabled, the optional prosody sidecar receives the audio and raw transcript, and the optional cleanup LLM receives the transcript text, style, `preserve_terms`, and (when prosody is enabled) the rising-question indicator and optional emphasis candidate scores.
- **What persists locally:** OIDC tokens are stored in your OS keyring (macOS Keychain or Linux Secret Service), scoped to your configured gateway and OIDC identity; client configuration is saved with mode `0600`. When clipboard restoration is enabled (default; set `"restore_clipboard": false` in `config.json` to disable), an initially empty clipboard is cleared and prior contents are restored after paste: on Wayland it copies with `wl-copy --sensitive` (keeping dictated text out of clipboard-history managers like `cliphist` and Klipper on `wl-clipboard >= 2.3`, falling back to `wl-copy` on older releases, and preserving a single primary MIME representation) and restores after a 1.5 s settle delay; on X11 it uses `xclip -loops 1` up to a 10 s wait and skips restoration if delivery is not confirmed; on macOS it snapshots and restores all `NSPasteboard` items and UTI representations guarded by `changeCount` after a 1.5 s settle delay. Because desktop clipboard protocols do not identify which process read a paste, applications slower than the settle window can still race restoration—set `"restore_clipboard": false` if you prefer to disable automatic restoration. Restoration is also skipped if the prior clipboard could not be read completely, if you copy something new during paste, or if paste/focus verification fails (leaving your transcript on the clipboard when recovery succeeds). Note that `untyped stop` and `untyped toggle` print the transcript to stdout—avoid redirecting shortcut-runner stdout into persistent logs if you want dictated text kept off disk.
- **Server-side audio capture:** off by default. Setting `CAPTURE_DIR` on the gateway opts in to saving private (`0600`) `.wav` + `.json` metadata clips for tuning. `CAPTURE_MAX_CLIPS` (default `250`) stops new saves once the limit is reached and does **not** automatically delete older clips—unset `CAPTURE_DIR` to disable capture and remove the directory to purge existing clips.

## Documentation

- [Client Setup & CLI Guide](client/README.md) — manual macOS `.app` build & TCC permissions, Linux Wayland (Hyprland / KDE) setup, hotkeys, and CLI commands
- [Server Gateway & Prosody Sidecar](server/README.md) — GPU gateway architecture, `/v1/dictate` API contract, optional prosody/cleanup sidecars, and local development
- [Deployment Examples](server/examples/) — sample `systemd` units for `untyped_gateway` and `whisper-server`, nginx reverse-proxy config, and an example gateway env file
- [Nix Flake & Modules](flake.nix) — package definition (`nix/package.nix`), Home Manager module (`nix/home-module.nix`), and nix-darwin module (`nix/darwin-module.nix`)

## Development

```bash
# Rust client tests
(cd client && cargo test)

# Full Nix flake checks (builds Rust client tests + runs Python server/prosody tests)
nix flake check
nix flake check --all-systems --no-build
nix build .#untyped

# Server gateway & prosody sidecar tests
uv run --no-project \
  --with pytest --with numpy --with fastapi --with httpx \
  --with "PyJWT[crypto]" --with python-multipart --with uvicorn \
  pytest server/tests
```

## License

MIT. See [LICENSE](LICENSE).
