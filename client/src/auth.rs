use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::ClientConfig;

const KEYRING_SERVICE: &str = "untyped";
const KEYRING_ACCOUNT: &str = "oidc-tokens";
const TOKEN_SKEW_SECONDS: u64 = 30;
const CALLBACK_TIMEOUT_SECONDS: u64 = 180;
const MAX_CALLBACK_REQUEST_BYTES: u64 = 16 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredTokens {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: u64,
    #[serde(default)]
    gateway_url: Option<String>,
    #[serde(default)]
    oidc_issuer: Option<String>,
    #[serde(default)]
    oidc_client_id: Option<String>,
    #[serde(default)]
    oidc_audience: Option<String>,
}

impl StoredTokens {
    fn matches_config(&self, cfg: &ClientConfig) -> bool {
        fn norm(s: &str) -> &str {
            s.trim().trim_end_matches('/')
        }
        self.gateway_url.as_deref().map(norm) == Some(norm(&cfg.gateway_url))
            && self.oidc_issuer.as_deref().map(norm) == Some(norm(&cfg.oidc_issuer))
            && self.oidc_client_id.as_deref().map(str::trim) == Some(cfg.oidc_client_id.trim())
            && self.oidc_audience.as_deref().map(str::trim) == Some(cfg.oidc_audience.trim())
    }
}

#[derive(Debug, Deserialize)]
struct DiscoveryDocument {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

fn now_unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn random_url_safe(byte_len: usize) -> Result<String, String> {
    let mut buf = vec![0u8; byte_len];
    getrandom::fill(&mut buf).map_err(|err| format!("failed generating random bytes: {err}"))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    out
}

pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn encode_form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn parse_query_params(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| match part.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(part), String::new()),
        })
        .collect()
}

fn split_host_and_port<'a>(
    authority: &'a str,
    label: &str,
) -> Result<(&'a str, Option<u16>), String> {
    if authority.is_empty() {
        return Err(format!("{label} has an empty host"));
    }
    if authority.contains('@') {
        return Err(format!("{label} must not embed userinfo credentials"));
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (ipv6, tail) = rest
            .split_once(']')
            .ok_or_else(|| format!("{label} has an unclosed IPv6 host bracket"))?;
        if ipv6.is_empty() {
            return Err(format!("{label} has an empty IPv6 host"));
        }
        if tail.is_empty() {
            return Ok((&authority[..=ipv6.len() + 1], None));
        }
        let port_str = tail
            .strip_prefix(':')
            .ok_or_else(|| format!("{label} has unexpected characters after IPv6 host"))?;
        let port: u16 = port_str
            .parse()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| format!("{label} has an invalid port '{port_str}'"))?;
        return Ok((&authority[..=ipv6.len() + 1], Some(port)));
    }

    match authority.split_once(':') {
        Some((host, port_str)) => {
            if host.is_empty() || port_str.contains(':') {
                return Err(format!("{label} has an invalid host:port '{authority}'"));
            }
            let port: u16 = port_str
                .parse()
                .ok()
                .filter(|&p| p > 0)
                .ok_or_else(|| format!("{label} has an invalid port '{port_str}'"))?;
            Ok((host, Some(port)))
        }
        None => Ok((authority, None)),
    }
}

fn is_loopback_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    matches!(lower.as_str(), "127.0.0.1" | "localhost" | "[::1]")
}

