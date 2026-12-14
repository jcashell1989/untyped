"""The JWKS gate requires public key material usable by the token verifier."""

from __future__ import annotations

import json
import os
import pathlib
import ssl
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from typing import Self

import jwks_gate
import pytest
from cryptography.hazmat.primitives.asymmetric import ec, rsa
from jwt.algorithms import ECAlgorithm, RSAAlgorithm

SERVER_ROOT = pathlib.Path(__file__).resolve().parent.parent


def public_jwk(key_type: str) -> dict[str, str]:
    """Generate a disposable public fixture; never persist private material."""
    if key_type == "RSA":
        public_key = rsa.generate_private_key(
            public_exponent=65537, key_size=2048
        ).public_key()
        document = json.loads(RSAAlgorithm.to_jwk(public_key))
        algorithm = "RS256"
    else:
        public_key = ec.generate_private_key(ec.SECP256R1()).public_key()
        document = json.loads(ECAlgorithm.to_jwk(public_key))
        algorithm = "ES256"
    return {**document, "kid": "test-key", "alg": algorithm, "use": "sig"}


class _JwksServer:
    """Loopback JWKS server; the gate is exercised over a real socket."""

    def __init__(self, document: object, status: int = 200) -> None:
        key_set = json.dumps(document).encode()
        self.discovery = False
        self.requests = 0
        server = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                server.requests += 1
                body = key_set
                if server.discovery:
                    issuer = server.url.removesuffix("/jwks.json")
                    if self.path == "/.well-known/openid-configuration":
                        body = json.dumps({"issuer": issuer, "jwks_uri": issuer + "/certs"}).encode()
                    elif self.path != "/certs":
                        self.send_error(404)
                        return
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args: object) -> None:
                pass

        self.httpd = HTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.httpd.server_port}/jwks.json"
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)

    def __enter__(self) -> Self:
        self.thread.start()
        return self

    def __exit__(self, *exc: object) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()


@pytest.fixture(params=["RSA", "EC"])
def signing_key(request: pytest.FixtureRequest) -> dict[str, str]:
    return public_jwk(request.param)


def test_accepts_usable_public_material(signing_key: dict[str, str]) -> None:
    assert jwks_gate.validate_jwk_set("fixture", {"keys": [signing_key]}) == 1


def test_accepts_a_signing_key_without_optional_alg(
    signing_key: dict[str, str],
) -> None:
    del signing_key["alg"]
    assert jwks_gate.validate_jwk_set("fixture", {"keys": [signing_key]}) == 1


@pytest.mark.parametrize("key_type", ["RSA", "EC"])
def test_rejects_metadata_without_key_material(key_type: str) -> None:
    key = {"kty": key_type, "kid": "test-key", "use": "sig"}
    with pytest.raises(jwks_gate.KeySetUnavailable):
        jwks_gate.validate_jwk_set("fixture", {"keys": [key]})


@pytest.mark.parametrize("replacement", [None, "", "!", [], 7])
def test_rejects_missing_or_malformed_components(
    signing_key: dict[str, str], replacement: object
) -> None:
    fields = ("n", "e") if signing_key["kty"] == "RSA" else ("crv", "x", "y")
    for field in fields:
        key = {**signing_key, field: replacement}
        with pytest.raises(jwks_gate.KeySetUnavailable):
            jwks_gate.validate_jwk_set("fixture", {"keys": [key]})
        key = {name: value for name, value in signing_key.items() if name != field}
        with pytest.raises(jwks_gate.KeySetUnavailable):
            jwks_gate.validate_jwk_set("fixture", {"keys": [key]})


def test_rejects_invalid_rsa_numbers() -> None:
    key = {"kty": "RSA", "kid": "test-key", "n": "AQAB", "e": "AQAB"}
    with pytest.raises(jwks_gate.KeySetUnavailable):
        jwks_gate.validate_jwk_set("fixture", {"keys": [key]})


def test_rejects_ec_coordinates_not_on_the_curve() -> None:
    key = {**public_jwk("EC"), "x": "AA" * 22, "y": "AA" * 22}
    with pytest.raises(jwks_gate.KeySetUnavailable):
        jwks_gate.validate_jwk_set("fixture", {"keys": [key]})


