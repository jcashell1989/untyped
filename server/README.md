# Untyped Server (Dictation Gateway & Prosody Sidecar)

Self-hosted GPU dictation gateway built with FastAPI. It authenticates requests via OIDC JWTs, transcribes 16 kHz mono WAV audio through a local `whisper.cpp` server, and optionally runs an acoustic prosody sidecar (`prosody_sidecar/`) and OpenAI-compatible local cleanup LLM (such as `llama.cpp` serving `Qwen3-4B`).

## Architecture

| Component | Default Port | Purpose |
|---|---|---|
| `whisper-server` (`whisper.cpp`) | `8090` | Low-latency GPU speech-to-text (e.g. `large-v3-turbo`) |
| `prosody_sidecar` (optional) | `8092` | `MMS_FA` + `WavLM-Base+` acoustic emphasis & rising-`?` intonation detection |
| Cleanup LLM (optional) | `8093` | OpenAI-compatible `/v1/chat/completions` server (e.g. `llama-server`) for filler removal, self-corrections, and style formatting |
| `untyped_gateway` | `8001` (behind nginx `:8000`) | OIDC JWT verification, deterministic corrections, prosody + cleanup orchestration |

## API Contract

```text
GET  /healthz   -> {"status": "ok"}
GET  /readyz    -> {"status": "ready"}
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

- **Auth failure semantics:** unverifiable or expired tokens return `401`; unreachable JWKS endpoints return `503` and flush the cached key set so the gateway self-heals on the next request.
- **Graceful degradation:** if the optional prosody or cleanup sidecars are unreachable or time out, the gateway falls back cleanly to the corrected Whisper transcript and records a warning.
- **Size limiting:** uploads exceeding `MAX_AUDIO_BYTES` (default 25 MiB) are rejected with `413` before touching the GPU.

## Running Locally (Development)

```sh
cd server
python3 -m venv .venv
.venv/bin/pip install -r requirements.txt

# Point at a running whisper-server (and enable dev auth bypass for localhost testing only)
APP_ENV=development \
ALLOW_INSECURE_DEV_AUTH=true \
WHISPER_URL=http://127.0.0.1:8090/inference \
  .venv/bin/uvicorn untyped_gateway.main:app --host 127.0.0.1 --port 8000
```

For production deployments, configure `OIDC_ISSUER` and `OIDC_AUDIENCE` (never set `ALLOW_INSECURE_DEV_AUTH=true` in production). See [`examples/`](examples/) for sample `systemd` units, nginx reverse-proxy config, and environment files.

## Tests

```sh
uv run --no-project \
  --with pytest --with numpy --with fastapi --with httpx \
  --with "PyJWT[crypto]" --with python-multipart --with uvicorn \
  pytest server/tests
```
