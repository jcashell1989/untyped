use std::io::{BufRead, BufReader, Write};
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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredTokens {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: u64,
}

#[derive(Debug, Deserialize)]
struct DiscoveryDocument {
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

fn parse_loopback_bind(redirect_uri: &str) -> Result<(String, String), String> {
    let stripped = redirect_uri
        .strip_prefix("http://")
        .ok_or_else(|| format!("redirect_uri must start with http://, got {redirect_uri}"))?;
    let (host_port, path) = match stripped.split_once('/') {
        Some((hp, rest)) => (hp, format!("/{rest}")),
        None => (stripped, "/".to_string()),
    };
    let host = host_port
        .split_once(':')
        .map(|(h, _)| h)
        .unwrap_or(host_port);
    if host != "127.0.0.1" && host != "localhost" {
        return Err(format!(
            "redirect_uri must bind loopback (127.0.0.1 or localhost), got {host}"
        ));
    }
    let bind_addr = if host_port.contains(':') {
        host_port.to_string()
    } else {
        format!("{host_port}:80")
    };
    Ok((bind_addr, path))
}

fn http_agent() -> ureq::Agent {
    let cfg = ureq::config::Config::builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .build();
    ureq::Agent::new_with_config(cfg)
}

fn discover_oidc(issuer: &str) -> Result<DiscoveryDocument, String> {
    let base = issuer.trim_end_matches('/');
    let url = format!("{base}/.well-known/openid-configuration");
    let agent = http_agent();
    let mut resp = agent
        .get(&url)
        .call()
        .map_err(|err| format!("OIDC discovery failed ({url}): {err}"))?;
    resp.body_mut()
        .read_json::<DiscoveryDocument>()
        .map_err(|err| format!("invalid OIDC discovery JSON: {err}"))
}

fn keyring_entry() -> Result<keyring::Entry, String> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT)
        .map_err(|err| format!("failed opening OS keyring entry: {err}"))
}

fn save_tokens(tokens: &StoredTokens) -> Result<(), String> {
    let payload = serde_json::to_string(tokens)
        .map_err(|err| format!("failed serializing tokens: {err}"))?;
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

pub fn logout() -> Result<(), String> {
    let entry = keyring_entry()?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(err) => Err(format!("failed clearing OS keyring: {err}")),
    }
}

pub fn has_stored_session() -> bool {
    matches!(load_tokens(), Ok(Some(_)))
}

fn open_browser(url: &str) -> Result<(), String> {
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
                let mut reader = BufReader::new(&stream);
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                let target = request_line.split_whitespace().nth(1).unwrap_or("");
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
                    return Err("OAuth callback state mismatch or missing authorization code".to_string());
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
        expires_at: now_unix_seconds().saturating_add(expires_in.saturating_sub(TOKEN_SKEW_SECONDS)),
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
        expires_at: now_unix_seconds().saturating_add(expires_in.saturating_sub(TOKEN_SKEW_SECONDS)),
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

    let stored = load_tokens()?.ok_or_else(|| {
        "not signed in; run `untyped login` first".to_string()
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
    fn parses_loopback_redirect_and_rejects_remote() {
        let (addr, path) =
            parse_loopback_bind("http://127.0.0.1:42137/callback").expect("valid loopback");
        assert_eq!(addr, "127.0.0.1:42137");
        assert_eq!(path, "/callback");
        assert!(parse_loopback_bind("http://example.com:42137/callback").is_err());
        assert!(parse_loopback_bind("https://127.0.0.1:42137/callback").is_err());
    }

    #[test]
    fn percent_round_trip() {
        let encoded = percent_encode("openid offline_access/a+b=c");
        assert_eq!(encoded, "openid%20offline_access%2Fa%2Bb%3Dc");
        assert_eq!(percent_decode(&encoded), "openid offline_access/a+b=c");
    }
}
