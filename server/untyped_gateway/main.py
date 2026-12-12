"""FastAPI entrypoint for the authenticated Untyped dictation gateway."""

from __future__ import annotations

import secrets
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager, suppress
from typing import Annotated, Any

from fastapi import Depends, FastAPI, File, Form, HTTPException, Request, UploadFile
from fastapi.responses import JSONResponse

from .auth import TokenVerifier, require_access_token
from .config import Settings
from .pipeline import DictationPipeline, capture_dictation, resolve_style


def create_app(settings: Settings | None = None) -> FastAPI:
    config = settings or Settings.from_env()

    @asynccontextmanager
    async def lifespan(app: FastAPI) -> AsyncIterator[None]:
        config.validate()
        app.state.pipeline = DictationPipeline(config)
        app.state.token_verifier = TokenVerifier(config)
        yield
        await app.state.pipeline.close()

    app = FastAPI(title="Untyped Gateway", version="0.2.0", lifespan=lifespan)

    @app.get("/healthz")
    async def health() -> dict[str, Any]:
        return {"status": "ok"}

    @app.get("/readyz")
    async def ready() -> JSONResponse:
        # Avoid network calls here: probes should not disclose upstream error details.
        ready_state = bool(config.whisper_url)
        return JSONResponse(
            status_code=200 if ready_state else 503,
            content={"status": "ready" if ready_state else "not_ready"},
        )

    @app.post("/v1/dictate")
    async def dictate(
        request: Request,
        audio: Annotated[UploadFile, File()],
        claims: Annotated[dict[str, Any], Depends(require_access_token)],
        style: Annotated[str | None, Form()] = None,
        app_name: Annotated[str | None, Form()] = None,
        emphasis: Annotated[bool, Form()] = True,
        preserve_terms: Annotated[str | None, Form()] = None,
    ) -> dict[str, Any]:
        del claims
        try:
            resolved_style = resolve_style(style, app_name, config.cleanup_style)
        except ValueError as exc:
            raise HTTPException(status_code=400, detail=str(exc)) from exc

        content_type = audio.content_type or "application/octet-stream"
        body = await audio.read(config.max_audio_bytes + 1)
        if not body:
            raise HTTPException(status_code=400, detail="Audio upload is empty")
        if len(body) > config.max_audio_bytes:
            raise HTTPException(
                status_code=413, detail="Audio upload exceeds configured size limit"
            )
        filename = (
            (audio.filename or "recording.bin").replace("/", "_").replace("\\", "_")
        )
        extra_terms = tuple(
            item.strip() for item in (preserve_terms or "").split(",") if item.strip()
        )
        try:
            result = await request.app.state.pipeline.process(
                body,
                filename,
                content_type,
                style=resolved_style,
                app_name=app_name,
                emphasis=emphasis,
                preserve_terms=extra_terms,
            )
        except Exception as exc:
            # Keep dependency messages out of client responses and logs.
            raise HTTPException(
                status_code=502, detail="Transcription service unavailable"
            ) from exc
        request_id = secrets.token_hex(8)
        if config.capture_dir:
            with suppress(OSError):
                capture_dictation(
                    config.capture_dir,
                    config.capture_max_clips,
                    request_id=request_id,
                    audio=body,
                    result=result,
                    app_name=app_name,
                )
        response: dict[str, Any] = {
            "request_id": request_id,
            "text": result.text,
            "raw_text": result.raw_text,
            "style": result.style,
            "cleanup_backend": result.cleanup_backend,
            "cleanup_fallback_used": result.cleanup_fallback_used,
            "warnings": list(result.warnings),
        }
        if result.prosody is not None:
            response["prosody"] = {
                "stressed_words": list(result.prosody.stressed_words),
                "question_prob": result.prosody.question_prob,
            }
        return response

    return app


app = create_app()
