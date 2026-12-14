mod api;
mod audio;
mod auth;
mod config;
mod platform;
mod wav;

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::api::DictateOptions;
use crate::config::ClientConfig;

#[derive(Parser)]
#[command(
    name = "untyped",
    version,
    about = "Lightweight local push-to-talk dictation client for macOS and Linux Wayland"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Authenticate via OIDC PKCE and store tokens in the OS keyring
    Login,
    /// Clear stored OIDC tokens from the OS keyring
    Logout,
    /// Run the background dictation daemon (macOS native hotkey + Unix control socket)
    Daemon {
        /// Log incoming macOS modifier key events to stderr for hotkey debugging
        #[arg(long)]
        debug_keys: bool,
    },
    /// Tell the running daemon to start recording
    Start,
    /// Tell the running daemon to stop recording, transcribe, and paste
    Stop,
    /// Toggle recording state in the running daemon
    Toggle,
    /// Cancel an active recording without transcribing
    Cancel,
    /// Transcribe a local WAV file and print the cleaned result to stdout
    Dictate {
        /// Path to a 16 kHz mono WAV file
        file: PathBuf,
        /// Optional style override (auto, general, chat, email, notes, code, raw)
        #[arg(long)]
        style: Option<String>,
        /// Optional target application name for style selection
        #[arg(long)]
        app: Option<String>,
        /// Disable prosody emphasis hints for this request
        #[arg(long)]
        no_emphasis: bool,
        /// Print raw Whisper transcript alongside cleaned text
        #[arg(long)]
        show_raw: bool,
    },
    /// Show auth, daemon, and gateway readiness status
    Status,
    /// Read or update local client configuration
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print current configuration as JSON
    Show,
    /// Set gateway base URL
    SetGateway { url: String },
    /// Set OIDC issuer, client_id, and audience
    SetAuth {
        issuer: String,
        client_id: String,
        audience: String,
    },
    /// Set macOS push-to-talk modifier hotkey (right_option, left_option, right_command, fn)
    SetHotkey { hotkey: String },
    /// Set default formatting style (auto, general, chat, email, notes, code, or raw)
    SetStyle { style: String },
    /// Set comma-separated custom vocabulary terms to preserve
    SetTerms { terms: String },
    /// Enable or disable subtle prosody emphasis (*word*)
    SetEmphasis { enabled: String },
}

fn parse_bool_flag(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => Err(format!("expected true/false, got '{other}'")),
    }
}

fn parse_style_choice(style: &str) -> Result<Option<String>, String> {
    let normalized = style.trim().to_ascii_lowercase();
    if normalized == "auto" || normalized.is_empty() {
        Ok(None)
    } else if matches!(
        normalized.as_str(),
        "general" | "chat" | "email" | "notes" | "code" | "raw"
    ) {
        Ok(Some(normalized))
    } else {
        Err(format!(
            "unsupported style '{style}'; use auto, general, chat, email, notes, code, or raw"
        ))
    }
}

