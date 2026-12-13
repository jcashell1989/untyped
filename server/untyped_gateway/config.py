"""Environment-backed configuration with secure production defaults."""

from __future__ import annotations

import json
import os
from dataclasses import dataclass
from urllib.parse import urlsplit

_LOOPBACK_HOSTS = frozenset({"127.0.0.1", "localhost", "::1"})


def validate_auth_url(url: str, *, field_name: str = "URL") -> str:
    """Require HTTPS for OIDC/JWKS endpoints, allowing HTTP only on loopback."""
    parsed = urlsplit(url.strip())
    scheme = parsed.scheme.lower()
    host = (parsed.hostname or "").lower()
    if scheme not in {"https", "http"} or not host:
        raise ValueError(
            f"{field_name} must be an https:// (or loopback http://) URL, got {url!r}"
        )
    if parsed.username is not None or parsed.password is not None:
        raise ValueError(f"{field_name} must not embed userinfo credentials")
    if scheme == "http" and host not in _LOOPBACK_HOSTS:
        raise ValueError(
            f"{field_name} must use https:// for non-loopback hosts, got {url!r}"
        )
    return url.strip()


def _bool_env(name: str, default: bool = False) -> bool:
    value = os.getenv(name)
    if value is None:
        return default
    return value.strip().lower() in {"1", "true", "yes", "on"}


def _json_env(name: str, default: str):
    """Parse a JSON environment value as systemd's EnvironmentFile delivers it.

    systemd strips quotes only when the value opens with a quote and its closing
    quote is the final character; otherwise the value arrives verbatim. A JSON
    array starts with '[' and ends with ']', so EnvironmentFile keeps its inner
    double quotes and json.loads receives [["i"...]. Removing one enclosing
    quote pair reproduces systemd's dequoting. A value that still does not parse
    is a real configuration error.
    """
    raw = os.getenv(name, default).strip()
    if (
        len(raw) >= 4
        and raw[0] in "\"'"
        and raw[0] == raw[-1]
        and raw[1] != raw[0]
        and raw[-2] != raw[0]
    ):
        raw = raw[1:-1]
    return json.loads(raw)


@dataclass(frozen=True, slots=True)
class Settings:
    environment: str = "production"
    oidc_issuer: str | None = None
    oidc_audience: str | None = None
    oidc_jwks_url: str | None = None
    allow_insecure_dev_auth: bool = False
    whisper_url: str = "http://127.0.0.1:8080/inference"
    cleanup_url: str | None = None
    cleanup_style: str = "general"
    cleanup_backend: str = "diffusion"
    cleanup_model: str = "qwen3-4b"
    cleanup_language: str = "en"
    cleanup_disable_thinking: bool = True
    cleanup_handles_emphasis: bool = False
    cleanup_timeout_seconds: float = 15.0
    cleanup_preserve_terms: tuple[str, ...] = ()
    prosody_url: str | None = None
    prosody_timeout_seconds: float = 5.0
    prosody_question_threshold: float = 0.6
    capture_dir: str | None = None
    capture_max_clips: int = 250
    max_audio_bytes: int = 25 * 1024 * 1024
    request_timeout_seconds: float = 90.0
    deterministic_corrections: tuple[tuple[str, str], ...] = (("i", "I"),)

    @classmethod
    def from_env(cls) -> Settings:
        corrections_value = _json_env("DETERMINISTIC_CORRECTIONS", '[["i","I"]]')
        if not isinstance(corrections_value, list) or any(
            not isinstance(item, list)
            or len(item) != 2
            or not all(isinstance(part, str) and part for part in item)
            for item in corrections_value
        ):
            raise ValueError(
                "DETERMINISTIC_CORRECTIONS must be a JSON array of [source, target] pairs"
            )

        maximum = int(os.getenv("MAX_AUDIO_BYTES", str(25 * 1024 * 1024)))
        timeout = float(os.getenv("REQUEST_TIMEOUT_SECONDS", "90"))
        cleanup_timeout = float(os.getenv("CLEANUP_TIMEOUT_SECONDS", "15"))
        prosody_timeout = float(os.getenv("PROSODY_TIMEOUT_SECONDS", "5"))
        question_threshold = float(os.getenv("PROSODY_QUESTION_THRESHOLD", "0.6"))
        capture_max_clips = int(os.getenv("CAPTURE_MAX_CLIPS", "250"))
        if (
            maximum <= 0
            or timeout <= 0
            or cleanup_timeout <= 0
            or prosody_timeout <= 0
            or capture_max_clips <= 0
        ):
            raise ValueError(
                "MAX_AUDIO_BYTES, CAPTURE_MAX_CLIPS, and timeout settings must be positive"
            )
        if not 0.0 <= question_threshold <= 1.0:
            raise ValueError("PROSODY_QUESTION_THRESHOLD must be between 0.0 and 1.0")

        issuer = os.getenv("OIDC_ISSUER")
        return cls(
            environment=os.getenv("APP_ENV", "production").lower(),
            oidc_issuer=issuer.rstrip("/") if issuer else None,
            oidc_audience=os.getenv("OIDC_AUDIENCE"),
            oidc_jwks_url=os.getenv("OIDC_JWKS_URL"),
            allow_insecure_dev_auth=_bool_env("ALLOW_INSECURE_DEV_AUTH"),
            whisper_url=os.getenv("WHISPER_URL", "http://127.0.0.1:8080/inference"),
            cleanup_url=os.getenv("CLEANUP_URL") or None,
            cleanup_style=os.getenv("CLEANUP_STYLE", "general"),
            cleanup_backend=os.getenv("CLEANUP_BACKEND", "diffusion"),
            cleanup_model=os.getenv("CLEANUP_MODEL", "qwen3-4b"),
            cleanup_language=os.getenv("CLEANUP_LANGUAGE", "en"),
            cleanup_disable_thinking=_bool_env("CLEANUP_DISABLE_THINKING", True),
            cleanup_handles_emphasis=_bool_env("CLEANUP_HANDLES_EMPHASIS", False),
            cleanup_timeout_seconds=cleanup_timeout,
            cleanup_preserve_terms=tuple(
                filter(
                    None,
                    (
                        item.strip()
                        for item in os.getenv("CLEANUP_PRESERVE_TERMS", "").split(",")
                    ),
                )
            ),
            prosody_url=os.getenv("PROSODY_URL") or None,
            prosody_timeout_seconds=prosody_timeout,
            prosody_question_threshold=question_threshold,
            capture_dir=os.getenv("CAPTURE_DIR") or None,
            capture_max_clips=capture_max_clips,
            max_audio_bytes=maximum,
            request_timeout_seconds=timeout,
            deterministic_corrections=tuple(
                (item[0], item[1]) for item in corrections_value
            ),
        )

    def validate(self) -> None:
        if self.allow_insecure_dev_auth and self.environment not in {
            "development",
            "test",
        }:
            raise ValueError(
                "ALLOW_INSECURE_DEV_AUTH cannot be enabled outside development or test"
            )
        dev_bypass = self.allow_insecure_dev_auth and self.environment in {
            "development",
            "test",
        }
        if not dev_bypass:
            if not self.oidc_issuer or not self.oidc_audience:
                raise ValueError(
                    "OIDC_ISSUER and OIDC_AUDIENCE are required unless explicit dev auth is enabled"
                )
            validate_auth_url(self.oidc_issuer, field_name="OIDC_ISSUER")
            validate_auth_url(self.jwks_url, field_name="OIDC_JWKS_URL")

    @property
    def jwks_url(self) -> str:
        return self.oidc_jwks_url or f"{self.oidc_issuer}/jwks.json"
