"""OIDC access-token validation for public desktop clients using PKCE.

Verification distinguishes two failures that used to collapse into one 401:

- a token the key set cannot validate (bad signature, wrong audience/issuer,
  expired claim) -> 401;
- a key set that cannot be fetched at all -> 503, and the cached key set is
  dropped so the next request refetches.

A restarted gateway therefore recovers on the next request on its own: the
first request after a cold start either succeeds or answers 503, never a
misleading 401, and nothing about a transient JWKS outage is cached.
"""

from __future__ import annotations

import time
from typing import Any
from urllib.parse import urlsplit

import httpx
import jwt
from fastapi import HTTPException, Request
from jwt import PyJWKClient
from jwt.exceptions import PyJWKClientConnectionError

from .config import Settings, validate_auth_url

CLOCK_LEEWAY_SECONDS = 30
ALLOWED_JWT_ALGORITHMS = ("RS256", "ES256")
MAX_BEARER_TOKEN_LENGTH = 16 * 1024
DISCOVERY_CACHE_SECONDS = 300.0
DISCOVERY_TIMEOUT_SECONDS = 10.0
_LOOPBACK_HOSTS = frozenset({"127.0.0.1", "localhost", "::1"})


def _normalized_port(scheme: str, port: int | None) -> int | None:
    if port is not None:
        return port
    if scheme == "https":
        return 443
    if scheme == "http":
        return 80
    return None


def _validate_discovered_jwks_url(issuer_url: str, jwks_uri: str) -> str:
    """Validate a discovered jwks_uri against the configured issuer origin.

    Operators with legitimate separate signing-key hosts should configure
    OIDC_JWKS_URL explicitly instead of relying on cross-origin discovery.
    """
    validated = validate_auth_url(jwks_uri, field_name="OIDC_JWKS_URL")
    issuer_parts = urlsplit(issuer_url.strip())
    jwks_parts = urlsplit(validated)

    issuer_scheme = issuer_parts.scheme.lower()
    jwks_scheme = jwks_parts.scheme.lower()
    issuer_host = (issuer_parts.hostname or "").lower()
    jwks_host = (jwks_parts.hostname or "").lower()
    issuer_is_loopback = issuer_host in _LOOPBACK_HOSTS

    if not issuer_is_loopback:
        if jwks_scheme != "https":
            raise ValueError("Discovered jwks_uri must use https:// for non-loopback issuers")
        if jwks_host in _LOOPBACK_HOSTS:
            raise ValueError("Discovered jwks_uri must not target loopback for non-loopback issuers")

    if (
        jwks_scheme != issuer_scheme
        or jwks_host != issuer_host
        or _normalized_port(jwks_scheme, jwks_parts.port)
        != _normalized_port(issuer_scheme, issuer_parts.port)
    ):
        raise ValueError(
            "Discovered jwks_uri must match the configured OIDC_ISSUER origin "
            "(set OIDC_JWKS_URL explicitly for separate key hosts)"
        )
    return validated


