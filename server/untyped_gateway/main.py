"""FastAPI entrypoint for the authenticated Untyped dictation gateway."""

from __future__ import annotations

import re
import secrets
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager, suppress
from typing import Annotated, Any

from fastapi import Depends, FastAPI, HTTPException, Request, Response
from fastapi.responses import JSONResponse
from starlette.datastructures import UploadFile

from .auth import TokenVerifier, require_access_token
from .config import Settings
from .pipeline import (
    DictationPipeline,
    capture_dictation,
    resolve_style,
    sanitize_preserve_terms,
)

# Allowance above MAX_AUDIO_BYTES for multipart boundaries and small metadata fields.
MULTIPART_OVERHEAD_BYTES = 64 * 1024
MAX_APP_NAME_CHARS = 256
MAX_FILENAME_CHARS = 128
MAX_CONTENT_TYPE_CHARS = 128
_CONTROL_RE = re.compile(r"[\x00-\x1f\x7f]+")


class _PayloadTooLargeError(Exception):
    """Raised when a streamed multipart request exceeds the configured byte limit."""


def _parse_form_bool(raw: object, *, default: bool = True) -> bool:
    if raw is None:
        return default
    if not isinstance(raw, str):
        raise HTTPException(status_code=400, detail="Invalid emphasis flag")
    normalized = raw.strip().lower()
    if not normalized:
        return default
    if normalized in {"1", "true", "yes", "on"}:
        return True
    if normalized in {"0", "false", "no", "off"}:
        return False
    raise HTTPException(status_code=400, detail="Invalid emphasis boolean value")


def _sanitize_filename(raw: str | None) -> str:
    cleaned = _CONTROL_RE.sub("", raw or "").strip()
    cleaned = (
        cleaned.replace("/", "_")
        .replace("\\", "_")
        .replace('"', "_")
        .replace(";", "_")
    )[:MAX_FILENAME_CHARS]
    if not cleaned or cleaned in {".", ".."}:
        return "recording.bin"
    return cleaned


def _sanitize_content_type(raw: str | None) -> str:
    cleaned = _CONTROL_RE.sub("", raw or "").strip()[:MAX_CONTENT_TYPE_CHARS]
    return cleaned or "application/octet-stream"


def _sanitize_optional_field(raw: object, *, field_name: str, max_chars: int) -> str | None:
    if raw is None:
        return None
    if not isinstance(raw, str):
        raise HTTPException(status_code=400, detail=f"Invalid {field_name} form field")
    cleaned = _CONTROL_RE.sub(" ", raw).strip()
    if len(cleaned) > max_chars:
        raise HTTPException(
            status_code=400,
            detail=f"{field_name} exceeds maximum length ({max_chars} chars)",
        )
    return cleaned or None


