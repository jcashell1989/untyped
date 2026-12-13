"""Settings parsing from an EnvironmentFile."""

from __future__ import annotations

import pytest
from untyped_gateway.config import Settings


@pytest.fixture(autouse=True)
def _clean_env(monkeypatch: pytest.MonkeyPatch) -> None:
    for name in (
        "DETERMINISTIC_CORRECTIONS",
        "MAX_AUDIO_BYTES",
        "APP_ENV",
        "CLEANUP_URL",
        "CLEANUP_BACKEND",
        "CLEANUP_MODEL",
        "CLEANUP_DISABLE_THINKING",
        "CLEANUP_TIMEOUT_SECONDS",
        "PROSODY_URL",
        "PROSODY_TIMEOUT_SECONDS",
        "PROSODY_QUESTION_THRESHOLD",
    ):
        monkeypatch.delenv(name, raising=False)


def test_json_array_value_arrives_with_inner_quotes_intact(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    # systemd only dequotes when the value opens with a quote, so an
    # EnvironmentFile line such as DETERMINISTIC_CORRECTIONS=[["i","I"]]
    # reaches the process exactly like this.
    monkeypatch.setenv("DETERMINISTIC_CORRECTIONS", '[["i","I"],["node zero","node0"]]')

    settings = Settings.from_env()

    assert settings.deterministic_corrections == (("i", "I"), ("node zero", "node0"))


def test_single_quoted_json_array_is_dequoted(monkeypatch: pytest.MonkeyPatch) -> None:
    # systemd strips a single-quote pair only when it wraps the whole value.
    monkeypatch.setenv("DETERMINISTIC_CORRECTIONS", '\'[["i","I"]]\'')

    assert Settings.from_env().deterministic_corrections == (("i", "I"),)


def test_default_is_used_when_unset() -> None:
    defaults = Settings.from_env()
    assert defaults.deterministic_corrections == (("i", "I"),)
    assert defaults.whisper_url == "http://127.0.0.1:8090/inference"


def test_malformed_json_is_rejected(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("DETERMINISTIC_CORRECTIONS", '[["i"]]')

    with pytest.raises(ValueError, match="JSON array"):
        Settings.from_env()


def test_cleanup_and_prosody_env_fields(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("CLEANUP_URL", "http://127.0.0.1:8093/v1/chat/completions")
    monkeypatch.setenv("CLEANUP_BACKEND", "openai")
    monkeypatch.setenv("CLEANUP_MODEL", "qwen3-4b")
    monkeypatch.setenv("CLEANUP_DISABLE_THINKING", "true")
    monkeypatch.setenv("CLEANUP_TIMEOUT_SECONDS", "12.5")
    monkeypatch.setenv("PROSODY_URL", "http://127.0.0.1:8092/analyze")
    monkeypatch.setenv("PROSODY_TIMEOUT_SECONDS", "4")
    monkeypatch.setenv("PROSODY_QUESTION_THRESHOLD", "0.65")

    parsed = Settings.from_env()

    assert parsed.cleanup_url == "http://127.0.0.1:8093/v1/chat/completions"
    assert parsed.cleanup_backend == "openai"
    assert parsed.cleanup_model == "qwen3-4b"
    assert parsed.cleanup_disable_thinking is True
    assert parsed.cleanup_timeout_seconds == 12.5
    assert parsed.prosody_url == "http://127.0.0.1:8092/analyze"
    assert parsed.prosody_timeout_seconds == 4.0
    assert parsed.prosody_question_threshold == 0.65


def test_invalid_question_threshold_is_rejected(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv("PROSODY_QUESTION_THRESHOLD", "1.5")

    with pytest.raises(ValueError, match="PROSODY_QUESTION_THRESHOLD"):
        Settings.from_env()


def test_validate_rejects_insecure_dev_auth_in_production_and_bad_oidc_schemes() -> (
    None
):
    with pytest.raises(ValueError, match="ALLOW_INSECURE_DEV_AUTH"):
        Settings(
            environment="production",
            oidc_issuer="https://auth.example.com",
            oidc_audience="untyped-api",
            allow_insecure_dev_auth=True,
        ).validate()

    for bad_url in (
        "http://auth.example.com",
        "file:///etc/passwd",
        "https://user:pw@auth.example.com",
    ):
        with pytest.raises(ValueError, match="OIDC_ISSUER"):
            Settings(oidc_issuer=bad_url, oidc_audience="untyped-api").validate()

    with pytest.raises(ValueError, match="OIDC_JWKS_URL"):
        Settings(
            oidc_issuer="https://auth.example.com",
            oidc_audience="untyped-api",
            oidc_jwks_url="http://remote.example.com/jwks.json",
        ).validate()

    # Loopback HTTP remains valid for local testing/tunnels.
    Settings(
        oidc_issuer="http://127.0.0.1:9000",
        oidc_audience="untyped-api",
    ).validate()
