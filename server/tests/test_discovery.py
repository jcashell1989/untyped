"""OIDC signing-key discovery tests: non-default jwks_uri, overrides, and recovery."""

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

AUDIENCE = "untyped-api"


def _key(kid: str = "disc-key") -> tuple[Any, dict[str, Any]]:
    private_key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    jwk = json.loads(RSAAlgorithm.to_jwk(private_key.public_key()))
    jwk.update({"kid": kid, "use": "sig", "alg": "RS256"})
    return private_key, jwk


class _OidcIssuerServer:
    """Serves OIDC discovery and a configurable JWKS path."""

    def __init__(self, jwk: dict[str, Any], *, jwks_path: str = "/protocol/openid-connect/certs") -> None:
        self.jwk = jwk
        self.jwks_path = jwks_path
        self.discovery_status = 200
        self.jwks_status = 200
        self.advertised_issuer: str | None = None
        self.advertised_jwks_uri: str | None = None
        self.discovery_requests = 0
        self.jwks_requests = 0
        server = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                if self.path == "/.well-known/openid-configuration":
                    server.discovery_requests += 1
                    if server.discovery_status != 200:
                        self.send_response(server.discovery_status)
                        self.end_headers()
                        return
                    jwks_uri = (
                        server.advertised_jwks_uri
                        if server.advertised_jwks_uri is not None
                        else f"{server.issuer}{server.jwks_path}"
                    )
                    issuer_val = (
                        server.advertised_issuer
                        if server.advertised_issuer is not None
                        else server.issuer
                    )
                    body = json.dumps(
                        {"issuer": issuer_val, "jwks_uri": jwks_uri}
                    ).encode()
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return

                if self.path == server.jwks_path or self.path == "/jwks.json":
                    if self.path != server.jwks_path:
                        self.send_response(404)
                        self.end_headers()
                        return
                    server.jwks_requests += 1
                    if server.jwks_status != 200:
                        self.send_response(server.jwks_status)
                        self.end_headers()
                        return
                    body = json.dumps({"keys": [server.jwk]}).encode()
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return

                self.send_response(404)
                self.end_headers()

            def log_message(self, *args: object) -> None:
                pass

        self._httpd = HTTPServer(("127.0.0.1", 0), Handler)
        self.issuer = f"http://127.0.0.1:{self._httpd.server_port}"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)

    def __enter__(self) -> Self:
        self._thread.start()
        return self

    def __exit__(self, *exc: object) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=5)


@pytest.fixture
def issuer_server() -> Iterator[tuple[Any, _OidcIssuerServer]]:
    private_key, jwk = _key()
    with _OidcIssuerServer(jwk) as server:
        yield private_key, server


def _token(private_key: Any, issuer: str, **overrides: Any) -> str:
    claims: dict[str, Any] = {
        "sub": "alice",
        "iss": issuer,
        "aud": AUDIENCE,
        "iat": 1_700_000_000,
        "exp": 4_000_000_000,
    }
    claims.update(overrides)
    return jwt.encode(
        claims, private_key, algorithm="RS256", headers={"kid": "disc-key"}
    )


def test_discovers_non_default_jwks_uri_and_verifies_token(
    issuer_server: tuple[Any, _OidcIssuerServer],
) -> None:
    private_key, server = issuer_server
    verifier = TokenVerifier(
        Settings(oidc_issuer=server.issuer, oidc_audience=AUDIENCE)
    )

    claims = verifier.verify(_token(private_key, server.issuer))
    assert claims["sub"] == "alice"
    assert server.discovery_requests == 1
    assert server.jwks_requests == 1

    # Invalid signature against the discovered JWKS is still 401.
    other_key, _ = _key()
    with pytest.raises(HTTPException) as raised:
        verifier.verify(_token(other_key, server.issuer))
    assert raised.value.status_code == 401


def test_explicit_oidc_jwks_url_skips_discovery(
    issuer_server: tuple[Any, _OidcIssuerServer],
) -> None:
    private_key, server = issuer_server
    server.discovery_status = 500
    verifier = TokenVerifier(
        Settings(
            oidc_issuer=server.issuer,
            oidc_audience=AUDIENCE,
            oidc_jwks_url=f"{server.issuer}{server.jwks_path}",
        )
    )

    claims = verifier.verify(_token(private_key, server.issuer))
    assert claims["sub"] == "alice"
    assert server.discovery_requests == 0
    assert server.jwks_requests == 1


