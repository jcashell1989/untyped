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
- **Prosody-aware dictation** — optional `MMS_FA` + `WavLM-Base+` acoustic sidecar detects genuinely stressed words (`*word*`) and declarative rising-intonation questions (`?`) directly from your audio.
- **App-aware cleanup & styles** — detects your focused window (`chat`, `email`, `notes`, `code`, or `general` fallback; plus a manual `raw` override that bypasses cleanup). When the optional local cleanup LLM is enabled, it strips fillers and false starts, resolves mid-sentence self-corrections, formats spoken paths and identifiers as inline code in terminals/editors, and preserves custom vocabulary (`preserve_terms`).
- **Ergonomic push-to-talk** — hold `Right Option` on macOS (configurable to `left_option`, `right_command`, or `fn`; cancels cleanly if another key is pressed so normal Option shortcuts still work), or bind `start`/`stop`/`toggle` in Hyprland or KDE (toggle via Global Shortcuts, or hold-to-talk via `keyd`/`evremap`). Pastes via `Cmd+V` on macOS and `Ctrl+V` (`Ctrl+Shift+V` in terminals) on Linux, then restores your clipboard.
- **Self-hosted & OIDC-authenticated** — works with any OIDC provider supporting public PKCE (`S256`) clients (Authelia, Authentik, Keycloak, Pocket ID, etc.), degrades gracefully when optional sidecars are offline, and self-heals cached JWKS on transient outages.
- **First-class Nix modules** — includes `packages.default`, `overlays.default`, `homeModules.default` (systemd user daemon, declarative `settings`, and Hyprland bindings when `wayland.windowManager.hyprland.enable` is on), and `darwinModules.default` (ad-hoc signed `/Applications/Untyped.app` + LaunchAgent that preserves macOS TCC grants across rebuilds).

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
  settings = {
    gateway_url = "https://dictate.example.com";
    oidc_issuer = "https://auth.example.com";
    oidc_client_id = "untyped-client";
    oidc_audience = "untyped-api";
  };
};
```

For manual installation without Nix, see [`client/README.md`](client/README.md).

### Sign In & Verify

After installing (whether via Nix or manually), sign in once to store OIDC tokens in your OS keyring:

```bash
# Skip the two `config` lines if you declared `services.untyped.settings` in Nix
untyped config set-gateway https://dictate.example.com
untyped config set-auth https://auth.example.com untyped-client untyped-api

untyped login
untyped status
```

On macOS, grant **Microphone**, **Accessibility**, and **Input Monitoring** permissions to `Untyped.app` in **System Settings → Privacy & Security** on first use.

## Documentation

- [Client Setup & CLI Guide](client/README.md) — manual macOS `.app` build & TCC permissions, Linux Wayland (Hyprland / KDE) setup, hotkeys, and CLI commands
- [Server Gateway & Prosody Sidecar](server/README.md) — GPU gateway architecture, `/v1/dictate` API contract, optional prosody/cleanup sidecars, and local development
- [Deployment Examples](server/examples/) — sample `systemd` units for `untyped_gateway` and `whisper-server`, nginx reverse-proxy config, and an example gateway env file
- [Nix Flake & Modules](flake.nix) — package definition (`nix/package.nix`), Home Manager module (`nix/home-module.nix`), and nix-darwin module (`nix/darwin-module.nix`)

## Development

```bash
# Rust client tests
(cd client && cargo test)

# Nix flake evaluation & package build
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
