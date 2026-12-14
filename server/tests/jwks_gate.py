#!/usr/bin/env python3
"""Prove the gateway can fetch and use its OIDC key set.

A malformed token returning 401 says nothing about key-set availability: PyJWT
rejects an unpublished key ID without any network use, and it skips the fetch
entirely while its cache is warm. This probe fetches the key set the gateway is
configured with, using the gateway's own ``Settings`` and public-key parsers:

- the URL comes from the same code path the request path uses;
- the fetch is bounded (10 s) and TLS-verified (default CA store, hostname
  check: ``VERIFY_X509_STRICT`` is enabled so a mis-issued chain fails);
- the response must parse as a JWK set carrying at least one RS256 or ES256
  signing key with a key ID and public material the token verifier can parse.

Exit 0 only when all of that holds. The message names the URL and the reason,
never a key, a token or any other secret. Runs both as a deploy gate and as a
test helper:

    python3 server/tests/jwks_gate.py --env-file /etc/untyped-gateway.env
    check("https://auth.test/jwks.json")
"""

from __future__ import annotations

import argparse
import json
import os
import ssl
import sys
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Mapping

from jwt.algorithms import ECAlgorithm, RSAAlgorithm
from jwt.exceptions import InvalidKeyError

TIMEOUT_SECONDS = 10
_LOOPBACK_HOSTS = frozenset({"127.0.0.1", "localhost", "::1"})


class KeySetUnavailable(RuntimeError):
    """The configured key set could not be fetched or is not usable."""


def _validate_jwks_url(url: str) -> None:
    parsed = urllib.parse.urlsplit(url.strip())
    scheme = parsed.scheme.lower()
    host = (parsed.hostname or "").lower()
    if scheme not in {"https", "http"} or not host:
        raise KeySetUnavailable(
            f"{url}: unsupported URL scheme (expected https:// or loopback http://)"
        )
    if parsed.username is not None or parsed.password is not None:
        raise KeySetUnavailable(f"{url}: embedded userinfo credentials are not allowed")
    if scheme == "http" and host not in _LOOPBACK_HOSTS:
        raise KeySetUnavailable(
            f"{url}: cleartext http:// is only permitted for loopback hosts"
        )


def _tls_context() -> ssl.SSLContext:
    context = ssl.create_default_context()
    # A JWKS fetch decides every request's authentication; a chain that fails
    # strict validation must not be accepted, even where the local store would.
    context.verify_flags |= ssl.VERIFY_X509_STRICT
    return context


def fetch_jwks(url: str) -> dict[str, object]:
    """Fetch ``url`` and require a JSON object using urllib redirect handling."""
    _validate_jwks_url(url)
    request = urllib.request.Request(url, headers={"Accept": "application/json"})
    # The HTTPS handler verifies TLS as configured, including redirects.
    opener = urllib.request.build_opener(
        urllib.request.HTTPSHandler(context=_tls_context())
    )
    try:
        with opener.open(request, timeout=TIMEOUT_SECONDS) as response:
            body = response.read()
    except (urllib.error.URLError, OSError) as error:
        raise KeySetUnavailable(f"{url}: fetch failed: {error}") from error
    try:
        document = json.loads(body)
    except ValueError as error:
        raise KeySetUnavailable(f"{url}: body is not JSON") from error
    if not isinstance(document, dict):
        raise KeySetUnavailable(f"{url}: body is not a JSON object")
    return document


def _usable_signing_key(key: object) -> bool:
    """Parse public material with the same library used to verify tokens."""
    if not isinstance(key, dict):
        return False
    if not isinstance(key.get("kid"), str) or not key["kid"]:
        return False
    if key.get("use", "sig") != "sig":
        return False
    if key.get("kty") == "RSA":
        fields, algorithm, parser = ("n", "e"), "RS256", RSAAlgorithm
    elif key.get("kty") == "EC" and key.get("crv") == "P-256":
        fields, algorithm, parser = ("crv", "x", "y"), "ES256", ECAlgorithm
    else:
        return False
    if key.get("alg") not in (None, algorithm):
        return False
    if any(not isinstance(key.get(field), str) or not key[field] for field in fields):
        return False
    try:
        # Parse only public components: presence alone cannot prove the numbers
        # form a valid RSA key or that EC coordinates lie on the named curve.
        parser.from_jwk({"kty": key["kty"], **{field: key[field] for field in fields}})
    except (InvalidKeyError, ValueError, TypeError):
        return False
    return True


def validate_jwk_set(url: str, document: Mapping[str, object]) -> int:
    """Require a usable signing key; return how many the set publishes."""
    keys = document.get("keys")
    if not isinstance(keys, list):
        raise KeySetUnavailable(f"{url}: no 'keys' array")
    usable = [key for key in keys if _usable_signing_key(key)]
    if not usable:
        raise KeySetUnavailable(
            f"{url}: no usable RS256/ES256 signing key with a key ID and public material"
        )
    return len(usable)


def check(url: str) -> int:
    """Validate the key set at ``url``; raise KeySetUnavailable if unusable."""
    return validate_jwk_set(url, fetch_jwks(url))


def jwks_url_from_settings(env_file: str | None) -> str:
    """Resolve the gateway's key-set URL through the gateway's own Settings."""
    if env_file:
        with open(env_file, encoding="utf-8") as handle:
            for line in handle:
                name, sep, value = line.strip().partition("=")
                if sep and name and not name.startswith("#"):
                    os.environ.setdefault(name, value)
    if __name__ == "__main__":
        sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    from fastapi import HTTPException
    from untyped_gateway.auth import TokenVerifier
    from untyped_gateway.config import Settings

    settings = Settings.from_env()
    if not settings.oidc_issuer:
        raise KeySetUnavailable("OIDC_ISSUER is not configured")
    try:
        return TokenVerifier(settings).resolve_jwks_url()
    except HTTPException as error:
        raise KeySetUnavailable(f"OIDC key URL resolution failed: {error.detail}") from error


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--env-file", help="gateway EnvironmentFile to read")
    parser.add_argument("--url", help="key-set URL (default: gateway Settings)")
    args = parser.parse_args(argv)
    try:
        url = args.url or jwks_url_from_settings(args.env_file)
        count = check(url)
    except KeySetUnavailable as error:
        print(f"jwks-gate: FAIL: {error}", file=sys.stderr)
        return 1
    print(f"jwks-gate: OK: {url} published {count} usable signing key(s)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