def test_discovery_outage_returns_503_and_self_heals(
    issuer_server: tuple[Any, _OidcIssuerServer],
) -> None:
    private_key, server = issuer_server
    server.discovery_status = 503
    verifier = TokenVerifier(
        Settings(oidc_issuer=server.issuer, oidc_audience=AUDIENCE)
    )

    with pytest.raises(HTTPException) as raised:
        verifier.verify(_token(private_key, server.issuer))
    assert raised.value.status_code == 503

    server.discovery_status = 200
    assert verifier.verify(_token(private_key, server.issuer))["sub"] == "alice"


def test_discovery_404_falls_back_to_conventional_jwks_path() -> None:
    private_key, jwk = _key()
    with _OidcIssuerServer(jwk, jwks_path="/jwks.json") as server:
        server.discovery_status = 404
        verifier = TokenVerifier(
            Settings(oidc_issuer=server.issuer, oidc_audience=AUDIENCE)
        )
        assert verifier.verify(_token(private_key, server.issuer))["sub"] == "alice"
        assert server.discovery_requests == 1
        assert server.jwks_requests == 1


def test_discovery_rejects_non_https_remote_jwks_uri(
    issuer_server: tuple[Any, _OidcIssuerServer],
) -> None:
    private_key, server = issuer_server
    server.advertised_jwks_uri = "http://remote.example.com/certs"
    verifier = TokenVerifier(
        Settings(oidc_issuer=server.issuer, oidc_audience=AUDIENCE)
    )

    with pytest.raises(HTTPException) as raised:
        verifier.verify(_token(private_key, server.issuer))
    assert raised.value.status_code == 503


def test_discovery_rejects_mismatched_issuer_and_cross_origin_jwks_uri(
    issuer_server: tuple[Any, _OidcIssuerServer],
) -> None:
    from untyped_gateway.auth import _validate_discovered_jwks_url

    private_key, server = issuer_server
    server.advertised_issuer = "https://wrong-issuer.example.com"
    verifier = TokenVerifier(
        Settings(oidc_issuer=server.issuer, oidc_audience=AUDIENCE)
    )

    with pytest.raises(HTTPException) as raised:
        verifier.verify(_token(private_key, server.issuer))
    assert raised.value.status_code == 503

    # Trailing-slash issuer mismatch must also fail discovery consistently with JWT iss validation.
    server.advertised_issuer = f"{server.issuer}/"
    with pytest.raises(HTTPException) as raised:
        verifier.verify(_token(private_key, server.issuer))
    assert raised.value.status_code == 503

    # Remote HTTPS issuer must not allow discovery to redirect to loopback or another origin.
    for bad_jwks in (
        "http://127.0.0.1:8090/jwks.json",
        "https://127.0.0.1/jwks.json",
        "https://other-host.example.com/jwks.json",
    ):
        with pytest.raises(ValueError):
            _validate_discovered_jwks_url("https://auth.example.com", bad_jwks)

    # Same-origin HTTPS jwks_uri passes.
    assert (
        _validate_discovered_jwks_url(
            "https://auth.example.com/realms/main",
            "https://auth.example.com/realms/main/protocol/openid-connect/certs",
        )
        == "https://auth.example.com/realms/main/protocol/openid-connect/certs"
    )


def test_corrected_discovery_document_recovers_without_restart(
    issuer_server: tuple[Any, _OidcIssuerServer],
) -> None:
    private_key, server = issuer_server
    server.advertised_jwks_uri = ""
    verifier = TokenVerifier(Settings(oidc_issuer=server.issuer, oidc_audience=AUDIENCE))
    token = _token(private_key, server.issuer)

    with pytest.raises(HTTPException) as raised:
        verifier.verify(token)
    assert raised.value.status_code == 503
    assert server.jwks_requests == 0

    server.advertised_jwks_uri = None
    assert verifier.verify(token)["sub"] == "alice"
    assert server.discovery_requests == 2
    assert server.jwks_requests == 1
