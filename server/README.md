# Untyped Server (Dictation Gateway & Optional Sidecars)

Self-hosted dictation gateway built with FastAPI. It authenticates requests via OIDC JWTs, transcribes 16 kHz mono WAV audio through a local `whisper.cpp` server, and optionally runs an OpenAI-compatible local cleanup LLM (such as `llama.cpp` serving `Qwen3-4B`) and an experimental acoustic prosody sidecar (`prosody_sidecar/`).

## Architecture

| Component | Default Port | Purpose |
|---|---|---|
| `whisper-server` (`whisper.cpp`) | `8090` | Speech-to-text (e.g. `ggml-large-v3-turbo.bin` on GPU, or `ggml-tiny.en.bin` on CPU) |
| `untyped_gateway` | `8001` (behind nginx `:8000`) | OIDC JWT verification, deterministic corrections, optional cleanup + prosody orchestration |
| Cleanup LLM (optional) | `8093` | OpenAI-compatible `/v1/chat/completions` server (e.g. `llama-server`) for filler removal, self-corrections, and style formatting |
| `prosody_sidecar` (optional, experimental) | `8092` | `MMS_FA` + `WavLM-Base+` acoustic emphasis & rising-`?` intonation detection |

## API Contract

```text
GET  /healthz   -> {"status": "ok"}
GET  /readyz    -> 200 {"status": "ready", "whisper": "ready"}
                   503 {"status": "not_ready", "whisper": "unavailable"}
POST /v1/dictate
     Authorization: Bearer <OIDC access token>
     multipart/form-data:
       audio=<16 kHz mono wav>
       style=<optional: general|chat|email|notes|code|raw>
       app_name=<optional: active window/app for auto-style>
       emphasis=<optional bool, default true>
       preserve_terms=<optional comma-separated custom vocabulary>
  -> {"request_id","text","raw_text","style","cleanup_backend","cleanup_fallback_used","prosody","warnings"}
```

- **Readiness semantics:** `/healthz` reports gateway process liveness. `/readyz` actively probes the configured `whisper.cpp` server (`/health`) without exposing upstream URLs or errors, returning `503` while Whisper is stopped or loading a model and recovering automatically when Whisper comes up. Optional sidecars do not block readiness.
- **Auth failure semantics:** unverifiable or expired tokens return `401`; unreachable OIDC discovery or JWKS endpoints return `503` and flush cached keys so the gateway self-heals on the next request.
- **Graceful degradation:** if optional prosody or cleanup sidecars are unreachable or time out, the gateway falls back cleanly to the corrected Whisper transcript and records a warning.
- **Size limiting:** uploads exceeding `MAX_AUDIO_BYTES` (default 25 MiB) are rejected with `413` before touching Whisper.

## Quickstart: Fresh Local Whisper + Gateway (Loopback Testing)

The steps below bring up a complete local transcription path on `127.0.0.1` without optional sidecars or a GPU.

### 1. Start `whisper-server` on port `8090`