fn read_validated_wav_file(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let meta =
        fs::metadata(path).map_err(|err| format!("failed inspecting {}: {err}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() == 0 {
        return Err(format!("{} is empty", path.display()));
    }
    if meta.len() > wav::MAX_AUDIO_UPLOAD_BYTES as u64 {
        return Err(format!(
            "{} is too large ({} bytes; maximum supported size is {} bytes)",
            path.display(),
            meta.len(),
            wav::MAX_AUDIO_UPLOAD_BYTES
        ));
    }
    let bytes =
        fs::read(path).map_err(|err| format!("failed reading {}: {err}", path.display()))?;
    wav::validate_wav_upload(&bytes, wav::MAX_AUDIO_UPLOAD_BYTES)
        .map_err(|err| format!("{}: {err}", path.display()))?;
    Ok(bytes)
}

fn run(cli: Cli) -> Result<(), String> {
    let mut cfg = ClientConfig::load()?;

    let command = cli
        .command
        .unwrap_or(Commands::Daemon { debug_keys: false });
    match command {
        Commands::Login => {
            auth::login(&cfg)?;
            println!("Signed in and stored session in OS keyring.");
        }
        Commands::Logout => {
            auth::logout()?;
            println!("Cleared stored Untyped session from OS keyring.");
        }
        Commands::Daemon { debug_keys } => {
            platform::run_daemon(cfg, debug_keys)?;
        }
        Commands::Start => {
            let reply = platform::send_daemon_command("start")?;
            println!("{reply}");
        }
        Commands::Stop => {
            let reply = platform::send_daemon_command("stop")?;
            println!("{reply}");
        }
        Commands::Toggle => {
            let reply = platform::send_daemon_command("toggle")?;
            println!("{reply}");
        }
        Commands::Cancel => {
            let reply = platform::send_daemon_command("cancel")?;
            println!("{reply}");
        }
        Commands::Dictate {
            file,
            style,
            app,
            no_emphasis,
            show_raw,
        } => {
            let resolved_style = match style {
                Some(raw) => parse_style_choice(&raw)?,
                None => cfg.default_style.clone(),
            };
            let bytes = read_validated_wav_file(&file)?;
            let opts = DictateOptions {
                style: resolved_style,
                app_name: app,
                emphasis: cfg.emphasis && !no_emphasis,
                preserve_terms: cfg.preserve_terms.clone(),
            };
            let resp = api::dictate_wav(&cfg, &bytes, &opts)?;
            if show_raw {
                println!("request_id: {}", resp.request_id);
                println!(
                    "backend:    {} (fallback={})",
                    resp.cleanup_backend.as_deref().unwrap_or("none"),
                    resp.cleanup_fallback_used
                );
                println!("raw:        {}", resp.raw_text);
                println!("clean:      {}", resp.text);
                if !resp.warnings.is_empty() {
                    eprintln!("warnings: {}", resp.warnings.join(", "));
                }
            } else {
                println!("{}", resp.text);
            }
        }
        Commands::Status => {
            let path = ClientConfig::config_path()?;
            let signed_in = auth::has_stored_session(&cfg);
            let daemon =
                platform::send_daemon_command("status").unwrap_or_else(|_| "stopped".to_string());
            let gateway = match api::check_gateway_health(&cfg) {
                api::GatewayHealth::Ready => "ready".to_string(),
                api::GatewayHealth::NotReady(reason) => format!("not ready ({reason})"),
                api::GatewayHealth::Unreachable(err) => format!("unreachable ({err})"),
            };
            println!("config:  {}", path.display());
            println!("gateway: {} [{}]", cfg.gateway_url, gateway);
            println!(
                "auth:    {}",
                if signed_in {
                    "signed in"
                } else {
                    "not signed in"
                }
            );
            println!("daemon:  {daemon}");
            println!("hotkey:  {}", cfg.macos_hotkey);
        }
        Commands::Config { action } => match action {
            ConfigAction::Show => {
                let text = serde_json::to_string_pretty(&cfg)
                    .map_err(|err| format!("failed formatting config: {err}"))?;
                println!("{text}");
            }
            ConfigAction::SetGateway { url } => {
                let validated = auth::validate_secure_endpoint_url(&url, "gateway_url")?;
                cfg.gateway_url = validated.trim_end_matches('/').to_string();
                let saved = cfg.save()?;
                println!("Updated gateway_url in {}", saved.display());
            }
            ConfigAction::SetAuth {
                issuer,
                client_id,
                audience,
            } => {
                let validated = auth::validate_secure_endpoint_url(&issuer, "oidc_issuer")?;
                cfg.oidc_issuer = validated.trim_end_matches('/').to_string();
                cfg.oidc_client_id = client_id;
                cfg.oidc_audience = audience;
                let saved = cfg.save()?;
                println!("Updated OIDC auth settings in {}", saved.display());
            }
            ConfigAction::SetHotkey { hotkey } => {
                let normalized = hotkey.trim().to_ascii_lowercase();
                if !matches!(
                    normalized.as_str(),
                    "right_option" | "left_option" | "right_command" | "fn"
                ) {
                    return Err(format!(
                        "unsupported hotkey '{hotkey}'; use right_option, left_option, right_command, or fn"
                    ));
                }
                cfg.macos_hotkey = normalized;
                let saved = cfg.save()?;
                println!("Updated macos_hotkey in {}", saved.display());
            }
            ConfigAction::SetStyle { style } => {
                cfg.default_style = parse_style_choice(&style)?;
                let saved = cfg.save()?;
                println!("Updated default_style in {}", saved.display());
            }
            ConfigAction::SetTerms { terms } => {
                cfg.preserve_terms = terms
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                let saved = cfg.save()?;
                println!("Updated preserve_terms in {}", saved.display());
            }
            ConfigAction::SetEmphasis { enabled } => {
                cfg.emphasis = parse_bool_flag(&enabled)?;
                let saved = cfg.save()?;
                println!("Updated emphasis={} in {}", cfg.emphasis, saved.display());
            }
        },
    }
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_general_and_auto_styles() {
        assert_eq!(
            parse_style_choice("general").unwrap(),
            Some("general".to_string())
        );
        assert_eq!(parse_style_choice("auto").unwrap(), None);
        assert_eq!(
            parse_style_choice("chat").unwrap(),
            Some("chat".to_string())
        );
        assert!(parse_style_choice("poetry").is_err());
    }

    #[test]
    fn rejects_invalid_or_empty_local_files_before_upload() {
        let dir = std::env::temp_dir().join(format!("untyped-main-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");

        let empty = dir.join("empty.wav");
        fs::write(&empty, b"").expect("write empty");
        assert!(read_validated_wav_file(&empty).is_err());

        let text = dir.join("secret.txt");
        fs::write(&text, b"not an audio recording").expect("write text");
        assert!(read_validated_wav_file(&text).is_err());

        let large = dir.join("oversized.wav");
        let file = fs::File::create(&large).unwrap();
        file.set_len(wav::MAX_AUDIO_UPLOAD_BYTES as u64 + 1)
            .unwrap();
        assert!(read_validated_wav_file(&large)
            .unwrap_err()
            .contains("too large"));
        assert!(read_validated_wav_file(&dir)
            .unwrap_err()
            .contains("not a regular file"));

        let valid = dir.join("valid.wav");
        let wav_bytes =
            wav::encode_pcm16_samples_as_wav(&[0, 120, -90, 40], wav::TARGET_SAMPLE_RATE);
        fs::write(&valid, &wav_bytes).expect("write valid wav");
        assert_eq!(
            read_validated_wav_file(&valid).expect("valid wav"),
            wav_bytes
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