pub fn validate_secure_endpoint_url(url: &str, label: &str) -> Result<String, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!(
            "{label} must be a valid URL without control characters"
        ));
    }
    let (is_https, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!(
            "{label} must use https:// (or loopback http://), got {trimmed}"
        ));
    };

    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let (host, _) = split_host_and_port(authority, label)?;
    if !is_https && !is_loopback_host(host) {
        return Err(format!(
            "{label} must use https:// for non-loopback hosts, got {trimmed}"
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_oidc_discovery(
    expected_issuer: &str,
    doc: DiscoveryDocument,
) -> Result<DiscoveryDocument, String> {
    let normalized_expected = expected_issuer.trim().trim_end_matches('/');
    let normalized_actual = doc.issuer.trim().trim_end_matches('/');
    if normalized_actual != normalized_expected {
        return Err(format!(
            "OIDC discovery issuer mismatch: expected '{normalized_expected}', got '{normalized_actual}'"
        ));
    }
    validate_secure_endpoint_url(&doc.authorization_endpoint, "OIDC authorization_endpoint")?;
    validate_secure_endpoint_url(&doc.token_endpoint, "OIDC token_endpoint")?;
    Ok(doc)
}

fn parse_loopback_bind(redirect_uri: &str) -> Result<(String, String), String> {
    let trimmed = redirect_uri.trim();
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) || trimmed.contains(['?', '#'])
    {
        return Err(format!(
            "redirect_uri must not contain query, fragment, or control characters: {redirect_uri}"
        ));
    }
    let stripped = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| format!("redirect_uri must start with http://, got {redirect_uri}"))?;
    let (host_port, path) = match stripped.split_once('/') {
        Some((hp, rest)) => (hp, format!("/{rest}")),
        None => (stripped, "/".to_string()),
    };
    let (host, port) = split_host_and_port(host_port, "redirect_uri")?;
    if !is_loopback_host(host) {
        return Err(format!(
            "redirect_uri must bind loopback (127.0.0.1, localhost, or [::1]), got {host}"
        ));
    }
    let bind_addr = format!("{host}:{}", port.unwrap_or(80));
    Ok((bind_addr, path))
}

fn http_agent() -> ureq::Agent {
    let cfg = ureq::config::Config::builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .max_redirects(0)
        .build();
    ureq::Agent::new_with_config(cfg)
}

fn discover_oidc(issuer: &str) -> Result<DiscoveryDocument, String> {
    let validated = validate_secure_endpoint_url(issuer, "OIDC issuer")?;
    let base = validated.trim_end_matches('/');
    let url = format!("{base}/.well-known/openid-configuration");
    let agent = http_agent();
    let mut resp = agent
        .get(&url)
        .call()
        .map_err(|err| format!("OIDC discovery failed ({url}): {err}"))?;
    let doc = resp
        .body_mut()
        .read_json::<DiscoveryDocument>()
        .map_err(|err| format!("invalid OIDC discovery JSON: {err}"))?;
    validate_oidc_discovery(base, doc)
}

fn keyring_entry() -> Result<keyring::Entry, String> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT)
        .map_err(|err| format!("failed opening OS keyring entry: {err}"))
}

fn save_tokens(tokens: &StoredTokens) -> Result<(), String> {
    let payload =
        serde_json::to_string(tokens).map_err(|err| format!("failed serializing tokens: {err}"))?;
    keyring_entry()?
        .set_password(&payload)
        .map_err(|err| format!("failed storing tokens in OS keyring: {err}"))
}

fn load_tokens() -> Result<Option<StoredTokens>, String> {
    let entry = keyring_entry()?;
    match entry.get_password() {
        Ok(raw) => {
            let parsed = serde_json::from_str::<StoredTokens>(&raw)
                .map_err(|err| format!("corrupted keyring token payload: {err}"))?;
            Ok(Some(parsed))
        }
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(err) => Err(format!("failed reading OS keyring: {err}")),
    }
}

fn load_tokens_for_config(cfg: &ClientConfig) -> Result<Option<StoredTokens>, String> {
    match load_tokens()? {
        Some(tokens) if tokens.matches_config(cfg) => Ok(Some(tokens)),
        _ => Ok(None),
    }
}

pub fn logout() -> Result<(), String> {
    let entry = keyring_entry()?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(err) => Err(format!("failed clearing OS keyring: {err}")),
    }
}

pub fn has_stored_session(cfg: &ClientConfig) -> bool {
    matches!(load_tokens_for_config(cfg), Ok(Some(_)))
}

