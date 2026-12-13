"""Authentication tests: token verdicts stay distinct from key-set outages."""

from __future__ import annotations

import json
import threading
from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler, HTTPServer
from typing import Any, Self

import jwt
import pytest
from cryptography.hazmat.primitives.asymmetric import rsa
from fastapi import HTTPException
from jwt.algorithms import RSAAlgorithm
from untyped_gateway.auth import TokenVerifier
from untyped_gateway.config import Settings

ISSUER = "https://auth.test"
AUDIENCE = "untyped-api"


def _key() -> tuple[Any, dict[str, Any]]:
    private_key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    jwk = json.loads(RSAAlgorithm.to_jwk(private_key.public_key()))
    jwk.update({"kid": "test-key", "use": "sig", "alg": "RS256"})
    return private_key, jwk


class _JwksServer:
    """Serves the key set, with a switch to simulate an outage."""

    def __init__(self, jwk: dict[str, Any]) -> None:
        self.jwk = jwk
        self.healthy = True
        self.requests = 0
        server = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                server.requests += 1
                if not server.healthy:
                    self.send_response(503)
                    self.end_headers()
                    return
                body = json.dumps({"keys": [server.jwk]}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args: object) -> None:
                pass

        self._httpd = HTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self._httpd.server_port}/jwks.json"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)

    def __enter__(self) -> Self:
        self._thread.start()
        return self

    def __exit__(self, *exc: object) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=5)


@pytest.fixture
def jwks() -> Iterator[tuple[Any, _JwksServer]]:
    private_key, jwk = _key()
    with _JwksServer(jwk) as server:
        yield private_key, server


def _settings(url: str) -> Settings:
    return Settings(
        oidc_issuer=ISSUER,
        oidc_audience=AUDIENCE,
        oidc_jwks_url=url,
    )


def _token(private_key: Any, **overrides: Any) -> str:
    claims: dict[str, Any] = {
        "sub": "alice",
        "iss": ISSUER,
        "aud": AUDIENCE,
        "iat": 1_700_000_000,
        "exp": 4_000_000_000,
    }
    claims.update(overrides)
    return jwt.encode(
        claims, private_key, algorithm="RS256", headers={"kid": "test-key"}
    )


def test_valid_token_returns_claims(jwks: tuple[Any, _JwksServer]) -> None:
    private_key, server = jwks
    claims = TokenVerifier(_settings(server.url)).verify(_token(private_key))
    assert claims["sub"] == "alice"


@pytest.mark.parametrize(
    "overrides",
    [
        {"aud": "some-other-api"},
        {"iss": "https://elsewhere.test"},
        {"exp": 1},
        {"sub": ""},
    ],
)
def test_wrong_claims_are_401(
    jwks: tuple[Any, _JwksServer], overrides: dict[str, Any]
) -> None:
    private_key, server = jwks
    with pytest.raises(HTTPException) as raised:
        TokenVerifier(_settings(server.url)).verify(_token(private_key, **overrides))
    assert raised.value.status_code == 401


def test_foreign_signature_is_401(jwks: tuple[Any, _JwksServer]) -> None:
    _private_key, server = jwks
    other_key, _ = _key()
    with pytest.raises(HTTPException) as raised:
        TokenVerifier(_settings(server.url)).verify(_token(other_key))
    assert raised.value.status_code == 401


def test_cold_start_during_outage_is_503_and_recovers_on_next_request(
    jwks: tuple[Any, _JwksServer],
) -> None:
    """A restarted service during a JWKS blip must self-heal, not latch 401."""
    private_key, server = jwks
    server.healthy = False
    verifier = TokenVerifier(_settings(server.url))
    with pytest.raises(HTTPException) as raised:
        verifier.verify(_token(private_key))
    assert raised.value.status_code == 503

    server.healthy = True
    assert verifier.verify(_token(private_key))["sub"] == "alice"


def test_key_id_absent_from_key_set_is_401(jwks: tuple[Any, _JwksServer]) -> None:
    """A key the issuer does not publish is a token verdict, not an outage."""
    private_key, server = jwks
    token = jwt.encode(
        {
            "sub": "alice",
            "iss": ISSUER,
            "aud": AUDIENCE,
            "iat": 1_700_000_000,
            "exp": 4_000_000_000,
        },
        private_key,
        algorithm="RS256",
        headers={"kid": "unpublished-key"},
    )
    verifier = TokenVerifier(_settings(server.url))
    with pytest.raises(HTTPException) as raised:
        verifier.verify(token)
    assert raised.value.status_code == 401


def test_rejects_oversized_tokens_and_insecure_jwks_urls(
    jwks: tuple[Any, _JwksServer],
) -> None:
    private_key, server = jwks
    verifier = TokenVerifier(_settings(server.url))
    with pytest.raises(HTTPException) as oversized:
        verifier.verify("a" * (20 * 1024))
    assert oversized.value.status_code == 401

    bad_scheme_verifier = TokenVerifier(_settings("file:///etc/passwd"))
    with pytest.raises(HTTPException) as bad_scheme:
        bad_scheme_verifier.verify(_token(private_key))
    assert bad_scheme.value.status_code == 503

    cleartext_verifier = TokenVerifier(_settings("http://remote.example.com/jwks.json"))
    with pytest.raises(HTTPException) as cleartext:
        cleartext_verifier.verify(_token(private_key))
    assert cleartext.value.status_code == 503
