use kumo_core::crypto::MasterKey;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use thiserror::Error;

pub const KEYCHAIN_SERVICE: &str = "com.kumo.native";
pub const ACCOUNT_API_HASH: &str = "api_hash";
pub const ACCOUNT_SESSION: &str = "session";
pub const ACCOUNT_MASTER_KEY: &str = "master_key";

#[derive(Debug, Error)]
pub enum SecretError {
    #[error("Secret not found: {0}")]
    NotFound(String),
    #[error("Keychain error: {0}")]
    Backend(String),
    #[error("Invalid UTF-8 in secret: {0}")]
    Utf8(#[from] std::string::FromUtf8Error),
    #[error("Crypto error: {0}")]
    Crypto(#[from] kumo_core::crypto::CryptoError),
}

/// Abstract secret storage backed by macOS Keychain in production and in-memory in tests.
pub trait SecretStore: Send + Sync {
    fn get_bytes(&self, account: &str) -> Result<Option<Vec<u8>>, SecretError>;
    fn set_bytes(&self, account: &str, value: &[u8]) -> Result<(), SecretError>;
    fn delete(&self, account: &str) -> Result<(), SecretError>;

    fn get_string(&self, account: &str) -> Result<Option<String>, SecretError> {
        match self.get_bytes(account)? {
            Some(bytes) => Ok(Some(String::from_utf8(bytes)?)),
            None => Ok(None),
        }
    }

    fn set_string(&self, account: &str, value: &str) -> Result<(), SecretError> {
        self.set_bytes(account, value.as_bytes())
    }

    fn get_api_hash(&self) -> Result<Option<String>, SecretError> {
        self.get_string(ACCOUNT_API_HASH)
    }

    fn set_api_hash(&self, api_hash: &str) -> Result<(), SecretError> {
        self.set_string(ACCOUNT_API_HASH, api_hash)
    }

    fn get_master_key(&self) -> Result<Option<MasterKey>, SecretError> {
        match self.get_string(ACCOUNT_MASTER_KEY)? {
            Some(b64) if !b64.is_empty() => Ok(Some(MasterKey::from_base64(&b64)?)),
            _ => Ok(None),
        }
    }

    fn set_master_key(&self, key: &MasterKey) -> Result<(), SecretError> {
        self.set_string(ACCOUNT_MASTER_KEY, &key.to_base64())
    }

    fn delete_master_key(&self) -> Result<(), SecretError> {
        self.delete(ACCOUNT_MASTER_KEY)
    }
}

/// macOS Keychain secret store using `Security.framework`.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone)]
pub struct MacOsKeychain {
    service: String,
}

#[cfg(target_os = "macos")]
impl Default for MacOsKeychain {
    fn default() -> Self {
        Self::new(KEYCHAIN_SERVICE)
    }
}

#[cfg(target_os = "macos")]
impl MacOsKeychain {
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }
}

#[cfg(target_os = "macos")]
impl SecretStore for MacOsKeychain {
    fn get_bytes(&self, account: &str) -> Result<Option<Vec<u8>>, SecretError> {
        use security_framework::passwords::get_generic_password;
        match get_generic_password(&self.service, account) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.code() == -25300 => Ok(None), // errSecItemNotFound
            Err(e) => Err(SecretError::Backend(e.to_string())),
        }
    }

    fn set_bytes(&self, account: &str, value: &[u8]) -> Result<(), SecretError> {
        use security_framework::passwords::set_generic_password;
        set_generic_password(&self.service, account, value)
            .map_err(|e| SecretError::Backend(e.to_string()))
    }

    fn delete(&self, account: &str) -> Result<(), SecretError> {
        use security_framework::passwords::delete_generic_password;
        match delete_generic_password(&self.service, account) {
            Ok(()) => Ok(()),
            Err(e) if e.code() == -25300 => Ok(()), // errSecItemNotFound
            Err(e) => Err(SecretError::Backend(e.to_string())),
        }
    }
}

/// In-memory secret store for tests or ephemeral sessions.
#[derive(Debug, Default)]
pub struct MemorySecretStore {
    map: Mutex<HashMap<String, Vec<u8>>>,
}

impl SecretStore for MemorySecretStore {
    fn get_bytes(&self, account: &str) -> Result<Option<Vec<u8>>, SecretError> {
        let guard = self
            .map
            .lock()
            .map_err(|_| SecretError::Backend("lock poisoned".to_string()))?;
        Ok(guard.get(account).cloned())
    }

    fn set_bytes(&self, account: &str, value: &[u8]) -> Result<(), SecretError> {
        let mut guard = self
            .map
            .lock()
            .map_err(|_| SecretError::Backend("lock poisoned".to_string()))?;
        guard.insert(account.to_string(), value.to_vec());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), SecretError> {
        let mut guard = self
            .map
            .lock()
            .map_err(|_| SecretError::Backend("lock poisoned".to_string()))?;
        guard.remove(account);
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedChannel {
    pub id: String,
    pub hash: String,
    pub title: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WriteMode {
    #[default]
    Direct,
    Cache,
}

/// Private application configuration. Proxy URLs can contain credentials.
/// Secrets (`api_hash`, Telegram `session`, `master_key`) live exclusively in macOS Keychain.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub api_id: Option<i32>,
    #[serde(default)]
    pub channel: Option<SavedChannel>,
    #[serde(default)]
    pub last_backup_msg_id: Option<i64>,
    #[serde(default)]
    pub encrypt_enabled: bool,
    #[serde(default)]
    pub mount_point: Option<PathBuf>,
    #[serde(default)]
    pub cache_dir: Option<PathBuf>,
    #[serde(default = "default_read_cache_mb")]
    pub read_cache_mb: u64,
    #[serde(default)]
    pub write_mode: WriteMode,
    #[serde(default = "default_sync_interval_min")]
    pub sync_interval_min: u64,
    #[serde(default, skip_serializing)]
    pub proxy_url: Option<String>,
    #[serde(default)]
    pub community: Option<SavedChannel>,
}

fn default_read_cache_mb() -> u64 {
    512
}

fn default_sync_interval_min() -> u64 {
    15
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            api_id: None,
            channel: None,
            last_backup_msg_id: None,
            encrypt_enabled: false,
            mount_point: None,
            cache_dir: None,
            read_cache_mb: default_read_cache_mb(),
            write_mode: WriteMode::Direct,
            sync_interval_min: default_sync_interval_min(),
            proxy_url: None,
            community: None,
        }
    }
}