/// Return the stored access token for `cfg` without performing network I/O or login.
/// Used by `untyped status` so `/readyz` works behind Bearer-gated reverse proxies
/// while keeping tokens strictly scoped to the configured gateway and OIDC identity.
pub fn stored_access_token(cfg: &ClientConfig) -> Option<String> {
    let tokens = load_tokens_for_config(cfg).ok()??;
    if tokens.access_token.trim().is_empty() {
        None
    } else {
        Some(tokens.access_token)
    }
}

fn open_browser(url: &str) -> Result<(), String> {
    validate_secure_endpoint_url(url, "authorization URL")?;
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    return Err(format!("open this URL manually in your browser:\n{url}"));

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let status = cmd
            .status()
            .map_err(|err| format!("failed launching browser: {err}"))?;
        if !status.success() {
            return Err(format!("browser launcher exited with status {status}"));
        }
        Ok(())
    }
}

fn wait_for_oauth_callback(
    listener: &TcpListener,
    expected_path: &str,
    expected_state: &str,
) -> Result<String, String> {
    listener
        .set_nonblocking(true)
        .map_err(|err| format!("failed configuring loopback listener: {err}"))?;
    let deadline = SystemTime::now() + Duration::from_secs(CALLBACK_TIMEOUT_SECONDS);

    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new((&stream).take(MAX_CALLBACK_REQUEST_BYTES));
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() || !request_line.ends_with('\n') {
                    let _ = stream.write_all(
                        b"HTTP/1.1 414 URI Too Long\r\nContent-Length: 12\r\nConnection: close\r\n\r\nURI Too Long",
                    );
                    continue;
                }
                // Drain remaining request headers within the bounded reader window.
                loop {
                    let mut hdr_line = String::new();
                    match reader.read_line(&mut hdr_line) {
                        Ok(0) => break,
                        Ok(_) if hdr_line == "\r\n" || hdr_line == "\n" => break,
                        Ok(_) => continue,
                        Err(_) => break,
                    }
                }
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("");
                if method != "GET" {
                    let _ = stream.write_all(
                        b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 18\r\nConnection: close\r\n\r\nMethod Not Allowed",
                    );
                    continue;
                }
                let (path, query) = target.split_once('?').unwrap_or((target, ""));
                if path != expected_path {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nNot Found",
                    );
                    continue;
                }

                let params = parse_query_params(query);
                let find = |name: &str| {
                    params
                        .iter()
                        .find(|(k, _)| k == name)
                        .map(|(_, v)| v.clone())
                };

                if let Some(error) = find("error") {
                    let desc = find("error_description").unwrap_or_default();
                    let body = "Authentication failed. You may close this tab.";
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                        .as_bytes(),
                    );
                    return Err(format!("OIDC error: {error} {desc}").trim().to_string());
                }

                let state = find("state").unwrap_or_default();
                let code = find("code").unwrap_or_default();
                if state != expected_state || code.is_empty() {
                    let body = "Invalid OAuth state or missing code.";
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                        .as_bytes(),
                    );
                    return Err(
                        "OAuth callback state mismatch or missing authorization code".to_string(),
                    );
                }

                let html = "<!doctype html><html><body style='font-family:system-ui;padding:2rem'><h2>Untyped signed in</h2><p>You can close this tab and return to Untyped.</p></body></html>";
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        html.len(),
                        html
                    )
                    .as_bytes(),
                );
                return Ok(code);
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if SystemTime::now() >= deadline {
                    return Err("timed out waiting for browser sign-in callback".to_string());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => return Err(format!("loopback callback accept failed: {err}")),
        }
    }
}