Install [`whisper.cpp`](https://github.com/ggml-org/whisper.cpp) (`whisper-server`) and download a GGML model (use `ggml-tiny.en.bin` for quick CPU testing or `ggml-large-v3-turbo.bin` on a GPU):

```sh
mkdir -p models
curl -L -o models/ggml-tiny.en.bin \
  https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny.en.bin

whisper-server -m models/ggml-tiny.en.bin --host 127.0.0.1 --port 8090 --language en
```

### 2. Start `untyped_gateway` on `127.0.0.1:8000`

> **Loopback testing only:** `ALLOW_INSECURE_DEV_AUTH=true` is rejected outside `APP_ENV=development|test` and must never be used on a non-loopback or production interface.

```sh
cd server
python3 -m venv .venv
.venv/bin/pip install -r requirements.txt

# WHISPER_URL defaults to http://127.0.0.1:8090/inference
APP_ENV=development \
ALLOW_INSECURE_DEV_AUTH=true \
  .venv/bin/uvicorn untyped_gateway.main:app --host 127.0.0.1 --port 8000
```

### 3. Verify readiness and transcribe a sentence

Even with `ALLOW_INSECURE_DEV_AUTH=true`, `/v1/dictate` still requires a non-empty `Authorization: Bearer ...` header:

```sh
curl -fsS http://127.0.0.1:8000/readyz
# {"status":"ready","whisper":"ready"}

# Record or supply a spoken 16 kHz mono WAV sentence (very short clips may return empty text on tiny CPU models):
curl -fsS -X POST http://127.0.0.1:8000/v1/dictate \
  -H "Authorization: Bearer dev-local" \
  -F "audio=@/path/to/sentence.wav;type=audio/wav"
```

## Production Deployment & OIDC Authentication

For real desktop use, run `untyped_gateway` with `APP_ENV=production` behind TLS termination (or a private WireGuard/Tailscale overlay). The Untyped client refuses non-loopback `http://` endpoints.

### OIDC Provider Requirements

Configure a **public OIDC PKCE (`S256`) client** in your identity provider (tested pattern for Authelia, Authentik, Keycloak, Pocket ID, etc.) with:

- **Client type:** public (no client secret) with PKCE (`S256`) enabled
- **Redirect URI:** `http://127.0.0.1:42137/callback`
- **Access token format:** signed **JWT** (`RS256` or `ES256`, not opaque) containing `sub`, `iss`, `aud`, `iat`, and `exp` claims
- **Audience (`aud`):** must include your configured `OIDC_AUDIENCE` (for example `untyped-api`)
- **Scopes:** `openid` (plus `offline_access` if you want automatic silent refresh)

#### Example: Authelia client configuration

```yaml
identity_providers:
  oidc:
    clients:
      - client_id: untyped-client
        client_name: Untyped
        public: true
        require_pkce: true
        pkce_challenge_method: S256
        redirect_uris:
          - http://127.0.0.1:42137/callback
        scopes:
          - openid
          - offline_access
        audience:
          - untyped-api
        grant_types:
          - authorization_code
          - refresh_token
        response_types:
          - code
        access_token_signed_response_alg: RS256
```

### Gateway Signing-Key Discovery

Set `OIDC_ISSUER` and `OIDC_AUDIENCE` in `/etc/untyped-gateway.env` (see [`examples/untyped-gateway.env.example`](examples/untyped-gateway.env.example)):

- By default, `untyped_gateway` discovers `jwks_uri` automatically from `${OIDC_ISSUER}/.well-known/openid-configuration` (falling back to `${OIDC_ISSUER}/jwks.json` only if discovery returns `404`). This handles providers that publish keys at non-default paths (such as Keycloak's `/protocol/openid-connect/certs` or Pocket ID's `/.well-known/jwks.json`).
- You can also pin `OIDC_JWKS_URL` explicitly to skip discovery and override the signing-key URL. Both `OIDC_ISSUER` and `OIDC_JWKS_URL` must use `https://` (loopback `http://` is permitted only for local testing).

### Reverse Proxy & systemd Units

See [`examples/`](examples/) for:
- [`untyped-whisper.service`](examples/untyped-whisper.service) — `whisper-server` on `127.0.0.1:8090`
- [`untyped-gateway.service`](examples/untyped-gateway.service) — `uvicorn` on `127.0.0.1:8001`
- [`untyped-gateway.nginx.conf`](examples/untyped-gateway.nginx.conf) — binds `127.0.0.1:8000` with `proxy_read_timeout 120s` (place behind your TLS reverse proxy / ingress so remote clients connect over `https://`)
- [`untyped-gateway.env.example`](examples/untyped-gateway.env.example) — annotated gateway environment file

## Optional Sidecars: Cleanup LLM & Experimental Prosody

- **Cleanup LLM (`CLEANUP_URL`):** point `CLEANUP_BACKEND=openai` and `CLEANUP_URL=http://127.0.0.1:8093/v1/chat/completions` at a local `llama-server` (or any OpenAI-compatible endpoint). If the cleanup server is stopped or times out (`CLEANUP_TIMEOUT_SECONDS`, default `15s`), the gateway returns the Whisper transcript with a warning.
- **Prosody Sidecar (`PROSODY_URL`, experimental):** `prosody_sidecar/` provides inference for acoustic word emphasis (`*word*`) and rising-intonation questions (`?`). It requires two PyTorch checkpoints—`emphasis_bigru.pt` and `question_f0.pt`—inside `PROSODY_MODEL_DIR` (default `./models`). **Those trained weights and a training pipeline are not yet bundled in this repository.** Leave `PROSODY_URL` unset unless you have compatible checkpoints; basic transcription and cleanup work without it.

## Opt-in Capture & Data Retention

Server-side recording capture is **disabled by default** (`CAPTURE_DIR` unset). When `CAPTURE_DIR` is set, the gateway writes each non-silent request's raw `.wav` audio, `app_name`, raw/cleaned transcripts, and prosody metadata with mode `0600` inside a `0700` directory.

- `CAPTURE_MAX_CLIPS` (default `250`) stops writing new clips once that many `.wav` files exist—it does **not** automatically expire or delete older clips.
- To disable capture, unset `CAPTURE_DIR` and restart the gateway. To purge previously captured clips, delete the contents of `CAPTURE_DIR`.

## Tests

```sh
uv run --no-project \
  --with pytest --with numpy --with fastapi --with httpx \
  --with "PyJWT[crypto]" --with python-multipart --with uvicorn \
  pytest server/tests
```