def test_rejects_algorithm_mismatched_to_key_type(signing_key: dict[str, str]) -> None:
    signing_key["alg"] = "ES256" if signing_key["kty"] == "RSA" else "RS256"
    with pytest.raises(jwks_gate.KeySetUnavailable):
        jwks_gate.validate_jwk_set("fixture", {"keys": [signing_key]})


def test_counts_only_keys_with_usable_material(signing_key: dict[str, str]) -> None:
    metadata = {"kty": signing_key["kty"], "kid": "metadata-only"}
    assert jwks_gate.validate_jwk_set("fixture", {"keys": [metadata, signing_key]}) == 1


KEY = public_jwk("RSA")


def test_jwks_gate_accepts_a_published_signing_key() -> None:
    with _JwksServer({"keys": [KEY]}) as server:
        assert jwks_gate.check(server.url) == 1


def test_jwks_gate_fails_when_the_endpoint_answers_with_an_error() -> None:
    with _JwksServer({"keys": [KEY]}, status=503) as server:
        with pytest.raises(jwks_gate.KeySetUnavailable, match="fetch failed"):
            jwks_gate.check(server.url)
        assert server.requests == 1


def test_jwks_gate_fails_when_nothing_listens() -> None:
    with pytest.raises(jwks_gate.KeySetUnavailable, match="fetch failed"):
        jwks_gate.check("http://127.0.0.1:1/jwks.json")


@pytest.mark.parametrize(
    "document",
    [
        {"keys": []},
        {"keys": [{"kty": "RSA", "kid": "metadata-only", "alg": "RS256"}]},
        {"keys": [{"kty": "RSA", "alg": "RS256"}]},
        {"keys": [{**KEY, "use": "enc"}]},
        {"keys": [{**KEY, "kty": "oct"}]},
        ["not", "an", "object"],
    ],
)
def test_jwks_gate_rejects_an_unusable_key_set(document: object) -> None:
    with _JwksServer(document) as server, pytest.raises(jwks_gate.KeySetUnavailable):
        jwks_gate.check(server.url)


def test_jwks_gate_command_reports_an_unavailable_endpoint(
    tmp_path: pathlib.Path,
) -> None:
    env_file = tmp_path / "gateway.env"
    env_file.write_text("OIDC_ISSUER=http://127.0.0.1:1\n")
    env = {k: v for k, v in os.environ.items() if not k.startswith("OIDC_")}
    result = subprocess.run(
        [
            sys.executable,
            str(SERVER_ROOT / "tests/jwks_gate.py"),
            "--env-file",
            str(env_file),
        ],
        capture_output=True,
        text=True,
        env={**env, "PYTHONPATH": os.pathsep.join([str(SERVER_ROOT), *sys.path])},
        check=False,
    )
    assert result.returncode == 1
    assert "jwks-gate: FAIL" in result.stderr
    assert "OIDC key URL resolution failed" in result.stderr
    assert "Traceback" not in result.stderr


def test_jwks_gate_tls_context_verifies_strictly() -> None:
    context = jwks_gate._tls_context()
    assert context.verify_mode is ssl.CERT_REQUIRED
    assert context.check_hostname is True
    assert context.verify_flags & ssl.VERIFY_X509_STRICT


@pytest.mark.parametrize(
    "bad_url",
    [
        "file:///etc/passwd",
        "ftp://auth.example.com/jwks.json",
        "http://auth.example.com/jwks.json",
        "https://user:secret@auth.example.com/jwks.json",
    ],
)
def test_jwks_gate_rejects_unsafe_url_schemes(bad_url: str) -> None:
    with pytest.raises(jwks_gate.KeySetUnavailable):
        jwks_gate.fetch_jwks(bad_url)


def test_gate_discovers_nonstandard_key_endpoint(monkeypatch: pytest.MonkeyPatch) -> None:
    with _JwksServer({"keys": [public_jwk("RSA")]}) as server:
        server.discovery = True
        monkeypatch.setenv("OIDC_ISSUER", server.url.removesuffix("/jwks.json"))
        monkeypatch.setenv("OIDC_AUDIENCE", "untyped-api")
        monkeypatch.delenv("OIDC_JWKS_URL", raising=False)
        assert jwks_gate.main([]) == 0
        assert server.requests == 2

        monkeypatch.setenv("OIDC_JWKS_URL", server.url.replace("/jwks.json", "/certs"))
        assert jwks_gate.main([]) == 0
        assert server.requests == 3
