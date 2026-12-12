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

from typing import Any

import jwt
from fastapi import HTTPException, Request
from jwt import PyJWKClient
from jwt.exceptions import PyJWKClientConnectionError

from .config import Settings

CLOCK_LEEWAY_SECONDS = 30


class TokenVerifier:
    def __init__(self, settings: Settings) -> None:
        self.settings = settings
        self._jwks_client: PyJWKClient | None = None
        self._last_jwks_url: str | None = None

    def _client(self) -> PyJWKClient:
        url = self.settings.jwks_url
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

    def _decode_token(self, token: str) -> dict[str, Any]:
        try:
            signing_key = self._client().get_signing_key_from_jwt(token).key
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
        try:
            claims = jwt.decode(
                token,
                signing_key,
                algorithms=["RS256", "ES256"],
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