class TokenVerifier:
    def __init__(self, settings: Settings) -> None:
        self.settings = settings
        self._jwks_client: PyJWKClient | None = None
        self._last_jwks_url: str | None = None
        self._discovered_jwks_url: str | None = None
        self._discovered_at: float = 0.0

    def _discover_jwks_url(self) -> str:
        issuer = self.settings.oidc_issuer
        assert issuer is not None
        now = time.monotonic()
        if (
            self._discovered_jwks_url is not None
            and (now - self._discovered_at) < DISCOVERY_CACHE_SECONDS
        ):
            return self._discovered_jwks_url

        discovery_url = f"{issuer.rstrip('/')}/.well-known/openid-configuration"
        try:
            response = httpx.get(
                discovery_url,
                timeout=DISCOVERY_TIMEOUT_SECONDS,
                follow_redirects=False,
            )
        except httpx.HTTPError as exc:
            self._drop_cached_keys()
            raise HTTPException(
                status_code=503, detail="Authentication service unavailable"
            ) from exc

        if response.status_code == 404:
            # Issuers that omit discovery may still expose the conventional /jwks.json path.
            fallback = f"{issuer.rstrip('/')}/jwks.json"
            self._discovered_jwks_url = fallback
            self._discovered_at = now
            return fallback

        if response.status_code >= 500:
            self._drop_cached_keys()
            raise HTTPException(
                status_code=503, detail="Authentication service unavailable"
            )

        if response.status_code != 200:
            self._drop_cached_keys()
            raise HTTPException(
                status_code=503, detail="OIDC authentication is misconfigured"
            )

        try:
            payload = response.json()
        except ValueError as exc:
            self._drop_cached_keys()
            raise HTTPException(
                status_code=503, detail="OIDC authentication is misconfigured"
            ) from exc

        if not isinstance(payload, dict):
            self._drop_cached_keys()
            raise HTTPException(
                status_code=503, detail="OIDC authentication is misconfigured"
            )

        # OpenID Connect Discovery 1.0 §4.3: returned issuer must match configured issuer.
        discovered_issuer = payload.get("issuer")
        if (
            not isinstance(discovered_issuer, str)
            or not discovered_issuer.strip()
            or discovered_issuer.rstrip("/") != issuer.rstrip("/")
        ):
            self._drop_cached_keys()
            raise HTTPException(
                status_code=503, detail="OIDC authentication is misconfigured"
            )

        jwks_uri = payload.get("jwks_uri")
        if not isinstance(jwks_uri, str) or not jwks_uri.strip():
            self._drop_cached_keys()
            raise HTTPException(
                status_code=503, detail="OIDC authentication is misconfigured"
            )

        try:
            validated = _validate_discovered_jwks_url(issuer, jwks_uri)
        except ValueError as exc:
            self._drop_cached_keys()
            raise HTTPException(
                status_code=503, detail="OIDC authentication is misconfigured"
            ) from exc

        self._discovered_jwks_url = validated
        self._discovered_at = now
        return validated

    def _resolve_jwks_url(self) -> str:
        try:
            if self.settings.oidc_issuer:
                validate_auth_url(self.settings.oidc_issuer, field_name="OIDC_ISSUER")
            if self.settings.oidc_jwks_url:
                return validate_auth_url(
                    self.settings.oidc_jwks_url, field_name="OIDC_JWKS_URL"
                )
        except ValueError as exc:
            raise HTTPException(
                status_code=503, detail="OIDC authentication is misconfigured"
            ) from exc
        return self._discover_jwks_url()

    def _client(self) -> PyJWKClient:
        url = self._resolve_jwks_url()
        if self._jwks_client is None or self._last_jwks_url != url:
            self._jwks_client = PyJWKClient(
                url,
                cache_jwk_set=True,
                lifespan=300,
                # Explicit timeout so a hung OIDC provider cannot stall requests.
                timeout=10,
            )
            self._last_jwks_url = url
        return self._jwks_client

    def _drop_cached_keys(self) -> None:
        self._jwks_client = None
        self._last_jwks_url = None
        self._discovered_jwks_url = None
        self._discovered_at = 0.0

    def _decode_token(self, token: str) -> dict[str, Any]:
        if len(token) > MAX_BEARER_TOKEN_LENGTH:
            raise HTTPException(
                status_code=401, detail="Invalid or unverifiable access token"
            )
        try:
            unverified_header = jwt.get_unverified_header(token)
        except jwt.PyJWTError as exc:
            raise HTTPException(
                status_code=401, detail="Invalid or unverifiable access token"
            ) from exc
        token_alg = unverified_header.get("alg")
        if token_alg not in ALLOWED_JWT_ALGORITHMS:
            raise HTTPException(
                status_code=401, detail="Invalid or unverifiable access token"
            )

        try:
            jwk = self._client().get_signing_key_from_jwt(token)
        except PyJWKClientConnectionError as exc:
            # The key set could not be fetched at all: availability, not a
            # token verdict. Drop the client so the next request refetches.
            self._drop_cached_keys()
            raise HTTPException(
                status_code=503, detail="Authentication service unavailable"
            ) from exc
        except jwt.PyJWTError as exc:
            # A malformed token or a kid the issuer does not publish.
            raise HTTPException(
                status_code=401, detail="Invalid or unverifiable access token"
            ) from exc

        if jwk.public_key_use not in (None, "sig"):
            raise HTTPException(
                status_code=401, detail="Invalid or unverifiable access token"
            )
        jwk_data = getattr(jwk, "_jwk_data", None)
        declared_alg = (
            jwk_data.get("alg")
            if isinstance(jwk_data, dict)
            else getattr(jwk, "algorithm_name", None)
        )
        if declared_alg is not None and declared_alg != token_alg:
            raise HTTPException(
                status_code=401, detail="Invalid or unverifiable access token"
            )
        signing_key = jwk.key

        try:
            claims = jwt.decode(
                token,
                signing_key,
                algorithms=[token_alg],
                audience=self.settings.oidc_audience,
                issuer=self.settings.oidc_issuer,
                options={"require": ["exp", "iat", "iss", "aud", "sub"]},
                leeway=CLOCK_LEEWAY_SECONDS,
            )
        except jwt.PyJWTError as exc:
            raise HTTPException(
                status_code=401, detail="Invalid or unverifiable access token"
            ) from exc
        if not isinstance(claims.get("sub"), str) or not claims["sub"]:
            raise HTTPException(
                status_code=401, detail="Invalid or unverifiable access token"
            )
        return claims

    def verify(self, token: str) -> dict[str, Any]:
        if self.settings.allow_insecure_dev_auth and self.settings.environment in {
            "development",
            "test",
        }:
            return {
                "sub": "development-user",
                "iss": self.settings.oidc_issuer or "development",
            }
        if not self.settings.oidc_issuer or not self.settings.oidc_audience:
            raise HTTPException(
                status_code=503, detail="OIDC authentication is not configured"
            )
        return self._decode_token(token)


def require_access_token(request: Request) -> dict[str, Any]:
    authorization = request.headers.get("authorization", "")
    scheme, _, token = authorization.partition(" ")
    if scheme.lower() != "bearer" or not token.strip():
        raise HTTPException(status_code=401, detail="Bearer access token required")
    verifier: TokenVerifier = request.app.state.token_verifier
    return verifier.verify(token.strip())


async def readiness(settings: Settings) -> dict[str, Any]:
    """Expose only dependency availability, never tokens or configuration secrets."""
    return {"oidc_configured": bool(settings.oidc_issuer and settings.oidc_audience)}
