use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::auth;
use crate::config::ClientConfig;

#[derive(Debug, Clone)]
pub struct DictateOptions {
    pub style: Option<String>,
    pub app_name: Option<String>,
    pub emphasis: bool,
    pub preserve_terms: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProsodySummary {
    #[serde(default)]
    pub stressed_words: Vec<String>,
    #[serde(default)]
    pub question_prob: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DictateResponse {
    pub request_id: String,
    pub text: String,
    pub raw_text: String,
    #[serde(default)]
    pub style: Option<String>,
    #[serde(default)]
    pub cleanup_backend: Option<String>,
    #[serde(default)]
    pub cleanup_fallback_used: bool,
    #[serde(default)]
    pub prosody: Option<ProsodySummary>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

fn build_multipart_body(boundary: &str, wav_bytes: &[u8], opts: &DictateOptions) -> Vec<u8> {
    let mut body = Vec::with_capacity(wav_bytes.len() + 1024);

    let mut push_field = |name: &str, value: &str| {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    };

    if let Some(style) = opts.style.as_deref() {
        if !style.trim().is_empty() {
            push_field("style", style.trim());
        }
    }
    if let Some(app_name) = opts.app_name.as_deref() {
        if !app_name.trim().is_empty() {
            push_field("app_name", app_name.trim());
        }
    }
    push_field("emphasis", if opts.emphasis { "true" } else { "false" });
    if !opts.preserve_terms.is_empty() {
        let joined = opts.preserve_terms.join(", ");
        push_field("preserve_terms", &joined);
    }

    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"audio\"; filename=\"dictation.wav\"\r\n",
    );
    body.extend_from_slice(b"Content-Type: audio/wav\r\n\r\n");
    body.extend_from_slice(wav_bytes);
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

pub const DICTATE_HTTP_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayHealth {
    Ready,
    NotReady(String),
    Unreachable(String),
}

fn post_dictate(
    gateway_url: &str,
    token: &str,
    content_type: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<DictateResponse, ureq::Error> {
    let url = format!("{}/v1/dictate", gateway_url.trim_end_matches('/'));
    let cfg = ureq::config::Config::builder()
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .build();
    let agent = ureq::Agent::new_with_config(cfg);
    let mut resp = agent
        .post(&url)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Content-Type", content_type)
        .send(body)?;
    resp.body_mut().read_json::<DictateResponse>()
}

fn remaining_deadline(deadline: Instant) -> Result<Duration, String> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| {
            format!(
                "dictation exceeded overall {}s timeout budget",
                DICTATE_HTTP_TIMEOUT.as_secs()
            )
        })
}

pub fn dictate_wav(
    cfg: &ClientConfig,
    wav_bytes: &[u8],
    opts: &DictateOptions,
) -> Result<DictateResponse, String> {
    if wav_bytes.len() <= 44 {
        return Err("recording is empty".to_string());
    }
    let gateway_url = auth::validate_secure_endpoint_url(&cfg.gateway_url, "gateway_url")?;
    let deadline = Instant::now() + DICTATE_HTTP_TIMEOUT;

    let mut rand_bytes = [0u8; 12];
    getrandom::fill(&mut rand_bytes)
        .map_err(|err| format!("failed generating multipart boundary: {err}"))?;
    let mut boundary = String::from("----untyped-");
    for b in rand_bytes {
        boundary.push_str(&format!("{b:02x}"));
    }

    let content_type = format!("multipart/form-data; boundary={boundary}");
    let body = build_multipart_body(&boundary, wav_bytes, opts);

    let token = auth::get_valid_access_token(cfg, false)?;
    let initial_timeout = remaining_deadline(deadline)?;
    match post_dictate(&gateway_url, &token, &content_type, &body, initial_timeout) {
        Ok(resp) => Ok(resp),
        Err(ureq::Error::StatusCode(401)) => {
            let refreshed = auth::get_valid_access_token(cfg, true)?;
            let retry_timeout = remaining_deadline(deadline)?;
            post_dictate(
                &gateway_url,
                &refreshed,
                &content_type,
                &body,
                retry_timeout,
            )
            .map_err(|err| format!("dictation failed after token refresh: {err}"))
        }
        Err(err) => Err(format!("dictation request failed: {err}")),
    }
}

pub fn check_gateway_health(cfg: &ClientConfig) -> GatewayHealth {
    let bearer = auth::stored_access_token(cfg);
    check_gateway_health_with_token(cfg, bearer.as_deref())
}

fn check_gateway_health_with_token(
    cfg: &ClientConfig,
    bearer_token: Option<&str>,
) -> GatewayHealth {
    let gateway_url = match auth::validate_secure_endpoint_url(&cfg.gateway_url, "gateway_url") {
        Ok(url) => url,
        Err(err) => return GatewayHealth::Unreachable(err),
    };
    let url = format!("{}/readyz", gateway_url.trim_end_matches('/'));
    let agent = ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .max_redirects(0)
            .build(),
    );
    let mut req = agent.get(&url);
    if let Some(token) = bearer_token.filter(|t| !t.trim().is_empty()) {
        req = req.header("Authorization", &format!("Bearer {token}"));
    }
    match req.call() {
        Ok(mut resp) => {
            let status_code = resp.status().as_u16();
            if (300..400).contains(&status_code) {
                let hint = if bearer_token.is_some() {
                    "exempt /readyz from reverse-proxy login"
                } else {
                    "sign in with `untyped login` or exempt /readyz from reverse-proxy login"
                };
                return GatewayHealth::NotReady(format!(
                    "online, readiness redirected (HTTP {status_code}; {hint})"
                ));
            }
            if status_code != 200 {
                return GatewayHealth::NotReady(format!(
                    "online, readiness returned HTTP {status_code}"
                ));
            }
            match resp.body_mut().read_to_string() {
                Ok(body) => match serde_json::from_str::<serde_json::Value>(&body) {
                    Ok(val) if val.get("status").and_then(|v| v.as_str()) == Some("ready") => {
                        GatewayHealth::Ready
                    }
                    Ok(val) => {
                        let status = val
                            .get("status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown");
                        GatewayHealth::NotReady(format!("unexpected readiness status '{status}'"))
                    }
                    Err(_) => {
                        GatewayHealth::NotReady("invalid non-JSON readiness response".to_string())
                    }
                },
                Err(err) => GatewayHealth::NotReady(format!("invalid readiness response: {err}")),
            }
        }
        Err(ureq::Error::StatusCode(503)) => {
            GatewayHealth::NotReady("online, transcription service unavailable".to_string())
        }
        Err(ureq::Error::StatusCode(code)) => {
            GatewayHealth::NotReady(format!("online, readiness returned HTTP {code}"))
        }
        Err(err) => GatewayHealth::Unreachable(format!("gateway readiness probe failed: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_multipart_payload() {
        let opts = DictateOptions {
            style: Some("chat".to_string()),
            app_name: Some("Slack".to_string()),
            emphasis: true,
            preserve_terms: vec!["Kubernetes".to_string(), "PostgreSQL".to_string()],
        };
        let wav = b"RIFF....WAVEfmt data";
        let payload = build_multipart_body("BOUNDARY123", wav, &opts);
        let text = String::from_utf8_lossy(&payload);
        assert!(text.contains("name=\"style\"\r\n\r\nchat\r\n"));
        assert!(text.contains("name=\"app_name\"\r\n\r\nSlack\r\n"));
        assert!(text.contains("name=\"emphasis\"\r\n\r\ntrue\r\n"));
        assert!(text.contains("name=\"preserve_terms\"\r\n\r\nKubernetes, PostgreSQL\r\n"));
        assert!(text.contains("filename=\"dictation.wav\""));
        assert!(text.ends_with("--BOUNDARY123--\r\n"));
    }

    #[test]
    fn deserializes_gateway_responses_with_nullable_cleanup_backend() {
        let disabled = r#"{
            "request_id": "req-1",
            "text": "hello world",
            "raw_text": "hello world",
            "style": "general",
            "cleanup_backend": null,
            "cleanup_fallback_used": false,
            "prosody": null,
            "warnings": []
        }"#;
        let parsed: DictateResponse = serde_json::from_str(disabled).expect("disabled cleanup");
        assert_eq!(parsed.cleanup_backend, None);
        assert!(!parsed.cleanup_fallback_used);

        let raw = r#"{
            "request_id": "req-2",
            "text": "um raw words",
            "raw_text": "um raw words",
            "style": "raw",
            "cleanup_backend": null,
            "cleanup_fallback_used": false,
            "warnings": []
        }"#;
        let parsed: DictateResponse = serde_json::from_str(raw).expect("raw style");
        assert_eq!(parsed.style.as_deref(), Some("raw"));
        assert_eq!(parsed.cleanup_backend, None);

        let fallback = r#"{
            "request_id": "req-3",
            "text": "fallback text",
            "raw_text": "fallback text",
            "style": "chat",
            "cleanup_backend": null,
            "cleanup_fallback_used": true,
            "warnings": ["cleanup_unavailable_raw_transcript_returned"]
        }"#;
        let parsed: DictateResponse = serde_json::from_str(fallback).expect("fallback");
        assert_eq!(parsed.cleanup_backend, None);
        assert!(parsed.cleanup_fallback_used);
        assert_eq!(parsed.warnings.len(), 1);

        let enabled = r#"{
            "request_id": "req-4",
            "text": "Clean text.",
            "raw_text": "um clean text",
            "style": "chat",
            "cleanup_backend": "openai:qwen3-4b",
            "cleanup_fallback_used": false,
            "warnings": []
        }"#;
        let parsed: DictateResponse = serde_json::from_str(enabled).expect("enabled");
        assert_eq!(parsed.cleanup_backend.as_deref(), Some("openai:qwen3-4b"));
    }

    #[test]
    fn rejects_cleartext_remote_gateway_url_before_network() {
        let cfg = ClientConfig {
            gateway_url: "http://dictate.example.com".to_string(),
            ..Default::default()
        };
        let opts = DictateOptions {
            style: None,
            app_name: None,
            emphasis: true,
            preserve_terms: Vec::new(),
        };
        let wav = vec![0u8; 100];
        let err = dictate_wav(&cfg, &wav, &opts).expect_err("must reject cleartext remote http");
        assert!(err.contains("https://"));
    }

    #[test]
    fn health_probe_distinguishes_ready_not_ready_and_unreachable() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let spawn_once = |status: &'static str, body: &'static str| -> String {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
            let addr = listener.local_addr().expect("local addr");
            thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf);
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            });
            format!("http://{addr}")
        };

        let ready_cfg = ClientConfig {
            gateway_url: spawn_once("200 OK", r#"{"status":"ready","whisper":"ready"}"#),
            ..Default::default()
        };
        assert_eq!(check_gateway_health(&ready_cfg), GatewayHealth::Ready);

        let html_200_cfg = ClientConfig {
            gateway_url: spawn_once("200 OK", "<html>not a gateway</html>"),
            ..Default::default()
        };
        assert!(matches!(
            check_gateway_health(&html_200_cfg),
            GatewayHealth::NotReady(msg) if msg.contains("non-JSON")
        ));

        let redirect_302_cfg = ClientConfig {
            gateway_url: spawn_once("302 Found", "<a href=\"https://auth.example.com\">302</a>"),
            ..Default::default()
        };
        assert!(matches!(
            check_gateway_health_with_token(&redirect_302_cfg, None),
            GatewayHealth::NotReady(msg) if msg.contains("HTTP 302") && msg.contains("/readyz")
        ));

        // Bearer-gated edge proxy: returns 302 without Authorization header, 200 ready with Bearer.
        let bearer_listener = TcpListener::bind("127.0.0.1:0").expect("bind bearer probe");
        let bearer_addr = bearer_listener.local_addr().expect("bearer addr");
        thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut stream, _)) = bearer_listener.accept() {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req_text = String::from_utf8_lossy(&buf[..n]);
                    let has_bearer = req_text
                        .lines()
                        .any(|line| line.eq_ignore_ascii_case("Authorization: Bearer test-jwt"));
                    let (status, body) = if has_bearer {
                        ("200 OK", r#"{"status":"ready"}"#)
                    } else {
                        ("302 Found", "<a href=\"https://auth.example.com\">302</a>")
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });
        let bearer_cfg = ClientConfig {
            gateway_url: format!("http://{bearer_addr}"),
            ..Default::default()
        };
        assert!(matches!(
            check_gateway_health_with_token(&bearer_cfg, None),
            GatewayHealth::NotReady(msg) if msg.contains("HTTP 302")
        ));
        assert_eq!(
            check_gateway_health_with_token(&bearer_cfg, Some("test-jwt")),
            GatewayHealth::Ready
        );

        let wrong_status_cfg = ClientConfig {
            gateway_url: spawn_once("200 OK", r#"{"status":"not_ready"}"#),
            ..Default::default()
        };
        assert!(matches!(
            check_gateway_health(&wrong_status_cfg),
            GatewayHealth::NotReady(msg) if msg.contains("not_ready")
        ));

        let not_ready_cfg = ClientConfig {
            gateway_url: spawn_once("503 Service Unavailable", r#"{"status":"not_ready"}"#),
            ..Default::default()
        };
        assert!(matches!(
            check_gateway_health(&not_ready_cfg),
            GatewayHealth::NotReady(msg) if msg.contains("transcription service unavailable")
        ));

        let closed_listener = TcpListener::bind("127.0.0.1:0").expect("bind closed port");
        let closed_addr = closed_listener.local_addr().expect("closed addr");
        drop(closed_listener);
        let down_cfg = ClientConfig {
            gateway_url: format!("http://{closed_addr}"),
            ..Default::default()
        };
        assert!(matches!(
            check_gateway_health(&down_cfg),
            GatewayHealth::Unreachable(_)
        ));
    }

    #[test]
    fn dictate_post_obeys_remaining_budget_when_gateway_stalls() {
        // The TCP handshake completes but the gateway never returns headers.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let result = post_dictate(
            &url,
            "test",
            "audio/wav",
            b"audio",
            Duration::from_millis(100),
        );
        assert!(matches!(result, Err(ureq::Error::Timeout(_))), "{result:?}");
    }

    #[test]
    fn dictate_http_timeout_covers_gateway_pipeline_window() {
        // Gateway allows 90s whisper + 15s cleanup + 5s prosody = 110s.
        assert!(DICTATE_HTTP_TIMEOUT >= Duration::from_secs(115));
        assert!(remaining_deadline(Instant::now() + Duration::from_secs(1)).is_ok());
        assert!(remaining_deadline(Instant::now()).is_err());
    }
}
