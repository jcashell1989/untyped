use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const DEFAULT_GATEWAY_URL: &str = "http://127.0.0.1:8000";
pub const DEFAULT_OIDC_ISSUER: &str = "";
pub const DEFAULT_OIDC_CLIENT_ID: &str = "untyped-client";
pub const DEFAULT_OIDC_AUDIENCE: &str = "untyped-api";
pub const DEFAULT_REDIRECT_URI: &str = "http://127.0.0.1:42137/callback";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ClientConfig {
    pub gateway_url: String,
    pub oidc_issuer: String,
    pub oidc_client_id: String,
    pub oidc_audience: String,
    pub redirect_uri: String,
    pub default_style: Option<String>,
    pub emphasis: bool,
    pub preserve_terms: Vec<String>,
    pub macos_hotkey: String,
    pub sound_cues: bool,
    pub restore_clipboard: bool,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            gateway_url: DEFAULT_GATEWAY_URL.to_string(),
            oidc_issuer: DEFAULT_OIDC_ISSUER.to_string(),
            oidc_client_id: DEFAULT_OIDC_CLIENT_ID.to_string(),
            oidc_audience: DEFAULT_OIDC_AUDIENCE.to_string(),
            redirect_uri: DEFAULT_REDIRECT_URI.to_string(),
            default_style: None,
            emphasis: true,
            preserve_terms: Vec::new(),
            macos_hotkey: "right_option".to_string(),
            sound_cues: true,
            restore_clipboard: true,
        }
    }
}

impl ClientConfig {
    pub fn config_path() -> Result<PathBuf, String> {
        let base = dirs::config_dir()
            .ok_or_else(|| "could not determine user config directory".to_string())?;
        Ok(base.join("untyped").join("config.json"))
    }

    pub fn load() -> Result<Self, String> {
        let path = Self::config_path()?;
        Self::load_from(&path)
    }

    pub fn load_from(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .map_err(|err| format!("failed reading {}: {err}", path.display()))?;
        serde_json::from_str(&raw)
            .map_err(|err| format!("invalid config {}: {err}", path.display()))
    }

    pub fn save(&self) -> Result<PathBuf, String> {
        let path = Self::config_path()?;
        self.save_to(&path)?;
        Ok(path)
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("failed creating {}: {err}", parent.display()))?;
        }
        let body = serde_json::to_string_pretty(self)
            .map_err(|err| format!("failed serializing config: {err}"))?;
        fs::write(path, format!("{body}\n"))
            .map_err(|err| format!("failed writing {}: {err}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_config_with_defaults() {
        let dir = std::env::temp_dir().join(format!(
            "untyped-cfg-test-{}",
            std::process::id()
        ));
        let path = dir.join("config.json");
        let cfg = ClientConfig::default();
        cfg.save_to(&path).expect("save config");
        let loaded = ClientConfig::load_from(&path).expect("load config");
        assert_eq!(loaded, cfg);
        let _ = fs::remove_dir_all(&dir);
    }
}