def create_app(settings: Settings | None = None) -> FastAPI:
    config = settings or Settings.from_env()
    is_prod = config.environment == "production"

    @asynccontextmanager
    async def lifespan(app: FastAPI) -> AsyncIterator[None]:
        config.validate()
        app.state.pipeline = DictationPipeline(config)
        app.state.token_verifier = TokenVerifier(config)
        yield
        await app.state.pipeline.close()

    app = FastAPI(
        title="Untyped Gateway",
        version="0.2.0",
        lifespan=lifespan,
        docs_url=None if is_prod else "/docs",
        redoc_url=None if is_prod else "/redoc",
        openapi_url=None if is_prod else "/openapi.json",
    )

    @app.middleware("http")
    async def security_headers_middleware(request: Request, call_next: Any) -> Response:
        response: Response = await call_next(request)
        response.headers.setdefault("X-Content-Type-Options", "nosniff")
        response.headers.setdefault("Cache-Control", "no-store")
        return response

    @app.get("/healthz")
    async def health() -> dict[str, Any]:
        return {"status": "ok"}

    @app.get("/readyz")
    async def ready(request: Request) -> JSONResponse:
        # Actively verify Whisper availability without disclosing upstream URLs or errors.
        pipeline: DictationPipeline | None = getattr(
            request.app.state, "pipeline", None
        )
        whisper_ready = (
            await pipeline.check_whisper_ready() if pipeline is not None else False
        )
        return JSONResponse(
            status_code=200 if whisper_ready else 503,
            content={
                "status": "ready" if whisper_ready else "not_ready",
                "whisper": "ready" if whisper_ready else "unavailable",
            },
        )

    @app.post("/v1/dictate")
    async def dictate(
        request: Request,
        claims: Annotated[dict[str, Any], Depends(require_access_token)],
    ) -> dict[str, Any]:
        del claims
        max_wire_bytes = config.max_audio_bytes + MULTIPART_OVERHEAD_BYTES
        content_length_hdr = request.headers.get("content-length")
        if content_length_hdr is not None:
            try:
                declared_length = int(content_length_hdr)
            except ValueError as exc:
                raise HTTPException(
                    status_code=400, detail="Invalid Content-Length header"
                ) from exc
            if declared_length < 0:
                raise HTTPException(
                    status_code=400, detail="Invalid Content-Length header"
                )
            if declared_length > max_wire_bytes:
                raise HTTPException(
                    status_code=413,
                    detail="Audio upload exceeds configured size limit",
                )

        # Bound streamed multipart bytes on the wire *after* token verification so
        # unauthenticated or oversized chunked uploads never spool arbitrarily to disk.
        received_bytes = 0
        orig_receive = request._receive

        async def bounded_receive() -> dict[str, Any]:
            nonlocal received_bytes
            message = await orig_receive()
            if message.get("type") == "http.request":
                chunk = message.get("body", b"")
                received_bytes += len(chunk)
                if received_bytes > max_wire_bytes:
                    raise _PayloadTooLargeError
            return message

        bounded_request = Request(request.scope, receive=bounded_receive)
        form = None
        try:
            try:
                form = await bounded_request.form(
                    max_files=1,
                    max_fields=8,
                )
            except _PayloadTooLargeError as exc:
                raise HTTPException(
                    status_code=413,
                    detail="Audio upload exceeds configured size limit",
                ) from exc
            except HTTPException:
                raise
            except Exception as exc:
                raise HTTPException(
                    status_code=400, detail="Malformed multipart form upload"
                ) from exc

            audio = form.get("audio")
            if not isinstance(audio, UploadFile):
                raise HTTPException(
                    status_code=422, detail="Multipart 'audio' file upload is required"
                )

            style = _sanitize_optional_field(
                form.get("style"), field_name="style", max_chars=32
            )
            app_name = _sanitize_optional_field(
                form.get("app_name"),
                field_name="app_name",
                max_chars=MAX_APP_NAME_CHARS,
            )
            emphasis = _parse_form_bool(form.get("emphasis"), default=True)
            raw_terms = form.get("preserve_terms")
            if raw_terms is not None and not isinstance(raw_terms, str):
                raise HTTPException(
                    status_code=400, detail="Invalid preserve_terms form field"
                )
            if isinstance(raw_terms, str) and len(raw_terms) > 16 * 1024:
                raise HTTPException(
                    status_code=400, detail="preserve_terms exceeds maximum length"
                )

            try:
                resolved_style = resolve_style(style, app_name, config.cleanup_style)
            except ValueError as exc:
                raise HTTPException(status_code=400, detail=str(exc)) from exc

            content_type = _sanitize_content_type(audio.content_type)
            body = await audio.read(config.max_audio_bytes + 1)
            if not body:
                raise HTTPException(status_code=400, detail="Audio upload is empty")
            if len(body) > config.max_audio_bytes:
                raise HTTPException(
                    status_code=413,
                    detail="Audio upload exceeds configured size limit",
                )
            filename = _sanitize_filename(audio.filename)
            extra_terms = sanitize_preserve_terms((raw_terms or "").split(","))
        finally:
            if form is not None:
                await form.close()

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
