use std::fs;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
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
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to overwrite symlinked config {}",
                    path.display()
                ));
            }
        }
        let parent = path
            .parent()
            .ok_or_else(|| format!("config path {} has no parent directory", path.display()))?;
        #[cfg(unix)]
        {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(|err| format!("failed creating {}: {err}", parent.display()))?;
            let dir_meta = fs::symlink_metadata(parent)
                .map_err(|err| format!("failed inspecting {}: {err}", parent.display()))?;
            if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
                return Err(format!(
                    "config directory {} must be a real directory",
                    parent.display()
                ));
            }
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        #[cfg(not(unix))]
        {
            fs::create_dir_all(parent)
                .map_err(|err| format!("failed creating {}: {err}", parent.display()))?;
        }

        let body = serde_json::to_string_pretty(self)
            .map_err(|err| format!("failed serializing config: {err}"))?;
        let payload = format!("{body}\n");

        #[cfg(unix)]
        {
            let mut nonce = [0u8; 6];
            getrandom::fill(&mut nonce)
                .map_err(|err| format!("failed generating temp config nonce: {err}"))?;
            let mut suffix = String::with_capacity(12);
            for b in nonce {
                suffix.push_str(&format!("{b:02x}"));
            }
            let file_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("config.json");
            let tmp_path = parent.join(format!(".{file_name}.tmp-{}-{suffix}", std::process::id()));
            let mut tmp_file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp_path)
                .map_err(|err| {
                    format!("failed creating temp config {}: {err}", tmp_path.display())
                })?;
            if let Err(err) = tmp_file
                .write_all(payload.as_bytes())
                .and_then(|()| tmp_file.sync_all())
            {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!("failed writing {}: {err}", tmp_path.display()));
            }
            drop(tmp_file);
            if let Err(err) = fs::rename(&tmp_path, path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!("failed replacing {}: {err}", path.display()));
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            fs::write(path, payload)
                .map_err(|err| format!("failed writing {}: {err}", path.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_config_with_defaults_and_private_permissions() {
        let dir = std::env::temp_dir().join(format!("untyped-cfg-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("config.json");
        let cfg = ClientConfig::default();
        cfg.save_to(&path).expect("save config");
        let loaded = ClientConfig::load_from(&path).expect("load config");
        assert_eq!(loaded, cfg);

        #[cfg(unix)]
        {
            let dir_mode = fs::symlink_metadata(&dir)
                .expect("dir meta")
                .permissions()
                .mode()
                & 0o777;
            let file_mode = fs::symlink_metadata(&path)
                .expect("file meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);

            let outside = dir.join("outside.json");
            fs::write(&outside, "{}").expect("write sentinel");
            let sym = dir.join("sym-config.json");
            std::os::unix::fs::symlink(&outside, &sym).expect("create symlink");
            assert!(cfg.save_to(&sym).is_err());
            assert_eq!(fs::read_to_string(&outside).unwrap(), "{}");
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