pub fn login(cfg: &ClientConfig) -> Result<(), String> {
    if cfg.oidc_issuer.trim().is_empty() {
        return Err(
            "OIDC issuer is not configured; run `untyped config set-auth <issuer> <client_id> <audience>` first"
                .to_string(),
        );
    }
    let discovery = discover_oidc(&cfg.oidc_issuer)?;
    let (bind_addr, callback_path) = parse_loopback_bind(&cfg.redirect_uri)?;
    let listener = TcpListener::bind(&bind_addr)
        .map_err(|err| format!("failed binding OAuth callback on {bind_addr}: {err}"))?;

    let verifier = random_url_safe(32)?;
    let challenge = pkce_challenge(&verifier);
    let state = random_url_safe(16)?;

    let mut params = vec![
        ("response_type", "code"),
        ("client_id", cfg.oidc_client_id.as_str()),
        ("redirect_uri", cfg.redirect_uri.as_str()),
        ("scope", "openid offline_access"),
        ("state", state.as_str()),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
    ];
    if !cfg.oidc_audience.trim().is_empty() {
        params.push(("audience", cfg.oidc_audience.as_str()));
    }
    let sep = if discovery.authorization_endpoint.contains('?') {
        "&"
    } else {
        "?"
    };
    let auth_url = format!(
        "{}{}{}",
        discovery.authorization_endpoint,
        sep,
        encode_form(&params)
    );

    if let Err(err) = open_browser(&auth_url) {
        eprintln!("Could not open browser automatically ({err}).");
        eprintln!("Open this URL to sign in:\n{auth_url}");
    } else {
        eprintln!("Opened browser for sign-in; waiting for callback on {bind_addr}...");
    }

    let code = wait_for_oauth_callback(&listener, &callback_path, &state)?;

    let form_body = encode_form(&[
        ("grant_type", "authorization_code"),
        ("client_id", cfg.oidc_client_id.as_str()),
        ("code", code.as_str()),
        ("redirect_uri", cfg.redirect_uri.as_str()),
        ("code_verifier", verifier.as_str()),
    ]);

    let agent = http_agent();
    let mut resp = agent
        .post(&discovery.token_endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(form_body)
        .map_err(|err| format!("OIDC token exchange failed: {err}"))?;
    let token_resp: TokenResponse = resp
        .body_mut()
        .read_json()
        .map_err(|err| format!("invalid OIDC token JSON: {err}"))?;

    let expires_in = token_resp.expires_in.unwrap_or(3600);
    let stored = StoredTokens {
        access_token: token_resp.access_token,
        refresh_token: token_resp.refresh_token,
        expires_at: now_unix_seconds()
            .saturating_add(expires_in.saturating_sub(TOKEN_SKEW_SECONDS)),
        gateway_url: Some(cfg.gateway_url.trim().trim_end_matches('/').to_string()),
        oidc_issuer: Some(cfg.oidc_issuer.trim().trim_end_matches('/').to_string()),
        oidc_client_id: Some(cfg.oidc_client_id.trim().to_string()),
        oidc_audience: Some(cfg.oidc_audience.trim().to_string()),
    };
    save_tokens(&stored)
}

fn refresh_tokens(cfg: &ClientConfig, refresh_token: &str) -> Result<StoredTokens, String> {
    let discovery = discover_oidc(&cfg.oidc_issuer)?;
    let form_body = encode_form(&[
        ("grant_type", "refresh_token"),
        ("client_id", cfg.oidc_client_id.as_str()),
        ("refresh_token", refresh_token),
    ]);
    let agent = http_agent();
    let mut resp = agent
        .post(&discovery.token_endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(form_body)
        .map_err(|err| format!("OIDC token refresh failed (run `untyped login`): {err}"))?;
    let token_resp: TokenResponse = resp
        .body_mut()
        .read_json()
        .map_err(|err| format!("invalid OIDC refresh JSON: {err}"))?;

    let expires_in = token_resp.expires_in.unwrap_or(3600);
    let updated = StoredTokens {
        access_token: token_resp.access_token,
        refresh_token: token_resp
            .refresh_token
            .or_else(|| Some(refresh_token.to_string())),
        expires_at: now_unix_seconds()
            .saturating_add(expires_in.saturating_sub(TOKEN_SKEW_SECONDS)),
        gateway_url: Some(cfg.gateway_url.trim().trim_end_matches('/').to_string()),
        oidc_issuer: Some(cfg.oidc_issuer.trim().trim_end_matches('/').to_string()),
        oidc_client_id: Some(cfg.oidc_client_id.trim().to_string()),
        oidc_audience: Some(cfg.oidc_audience.trim().to_string()),
    };
    save_tokens(&updated)?;
    Ok(updated)
}

pub fn get_valid_access_token(cfg: &ClientConfig, force_refresh: bool) -> Result<String, String> {
    if !force_refresh {
        if let Ok(env_token) = std::env::var("UNTYPED_ACCESS_TOKEN") {
            if !env_token.trim().is_empty() {
                return Ok(env_token);
            }
        }
    }

    let stored = load_tokens_for_config(cfg)?.ok_or_else(|| {
        "not signed in for the configured gateway/OIDC settings; run `untyped login` first"
            .to_string()
    })?;

    if !force_refresh && now_unix_seconds() < stored.expires_at {
        return Ok(stored.access_token);
    }

    let refresh = stored.refresh_token.as_deref().ok_or_else(|| {
        "session expired and no refresh token is stored; run `untyped login`".to_string()
    })?;
    let updated = refresh_tokens(cfg, refresh)?;
    Ok(updated.access_token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256_matches_rfc7636_vector() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn stored_tokens_are_scoped_to_gateway_and_oidc_identity() {
        let base_cfg = ClientConfig {
            gateway_url: "https://dictate.example.com/".to_string(),
            oidc_issuer: "https://auth.example.com/".to_string(),
            oidc_client_id: "untyped-client".to_string(),
            oidc_audience: "untyped-api".to_string(),
            ..Default::default()
        };
        let scoped = StoredTokens {
            access_token: "tok".to_string(),
            refresh_token: Some("ref".to_string()),
            expires_at: 9_999_999_999,
            gateway_url: Some("https://dictate.example.com".to_string()),
            oidc_issuer: Some("https://auth.example.com".to_string()),
            oidc_client_id: Some("untyped-client".to_string()),
            oidc_audience: Some("untyped-api".to_string()),
        };
        assert!(scoped.matches_config(&base_cfg));

        let mut changed_gateway = base_cfg.clone();
        changed_gateway.gateway_url = "https://other-gateway.example.com".to_string();
        assert!(!scoped.matches_config(&changed_gateway));

        let mut changed_issuer = base_cfg.clone();
        changed_issuer.oidc_issuer = "https://other-auth.example.com".to_string();
        assert!(!scoped.matches_config(&changed_issuer));

        let mut changed_client = base_cfg.clone();
        changed_client.oidc_client_id = "other-client".to_string();
        assert!(!scoped.matches_config(&changed_client));

        let mut changed_aud = base_cfg.clone();
        changed_aud.oidc_audience = "other-api".to_string();
        assert!(!scoped.matches_config(&changed_aud));

        // Legacy unscoped tokens must require re-authentication.
        let legacy: StoredTokens = serde_json::from_str(
            r#"{"access_token":"tok","refresh_token":"ref","expires_at":9999999999}"#,
        )
        .expect("parse legacy tokens");
        assert!(!legacy.matches_config(&base_cfg));
    }

    #[test]
    fn parses_loopback_redirect_and_rejects_remote() {
        let (addr, path) =
            parse_loopback_bind("http://127.0.0.1:42137/callback").expect("valid loopback");
        assert_eq!(addr, "127.0.0.1:42137");
        assert_eq!(path, "/callback");

        let (v6_addr, v6_path) =
            parse_loopback_bind("http://[::1]:42137/callback").expect("valid ipv6 loopback");
        assert_eq!(v6_addr, "[::1]:42137");
        assert_eq!(v6_path, "/callback");

        assert!(parse_loopback_bind("http://example.com:42137/callback").is_err());
        assert!(parse_loopback_bind("https://127.0.0.1:42137/callback").is_err());
        assert!(parse_loopback_bind("http://127.0.0.1:@evil.com:80/callback").is_err());
        assert!(parse_loopback_bind("http://127.0.0.1:42137/callback?x=1").is_err());
        assert!(parse_loopback_bind("http://127.0.0.1:99999/callback").is_err());
    }

    #[test]
    fn validates_secure_endpoint_urls_and_oidc_discovery() {
        assert!(validate_secure_endpoint_url("https://dictate.example.com", "gateway").is_ok());
        assert!(validate_secure_endpoint_url("http://127.0.0.1:8000", "gateway").is_ok());
        assert!(validate_secure_endpoint_url("http://localhost:8000", "gateway").is_ok());
        assert!(validate_secure_endpoint_url("http://[::1]:8000", "gateway").is_ok());

        assert!(validate_secure_endpoint_url("http://dictate.example.com", "gateway").is_err());
        assert!(validate_secure_endpoint_url("file:///Applications/Calc.app", "auth").is_err());
        assert!(validate_secure_endpoint_url("-aCalculator", "auth").is_err());
        assert!(validate_secure_endpoint_url("https://user:pw@example.com", "auth").is_err());

        let valid_doc = DiscoveryDocument {
            issuer: "https://auth.example.com/".to_string(),
            authorization_endpoint: "https://auth.example.com/authorize".to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
        };
        assert!(validate_oidc_discovery("https://auth.example.com", valid_doc).is_ok());

        let wrong_issuer = DiscoveryDocument {
            issuer: "https://other.example.com".to_string(),
            authorization_endpoint: "https://auth.example.com/authorize".to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
        };
        assert!(validate_oidc_discovery("https://auth.example.com", wrong_issuer).is_err());

        let bad_scheme = DiscoveryDocument {
            issuer: "https://auth.example.com".to_string(),
            authorization_endpoint: "file:///System/Applications/Calculator.app".to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
        };
        assert!(validate_oidc_discovery("https://auth.example.com", bad_scheme).is_err());

        let cleartext_token = DiscoveryDocument {
            issuer: "https://auth.example.com".to_string(),
            authorization_endpoint: "https://auth.example.com/authorize".to_string(),
            token_endpoint: "http://auth.example.com/token".to_string(),
        };
        assert!(validate_oidc_discovery("https://auth.example.com", cleartext_token).is_err());
    }

    #[test]
    fn oauth_callback_bounds_oversized_requests_and_rejects_non_get() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let client_thread = std::thread::spawn(move || {
            // 1. Oversized unterminated line (>16 KiB) must be rejected without crashing.
            let mut s1 = std::net::TcpStream::connect(addr).expect("connect 1");
            let _ = s1.write_all(&vec![b'A'; 20 * 1024]);
            let _ = s1.shutdown(std::net::Shutdown::Write);
            let mut resp1 = String::new();
            let _ = s1.read_to_string(&mut resp1);
            assert!(resp1.starts_with("HTTP/1.1 414"));

            // 2. Non-GET method must return 405 and keep waiting.
            let mut s2 = std::net::TcpStream::connect(addr).expect("connect 2");
            let _ = s2.write_all(
                b"POST /callback?code=abc&state=st1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            );
            let mut resp2 = String::new();
            let _ = s2.read_to_string(&mut resp2);
            assert!(resp2.starts_with("HTTP/1.1 405"));

            // 3. Valid GET callback succeeds.
            let mut s3 = std::net::TcpStream::connect(addr).expect("connect 3");
            let _ = s3.write_all(
                b"GET /callback?code=good_code&state=st1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            );
            let mut resp3 = String::new();
            let _ = s3.read_to_string(&mut resp3);
            assert!(resp3.starts_with("HTTP/1.1 200"));
        });

        let code = wait_for_oauth_callback(&listener, "/callback", "st1").expect("callback code");
        assert_eq!(code, "good_code");
        client_thread.join().expect("client thread");
    }

    #[test]
    fn percent_round_trip() {
        let encoded = percent_encode("openid offline_access/a+b=c");
        assert_eq!(encoded, "openid%20offline_access%2Fa%2Bb%3Dc");
        assert_eq!(percent_decode(&encoded), "openid offline_access/a+b=c");
    }
}
