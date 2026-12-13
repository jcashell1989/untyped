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
        /// Optional style override (chat, email, notes, code, raw)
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
    /// Set default formatting style (chat, email, notes, code, raw, or "auto")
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

fn run(cli: Cli) -> Result<(), String> {
    let mut cfg = ClientConfig::load()?;

    let command = cli.command.unwrap_or(Commands::Daemon { debug_keys: false });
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
            let bytes = fs::read(&file)
                .map_err(|err| format!("failed reading {}: {err}", file.display()))?;
            let opts = DictateOptions {
                style: style.or(cfg.default_style.clone()),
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
            let signed_in = auth::has_stored_session();
            let daemon = platform::send_daemon_command("status")
                .unwrap_or_else(|_| "stopped".to_string());
            let gateway = api::check_gateway_health(&cfg)
                .map(|_| "ready".to_string())
                .unwrap_or_else(|err| format!("unreachable ({err})"));
            println!("config:  {}", path.display());
            println!("gateway: {} [{}]", cfg.gateway_url, gateway);
            println!("auth:    {}", if signed_in { "signed in" } else { "not signed in" });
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
                let normalized = style.trim().to_ascii_lowercase();
                if normalized == "auto" || normalized.is_empty() {
                    cfg.default_style = None;
                } else if matches!(
                    normalized.as_str(),
                    "chat" | "email" | "notes" | "code" | "raw"
                ) {
                    cfg.default_style = Some(normalized);
                } else {
                    return Err(format!(
                        "unsupported style '{style}'; use auto, chat, email, notes, code, or raw"
                    ));
                }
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