impl AppConfig {
    pub fn default_data_dir() -> PathBuf {
        dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Kumo")
    }

    pub fn default_mount_point() -> PathBuf {
        Self::default_mount_point_for(None)
    }

    /// Friendly direct Finder folder name: `~/@<username>` if the user has a Telegram username,
    /// otherwise `~/Kumo`.
    pub fn default_mount_point_for(username: Option<&str>) -> PathBuf {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        if let Some(u) = username {
            let trimmed = u.trim().trim_start_matches('@');
            if !trimmed.is_empty()
                && trimmed
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return home.join(format!("@{trimmed}"));
            }
        }
        home.join("Kumo")
    }

    pub fn config_path(data_dir: &Path) -> PathBuf {
        data_dir.join("config.json")
    }

    pub fn index_path(data_dir: &Path) -> PathBuf {
        data_dir.join("indice.json")
    }

    pub fn base_index_path(data_dir: &Path) -> PathBuf {
        data_dir.join("indice-base.json")
    }

    pub fn socket_path(data_dir: &Path) -> PathBuf {
        data_dir.join("daemon.sock")
    }

    fn proxy_account(data_dir: &Path) -> String {
        use sha2::{Digest, Sha256};
        let path = data_dir
            .canonicalize()
            .unwrap_or_else(|_| data_dir.to_owned());
        format!(
            "proxy-{}",
            hex::encode(Sha256::digest(path.as_os_str().as_encoded_bytes()))
        )
    }

    pub fn load(data_dir: &Path) -> anyhow::Result<Self> {
        Self::load_with(data_dir, &MacOsKeychain::default())
    }

    fn load_with(data_dir: &Path, secrets: &dyn SecretStore) -> anyhow::Result<Self> {
        let path = Self::config_path(data_dir);
        if !path.try_exists()? {
            return Ok(Self::default());
        }
        let doc: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
        let saved = doc
            .get("proxy_in_keychain")
            .and_then(|v| v.as_bool())
            .unwrap_or_default();
        let mut cfg: Self = serde_json::from_value(doc)?;
        if saved {
            cfg.proxy_url = Some(
                secrets
                    .get_string(&Self::proxy_account(data_dir))?
                    .ok_or_else(|| anyhow::anyhow!("Proxy settings missing from Keychain"))?,
            );
        } else if cfg.proxy_url.is_some() {
            // Migrate on first open only after the Keychain write succeeds.
            cfg.save_with(data_dir, secrets)?;
        }
        Ok(cfg)
    }

    pub fn save(&self, data_dir: &Path) -> anyhow::Result<()> {
        self.save_with(data_dir, &MacOsKeychain::default())
    }

    fn save_with(&self, data_dir: &Path, secrets: &dyn SecretStore) -> anyhow::Result<()> {
        fs::create_dir_all(data_dir)?;
        let p = Self::config_path(data_dir);
        let tmp = p.with_extension("json.tmp");
        let account = Self::proxy_account(data_dir);
        let mut doc = serde_json::to_value(self)?;
        let mut clear = false;
        if let Some(url) = self.proxy_url.as_deref() {
            if secrets.get_string(&account)?.as_deref() != Some(url) {
                secrets.set_string(&account, url)?;
            }
            doc["proxy_in_keychain"] = serde_json::Value::Bool(true);
        } else if p.try_exists()? {
            let previous: serde_json::Value = serde_json::from_slice(&fs::read(&p)?)?;
            clear = previous["proxy_in_keychain"].as_bool().unwrap_or(false);
        }
        let text = serde_json::to_string_pretty(&doc)?;
        let mut options = fs::OpenOptions::new();
        options.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        std::io::Write::write_all(&mut file, text.as_bytes())?;
        drop(file);
        fs::rename(&tmp, &p)?;
        if clear {
            secrets.delete(&account)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn migrates_proxy_without_serializing_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let path = AppConfig::config_path(dir.path());
        let store = MemorySecretStore::default();
        let url = "socks5://proxy.example.org:1080";
        fs::write(&path, serde_json::json!({"proxy_url":url}).to_string()).unwrap();
        let mut cfg = AppConfig::load_with(dir.path(), &store).unwrap();
        assert_eq!(cfg.proxy_url.as_deref(), Some(url));
        assert!(!fs::read_to_string(&path).unwrap().contains(url));
        let reloaded = AppConfig::load_with(dir.path(), &store).unwrap();
        assert_eq!(reloaded.proxy_url, cfg.proxy_url);
        cfg.proxy_url = None;
        cfg.save_with(dir.path(), &store).unwrap();
        assert!(
            store
                .get_string(&AppConfig::proxy_account(dir.path()))
                .unwrap()
                .is_none()
        );
    }
}
