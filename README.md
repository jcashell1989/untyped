# Untyped

Self-hosted, prosody-aware push-to-talk dictation for macOS and Linux Wayland — write without typing.

## Overview

Untyped pairs a tiny, native Rust desktop client (no Electron or WebView runtime) with a self-hosted GPU dictation gateway built on `whisper.cpp`, an optional acoustic prosody sidecar (subtle `*word*` emphasis and rising `?` intonation), and an optional local cleanup LLM.

- [`client/`](client/README.md) — Native Rust push-to-talk client for macOS (`Untyped.app` + `CGEventTap`) and Linux Wayland (Hyprland / KDE)
- [`server/`](server/README.md) — FastAPI OIDC-authenticated dictation gateway (`untyped_gateway/`), acoustic prosody sidecar (`prosody_sidecar/`), and example deployment configs
- [`flake.nix`](flake.nix) & `nix/` — Nix package (`untyped`), devShell, Home Manager module (`homeModules.default`), and nix-darwin module (`darwinModules.default`)

## Nix Usage

Add Untyped as a flake input:

```nix
inputs.untyped = {
  url = "git+https://tangled.org/julian.levhicks.com/untyped";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

### Home Manager (Linux Wayland)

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

### nix-darwin (macOS)

```nix
imports = [ inputs.untyped.darwinModules.default ];

services.untyped = {
  enable = true;
  settings = {
    gateway_url = "https://dictate.example.com";
    oidc_issuer = "https://auth.example.com";
    oidc_client_id = "untyped-client";
    oidc_audience = "untyped-api";
  };
};
```

## Quickstart

```sh
# Configure gateway & OIDC provider, then sign in
untyped config set-gateway https://dictate.example.com
untyped config set-auth https://auth.example.com untyped-client untyped-api
untyped login
untyped status
```

See [`client/README.md`](client/README.md) for manual macOS/Linux setup and [`server/README.md`](server/README.md) for hosting the dictation gateway.

## Development & Tests

```sh
# Rust client
(cd client && cargo test)

# Nix flake evaluation & package build
nix flake check --all-systems --no-build
nix build .#untyped

# Server gateway & prosody tests
uv run --no-project \
  --with pytest --with numpy --with fastapi --with httpx \
  --with "PyJWT[crypto]" --with python-multipart --with uvicorn \
  pytest server/tests
```

## License

MIT — see [LICENSE](LICENSE).
