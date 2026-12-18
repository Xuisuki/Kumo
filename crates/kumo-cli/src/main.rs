mod ipc;
mod launchd;
mod sync_engine;

use anyhow::{Context, anyhow};
use clap::{Parser, Subcommand, ValueEnum};
use ipc::{
    DaemonStatus, EncryptionStatus, QrState, RpcHandler, SharedDaemonStatus, call_daemon,
    run_ipc_server,
};
use kumo_core::crypto::{create_vault, open_vault, wrap_key};
use kumo_core::index::{IndexStore, base_of, norm, parent_of};
use kumo_core::sync::{folder_channel_for, root_folder_of};
use kumo_tg::keychain::{AppConfig, MacOsKeychain, SecretStore, WriteMode};
use kumo_tg::qr::render_qr_terminal;
use kumo_tg::storage::{QrLoginOutcome, StorageBackend, TelegramStorage};
use kumo_vfs::fs::{KumoFs, VfsConfig};
use kumo_vfs::mount::{MountHandle, unmount_macos};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sync_engine::SyncEngine;
use tokio::sync::{Mutex, Notify, RwLock, watch};
use tracing::{info, warn};

#[derive(Parser)]
#[command(
    name = "kumo",
    version,
    about = "Kumo — native macOS Telegram Cloud Drive (NFSv3, no kext, no Electron)"
)]
struct Cli {
    /// Override data directory (default: ~/Library/Application Support/Kumo)
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliWriteMode {
    Direct,
    Cache,
}

impl From<CliWriteMode> for WriteMode {
    fn from(v: CliWriteMode) -> Self {
        match v {
            CliWriteMode::Direct => WriteMode::Direct,
            CliWriteMode::Cache => WriteMode::Cache,
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Sign in to Telegram (QR code in terminal by default, or --phone with SMS/2FA)
    Login {
        #[arg(long)]
        api_id: Option<i32>,
        #[arg(long)]
        api_hash: Option<String>,
        /// Use phone number login instead of QR code (e.g. +15550000000)
        #[arg(long)]
        phone: Option<String>,
        /// Optional SOCKS5 proxy URL (e.g. socks5://127.0.0.1:1080)
        #[arg(long)]
        proxy: Option<String>,
    },
    /// Mount Kumo drive in Finder via local NFSv3 server (Ctrl+C cleanly unmounts)
    Mount {
        /// Mount directory (default: ~/@username or ~/Kumo; no sudo required)
        #[arg(long)]
        mountpoint: Option<PathBuf>,
        /// Write buffering mode: direct (delete temp after upload) or cache (warm read cache)
        #[arg(long, value_enum)]
        write_mode: Option<CliWriteMode>,
        /// In-memory LRU read cache size in MiB
        #[arg(long)]
        read_cache_mb: Option<u64>,
        /// Open mounted folder in Finder automatically
        #[arg(long)]
        open: bool,
        /// Optional SOCKS5 proxy URL override (e.g. socks5://127.0.0.1:1080)
        #[arg(long)]
        proxy: Option<String>,
    },
    /// View, set, or clear SOCKS5 proxy for Telegram MTProto connections
    Proxy {
        /// SOCKS5 URL (e.g. socks5://127.0.0.1:1080 or socks5://user:pass@host:port)
        url: Option<String>,
        /// Remove saved proxy and connect directly
        #[arg(long)]
        clear: bool,
    },
    /// Unmount Kumo volume cleanly
    Unmount {
        #[arg(long)]
        mountpoint: Option<PathBuf>,
    },
    /// Show connection, mount, encryption, and index status
    Status {
        /// Print JSON output
        #[arg(long)]
        json: bool,
    },
    /// Synchronize index, folder-channels, and selected Telegram chats
    Sync,
    /// Manage client-side AES-256-CTR encryption & scrypt+AES-256-GCM key vault
    Encrypt {
        #[command(subcommand)]
        action: EncryptAction,
    },
    /// Force backup of pinned kumo-index.json to Telegram channel
    Backup,
    /// Copy folders to new channels and retain the original channels
    RebuildFolders {
        /// Preview the saved local index without contacting Telegram or the daemon
        #[arg(long)]
        dry_run: bool,
    },
    /// Sign out of Telegram and clear Keychain secrets
    Logout,
    /// Manage background LaunchAgent daemon
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// List remote files/folders in Kumo index
    Ls {
        #[arg(default_value = "/")]
        path: String,
    },
    /// Upload a local file to Kumo (splits >1.9 GiB, encrypts if enabled)
    Put {
        local_file: PathBuf,
        remote_path: Option<String>,
    },
    /// Download a remote file from Kumo (decrypts on the fly, verifies SHA-256)
    Get {
        remote_path: String,
        local_out: PathBuf,
    },
    /// Create a folder in Kumo
    Mkdir { remote_path: String },
    /// Remove a file or folder from Kumo
    Rm { remote_path: String },
    /// Move or rename a file or folder (metadata-only)
    Mv { from: String, to: String },
}

#[derive(Subcommand)]
enum EncryptAction {
    /// Show encryption status
    Status,
    /// Enable encryption for upcoming uploads (creates vault if none exists)
    Enable,
    /// Unlock an existing encryption vault on this Mac
    Unlock,
    /// Disable encryption for new uploads (existing encrypted files remain readable)
    Disable,
    /// Change encryption vault password (re-wraps master key without re-uploading files)
    Passwd,
}

#[derive(Subcommand)]
enum DaemonAction {
    /// Run background daemon with auto-mount, periodic sync, and Unix socket IPC
    Run {
        #[arg(long)]
        mountpoint: Option<PathBuf>,
        /// Optional SOCKS5 proxy URL override
        #[arg(long)]
        proxy: Option<String>,
    },
    /// Install & start macOS LaunchAgent (~/Library/LaunchAgents/com.kumo.daemon.plist)
    Install {
        #[arg(long)]
        mountpoint: Option<PathBuf>,
    },
    /// Stop & remove macOS LaunchAgent
    Uninstall,
}

fn keychain() -> Arc<dyn SecretStore> {
    Arc::new(MacOsKeychain::default())
}

fn prompt_line(prompt: &str) -> anyhow::Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut s = String::new();
    io::stdin().read_line(&mut s)?;
    Ok(s.trim().to_string())
}

fn prompt_secret(prompt: &str) -> anyhow::Result<String> {
    Ok(rpassword::prompt_password(prompt)?)
}

fn load_or_ask_credentials(
    cfg: &mut AppConfig,
    secrets: &Arc<dyn SecretStore>,
    cli_api_id: Option<i32>,
    cli_api_hash: Option<String>,
    data_dir: &Path,
) -> anyhow::Result<(i32, String)> {
    let api_id = match cli_api_id.or(cfg.api_id) {
        Some(id) => id,
        None => {
            let s = prompt_line("Telegram api_id (from https://my.telegram.org): ")?;
            s.parse::<i32>()
                .context("api_id must be a positive integer")?
        }
    };
    let api_hash = match cli_api_hash
        .or_else(|| secrets.get_api_hash().ok().flatten())
        .filter(|s| !s.is_empty())
    {
        Some(h) => h.trim().to_lowercase(),
        None => prompt_secret("Telegram api_hash (stored in macOS Keychain): ")?
            .trim()
            .to_lowercase(),
    };
    if api_hash.len() != 32 || !api_hash.chars().all(|c| c.is_ascii_hexdigit()) {
        anyhow::bail!("api_hash must be 32 hexadecimal characters");
    }

    cfg.api_id = Some(api_id);
    cfg.save(data_dir)?;
    secrets.set_api_hash(&api_hash)?;
    Ok((api_id, api_hash))
}

fn normalize_proxy_url(raw: Option<&str>) -> anyhow::Result<Option<String>> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if kumo_tg::mtproxy::MtProxyConfig::is_mtproxy_url(s) {
        // Validate MTProxy link (`tg://proxy?server=...&port=...&secret=...` or `https://t.me/proxy?...`)
        kumo_tg::mtproxy::MtProxyConfig::parse(s)?;
        return Ok(Some(s.to_string()));
    }
    let normalized = if s.contains("://") {
        s.to_string()
    } else {
        format!("socks5://{s}")
    };
    if !normalized.starts_with("socks5://") && !normalized.starts_with("socks5h://") {
        anyhow::bail!(
            "Proxy URL must be a Telegram MTProxy link (tg://proxy?... / https://t.me/proxy?...) or socks5://host:port"
        );
    }
    Ok(Some(normalized))
}

async fn connect_authorized(
    data_dir: &Path,
    secrets: &Arc<dyn SecretStore>,
) -> anyhow::Result<(Arc<TelegramStorage>, AppConfig, Arc<RwLock<IndexStore>>)> {
    let sock = AppConfig::socket_path(data_dir);
    if sock.exists() && call_daemon(&sock, "status", Value::Null).await.is_ok() {
        anyhow::bail!(
            "Kumo daemon is already connected to Telegram. Stop Kumo first or use daemon IPC commands (status/sync/backup) to avoid AUTH_KEY_DUPLICATED."
        );
    }
    let mut cfg = AppConfig::load(data_dir)?;
    let api_id = cfg
        .api_id
        .ok_or_else(|| anyhow!("Not configured. Run `kumo login` first."))?;
    let api_hash = secrets
        .get_api_hash()?
        .ok_or_else(|| anyhow!("api_hash missing in Keychain. Run `kumo login` first."))?;

    let tg = Arc::new(TelegramStorage::connect_with_proxy(
        api_id,
        api_hash,
        Arc::clone(secrets),
        false,
        cfg.proxy_url.clone(),
    )?);
    if !tg.is_authorized().await? {
        anyhow::bail!("Telegram session is not authorized. Run `kumo login`.");
    }

    let (ch, created) = tg.ensure_channel(cfg.channel.as_ref()).await?;
    cfg.channel = Some(ch);
    if let Ok(Some(comm)) = tg.ensure_community(cfg.community.as_ref()).await {
        cfg.community = Some(comm);
    }
    cfg.save(data_dir)?;

    let mut store = IndexStore::new(AppConfig::index_path(data_dir));
    store.load()?;
    let index = Arc::new(RwLock::new(store));

    if !created {
        let cfg_arc = Arc::new(RwLock::new(cfg.clone()));
        let storage_dyn: Arc<dyn StorageBackend> = tg.clone();
        let sync = SyncEngine::new(
            data_dir.to_path_buf(),
            index.clone(),
            storage_dyn,
            cfg_arc.clone(),
        );
        sync.pull_and_merge().await?;
        cfg = cfg_arc.read().await.clone();
    }

    // Load master encryption key from macOS Keychain if it matches vault id
    if let Ok(Some(mk)) = secrets.get_master_key() {
        let vault_ok = {
            let idx = index.read().await;
            idx.key_vault()
                .is_none_or(|v| v.id.is_empty() || v.id == mk.id())
        };
        if vault_ok {
            tg.set_master_key(Some(mk)).await;
        }
    }

    Ok((tg, cfg, index))
}

async fn cmd_login(
    data_dir: &Path,
    api_id: Option<i32>,
    api_hash: Option<String>,
    phone: Option<String>,
    proxy: Option<String>,
) -> anyhow::Result<()> {
    let secrets = keychain();
    let mut cfg = AppConfig::load(data_dir)?;
    if let Some(p) = proxy {
        cfg.proxy_url = normalize_proxy_url(Some(&p))?;
    }
    let (api_id, api_hash) =
        load_or_ask_credentials(&mut cfg, &secrets, api_id, api_hash, data_dir)?;

    let tg = TelegramStorage::connect_with_proxy(
        api_id,
        api_hash,
        Arc::clone(&secrets),
        true,
        cfg.proxy_url.clone(),
    )?;

    if let Some(phone_num) = phone {
        let token = tg.request_login_code(&phone_num).await?;
        let code = prompt_line("Enter the Telegram login code: ")?;
        match tg.sign_in_with_code(&token, &code).await {
            Ok(()) => {}
            Err(kumo_tg::SignInError::PasswordRequired(pwd_token)) => {
                if let Some(hint) = pwd_token.hint() {
                    println!("2FA password hint: {hint}");
                }
                let pw = prompt_secret("Enter Telegram 2FA password: ")?;
                tg.check_password(pwd_token, &pw)
                    .await
                    .map_err(|e| anyhow!("2FA check failed: {e}"))?;
            }
            Err(e) => anyhow::bail!("Sign in failed: {e}"),
        }
    } else {
        println!("Scan this QR code in Telegram (Settings > Devices > Link Desktop Device):");
        println!("Press Ctrl+C to cancel.\n");
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let cancel_signal = tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            let _ = cancel_tx.send(true);
        });

        let outcome = tg
            .qr_login(
                |url, _expires| {
                    if let Ok(art) = render_qr_terminal(&url) {
                        println!("\x1b[2J\x1b[HScan QR in Telegram > Settings > Devices > Link Desktop Device:\n");
                        println!("{art}");
                    } else {
                        eprintln!("Could not render QR code. Waiting for the next code.");
                    }
                },
                cancel_rx,
            )
            .await?;
        cancel_signal.abort();

        match outcome {
            QrLoginOutcome::Authorized => {}
            QrLoginOutcome::PasswordRequired => {
                let pwd_token = tg.get_password_token().await?;
                if let Some(hint) = pwd_token.hint() {
                    println!("2FA password hint: {hint}");
                }
                let pw = prompt_secret("Enter Telegram 2FA password: ")?;
                tg.check_password(pwd_token, &pw)
                    .await
                    .map_err(|e| anyhow!("2FA check failed: {e}"))?;
            }
            QrLoginOutcome::Cancelled => {
                println!("QR login cancelled.");
                tg.disconnect().await;
                return Ok(());
            }
        }
    }

    let me = tg.me().await?;
    println!("Signed in as {} (@{}, id={})", me.name, me.username, me.id);

    let (channel, created) = tg.ensure_channel(cfg.channel.as_ref()).await?;
    cfg.channel = Some(channel.clone());
    cfg.save(data_dir)?;
    println!(
        "{} channel '{}' (id={})",
        if created { "Created" } else { "Found" },
        channel.title,
        channel.id
    );

    tg.disconnect().await;
    Ok(())
}

async fn cmd_ls(data_dir: &Path, remote_path: &str) -> anyhow::Result<()> {
    let secrets = keychain();
    let (tg, _cfg, index) = connect_authorized(data_dir, &secrets).await?;
    let p = norm(remote_path);
    {
        let idx = index.read().await;
        let Some(node) = idx.get(&p) else {
            anyhow::bail!("Not found: {p}");
        };
        if node.is_file() {
            println!("{:>12}  {}", node.file_size(), node.path);
        } else {
            let mut items = idx.list(&p);
            items.sort_by(|a, b| a.path.cmp(&b.path));
            for item in items {
                let kind = if item.is_dir() { "DIR " } else { "FILE" };
                let enc = if item.file_parts().iter().any(|pt| pt.cx.is_some()) {
                    "🔒"
                } else {
                    "  "
                };
                println!(
                    "{kind} {enc} {:>12}  {}",
                    item.file_size(),
                    base_of(&item.path)
                );
            }
        }
    }
    tg.disconnect().await;
    Ok(())
}

async fn cmd_put(
    data_dir: &Path,
    local_file: &Path,
    remote_path: Option<String>,
) -> anyhow::Result<()> {
    let secrets = keychain();
    let (tg, cfg, index) = connect_authorized(data_dir, &secrets).await?;

    let meta = tokio::fs::metadata(local_file).await?;
    if !meta.is_file() {
        anyhow::bail!("{} is not a regular file", local_file.display());
    }
    let size = meta.len();

    let remote = match remote_path {
        Some(r) => norm(&r),
        None => format!(
            "/{}",
            local_file
                .file_name()
                .ok_or_else(|| anyhow!("Invalid local filename"))?
                .to_string_lossy()
        ),
    };

    // Ensure parent directories exist
    {
        let mut idx = index.write().await;
        idx.mkdirp(&parent_of(&remote), true)?;
    }

    // Compute local SHA-256
    let local_bytes_sha = sha256_file(local_file).await?;

    let target_channel = {
        let idx = index.read().await;
        root_folder_of(&remote)
            .and_then(|top| folder_channel_for(&idx, &top))
            .filter(|e| !e.is_off())
            .map(|e| e.channel_ref)
    };

    let encrypt = cfg.encrypt_enabled;
    println!(
        "Uploading {} ({size} bytes{}) -> {remote}",
        local_file.display(),
        if encrypt { ", encrypted" } else { "" }
    );

    let parts = tg
        .upload_file(&remote, local_file, target_channel.as_ref(), encrypt)
        .await?;

    let old_parts = {
        let mut idx = index.write().await;
        let old = idx.put_file(&remote, size, parts, None)?;
        idx.save_now()?;
        old
    };

    let cfg_arc = Arc::new(RwLock::new(cfg));
    let sync = SyncEngine::new(data_dir.to_path_buf(), index.clone(), tg.clone(), cfg_arc);
    sync.backup_index().await?;
    sync.delete_orphans(&old_parts).await;

    println!("Uploaded OK. SHA-256: {local_bytes_sha}");
    tg.disconnect().await;
    Ok(())
}

async fn cmd_get(data_dir: &Path, remote_path: &str, local_out: &Path) -> anyhow::Result<()> {
    let secrets = keychain();
    let (tg, _cfg, index) = connect_authorized(data_dir, &secrets).await?;

    let p = norm(remote_path);
    let node = {
        let idx = index.read().await;
        idx.get(&p)
            .cloned()
            .ok_or_else(|| anyhow!("Remote file not found: {p}"))?
    };
    if node.is_dir() {
        anyhow::bail!("{p} is a directory");
    }

    let size = node.file_size();
    let parts = node.file_parts().to_vec();
    if let Some(parent) = local_out.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await?;
    }

    let mut out_file = tokio::fs::File::create(local_out).await?;
    let mut hasher = Sha256::new();
    let mut offset = 0u64;
    let step = 4 * 1024 * 1024usize; // 4 MiB streaming batches

    while offset < size {
        let want = ((size - offset) as usize).min(step);
        let chunk = tg.read_range(&parts, offset, want).await?;
        if chunk.is_empty() {
            break;
        }
        hasher.update(&chunk);
        tokio::io::AsyncWriteExt::write_all(&mut out_file, &chunk).await?;
        offset += chunk.len() as u64;
    }
    tokio::io::AsyncWriteExt::flush(&mut out_file).await?;

    let sha = hex::encode(hasher.finalize());
    println!(
        "Downloaded {p} ({offset} bytes) -> {} | SHA-256: {sha}",
        local_out.display()
    );
    tg.disconnect().await;
    Ok(())
}

async fn cmd_encrypt(data_dir: &Path, action: EncryptAction) -> anyhow::Result<()> {
    let secrets = keychain();
    let (tg, mut cfg, index) = connect_authorized(data_dir, &secrets).await?;

    match action {
        EncryptAction::Status => {
            let vault = index.read().await.key_vault();
            println!(
                "Encryption enabled: {}, Vault exists: {}, Unlocked on this Mac: {}",
                cfg.encrypt_enabled,
                vault.is_some(),
                tg.has_master_key()
            );
        }
        EncryptAction::Enable => {
            let vault = index.read().await.key_vault();
            let mk = if let Some(v) = vault {
                if let Some(existing) = tg.master_key().await {
                    existing
                } else {
                    let pw = prompt_secret("Enter existing encryption password: ")?;
                    open_vault(&v, &pw)?
                }
            } else {
                let pw = prompt_secret("Create encryption password (min 6 chars): ")?;
                let pw2 = prompt_secret("Confirm encryption password: ")?;
                if pw != pw2 {
                    anyhow::bail!("Passwords do not match");
                }
                let (key, new_vault) = create_vault(&pw)?;
                let mut idx = index.write().await;
                idx.set_key_vault(&new_vault);
                idx.save_now()?;
                key
            };
            secrets.set_master_key(&mk)?;
            tg.set_master_key(Some(mk)).await;
            cfg.encrypt_enabled = true;
            cfg.save(data_dir)?;

            let sync = SyncEngine::new(
                data_dir.to_path_buf(),
                index.clone(),
                tg.clone(),
                Arc::new(RwLock::new(cfg)),
            );
            sync.backup_index().await?;
            println!("Encryption enabled. Master key stored in macOS Keychain.");
        }
        EncryptAction::Unlock => {
            let vault = index
                .read()
                .await
                .key_vault()
                .ok_or_else(|| anyhow!("No encryption vault exists in this account"))?;
            let pw = prompt_secret("Enter encryption password: ")?;
            let mk = open_vault(&vault, &pw)?;
            secrets.set_master_key(&mk)?;
            tg.set_master_key(Some(mk)).await;
            println!("Encryption vault unlocked. Master key stored in macOS Keychain.");
        }
        EncryptAction::Disable => {
            cfg.encrypt_enabled = false;
            cfg.save(data_dir)?;
            println!(
                "Encryption disabled for new uploads (existing encrypted files remain readable)."
            );
        }
        EncryptAction::Passwd => {
            let vault = index
                .read()
                .await
                .key_vault()
                .ok_or_else(|| anyhow!("Encryption is not enabled yet"))?;
            let current = prompt_secret("Current encryption password: ")?;
            let mk = open_vault(&vault, &current)?;
            let next = prompt_secret("New encryption password (min 6 chars): ")?;
            let next2 = prompt_secret("Confirm new password: ")?;
            if next != next2 {
                anyhow::bail!("Passwords do not match");
            }
            let rewrapped = wrap_key(&mk, &next)?;
            {
                let mut idx = index.write().await;
                idx.set_key_vault(&rewrapped);
                idx.save_now()?;
            }
            let sync = SyncEngine::new(
                data_dir.to_path_buf(),
                index.clone(),
                tg.clone(),
                Arc::new(RwLock::new(cfg)),
            );
            sync.backup_index().await?;
            println!("Encryption password updated.");
        }
    }

    tg.disconnect().await;
    Ok(())
}

// ---------- Daemon + Mount runtime with Unix Socket JSON-RPC ----------

struct ConnectedRuntime {
    tg: Arc<TelegramStorage>,
    index: Arc<RwLock<IndexStore>>,
    sync: Arc<SyncEngine>,
    fs: Arc<KumoFs>,
    mount_handle: Mutex<Option<MountHandle>>,
    mount_point: PathBuf,
    host_label: String,
}

struct AuthFlowState {
    qr_cancel: Option<watch::Sender<bool>>,
    qr_task: Option<tokio::task::JoinHandle<()>>,
    pending_phone: Option<(Arc<TelegramStorage>, kumo_tg::LoginToken)>,
    pending_2fa: Option<(Arc<TelegramStorage>, kumo_tg::PasswordToken)>,
}

impl AuthFlowState {
    fn new() -> Self {
        Self {
            qr_cancel: None,
            qr_task: None,
            pending_phone: None,
            pending_2fa: None,
        }
    }
}

struct DaemonController {
    data_dir: PathBuf,
    secrets: Arc<dyn SecretStore>,
    config: Arc<RwLock<AppConfig>>,
    runtime: RwLock<Option<Arc<ConnectedRuntime>>>,
    retry_at: Mutex<Option<Instant>>,
    status: SharedDaemonStatus,
    shutdown_tx: watch::Sender<bool>,
    reconnect_notify: Arc<Notify>,
    auth_flow: Arc<Mutex<AuthFlowState>>,
}

fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() {
                total = total.saturating_add(dir_size_bytes(&p));
            }
        }
    }
    total
}

fn clear_dir_contents(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut freed = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                freed = freed.saturating_add(meta.len());
                let _ = std::fs::remove_file(&p);
            } else if meta.is_dir() {
                freed = freed.saturating_add(dir_size_bytes(&p));
                let _ = std::fs::remove_dir_all(&p);
            }
        }
    }
    freed
}

fn read_daemon_log_tail(max_lines: usize) -> Vec<String> {
    let mut candidates = Vec::new();
    if let Ok(dir) = launchd::log_dir() {
        candidates.push(dir.join("daemon.log"));
        candidates.push(dir.join("daemon.out.log"));
        candidates.push(dir.join("daemon.err.log"));
    }

    let best = candidates
        .into_iter()
        .filter_map(|p| {
            let meta = std::fs::metadata(&p).ok()?;
            if meta.len() == 0 {
                return None;
            }
            let modified = meta.modified().ok()?;
            Some((modified, p))
        })
        .max_by_key(|(m, _)| *m)
        .map(|(_, p)| p);

    let Some(path) = best else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let all: Vec<&str> = text.lines().collect();
    let keep = max_lines.clamp(1, 500);
    let start = all.len().saturating_sub(keep);
    all[start..].iter().map(|s| (*s).to_string()).collect()
}

impl DaemonController {
    async fn connected_runtime(&self) -> Option<Arc<ConnectedRuntime>> {
        self.runtime.read().await.clone()
    }

    async fn set_phase(&self, phase: &str, last_error: Option<String>, retry_at: Option<Instant>) {
        *self.retry_at.lock().await = retry_at;
        let retry_in = retry_at.map(|t| t.saturating_duration_since(Instant::now()).as_secs());
        let mut st = self.status.write().await;
        st.phase = phase.to_string();
        st.last_error = last_error;
        st.retry_in_secs = retry_in;
        if phase != "mounted" {
            st.mounted = false;
            st.nfs_port = None;
        }
        if matches!(
            phase,
            "starting" | "connecting" | "reconnecting" | "unauthenticated"
        ) {
            st.connected = false;
        }
    }

    async fn refresh_status(&self) {
        let cfg = self.config.read().await.clone();
        let retry_in = (*self.retry_at.lock().await)
            .map(|t| t.saturating_duration_since(Instant::now()).as_secs());

        if let Some(rt) = self.connected_runtime().await {
            let stats = rt.index.read().await.stats();
            let vault_exists = rt.index.read().await.key_vault().is_some();
            let transfers = rt.fs.active_transfers().await;
            let cache_bytes = rt.fs.disk_cache_bytes().await;
            let mount_guard = rt.mount_handle.lock().await;
            let (mounted, port) = match mount_guard.as_ref() {
                Some(mh) => (true, Some(mh.port)),
                None => (false, None),
            };
            drop(mount_guard);

            let mut st = self.status.write().await;
            st.phase = if mounted {
                "mounted".to_string()
            } else {
                "connected".to_string()
            };
            st.api_configured = cfg.api_id.is_some();
            st.connected = true;
            st.mounted = mounted;
            st.mount_point = Some(rt.mount_point.to_string_lossy().to_string());
            st.nfs_port = port;
            st.channel = cfg.channel;
            st.stats = stats;
            st.encryption = EncryptionStatus {
                enabled: cfg.encrypt_enabled,
                vault_exists,
                unlocked: rt.tg.has_master_key(),
            };
            st.transfers = transfers;
            st.retry_in_secs = None;
            st.proxy_url = cfg.proxy_url;
            st.cache_bytes = cache_bytes;
        } else {
            let mut local_store = IndexStore::new(AppConfig::index_path(&self.data_dir));
            let _ = local_store.load();
            let stats = local_store.stats();
            let vault_exists = local_store.key_vault().is_some();
            let cache_dir = cfg
                .cache_dir
                .clone()
                .unwrap_or_else(|| self.data_dir.join("cache"))
                .join("chunks");
            let cache_bytes = tokio::task::spawn_blocking(move || dir_size_bytes(&cache_dir))
                .await
                .unwrap_or(0);

            let mut st = self.status.write().await;
            st.api_configured = cfg.api_id.is_some();
            st.connected = false;
            st.mounted = false;
            st.nfs_port = None;
            st.mount_point = cfg
                .mount_point
                .as_ref()
                .map(|p| p.to_string_lossy().to_string());
            st.channel = cfg.channel;
            st.stats = stats;
            st.encryption = EncryptionStatus {
                enabled: cfg.encrypt_enabled,
                vault_exists,
                unlocked: false,
            };
            st.transfers.clear();
            st.retry_in_secs = retry_in;
            st.proxy_url = cfg.proxy_url;
            st.cache_bytes = cache_bytes;
        }
    }

    async fn mount(&self) -> anyhow::Result<u16> {
        let rt = self
            .connected_runtime()
            .await
            .ok_or_else(|| anyhow!("Not connected to Telegram yet"))?;
        let mut guard = rt.mount_handle.lock().await;
        if let Some(mh) = guard.as_ref() {
            return Ok(mh.port);
        }
        let handle = MountHandle::start_and_mount(
            Arc::clone(&rt.fs),
            rt.mount_point.clone(),
            &rt.host_label,
        )
        .await?;
        let port = handle.port;
        *guard = Some(handle);
        drop(guard);
        self.refresh_status().await;
        Ok(port)
    }

    async fn unmount(&self) -> anyhow::Result<()> {
        let Some(rt) = self.connected_runtime().await else {
            return Ok(());
        };
        let handle = rt.mount_handle.lock().await.take();
        if let Some(mh) = handle {
            mh.unmount_and_stop().await?;
        }
        self.refresh_status().await;
        Ok(())
    }

    async fn teardown_runtime(&self) {
        let rt = self.runtime.write().await.take();
        if let Some(rt) = rt {
            let handle = rt.mount_handle.lock().await.take();
            if let Some(mh) = handle {
                match tokio::time::timeout(Duration::from_secs(4), mh.unmount_and_stop()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => warn!("Unmount error during teardown: {e}"),
                    Err(_) => warn!("Timed out waiting for unmount during teardown"),
                }
            }
            if rt.fs.take_index_dirty() {
                let _ = tokio::time::timeout(Duration::from_secs(4), rt.sync.backup_index()).await;
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), rt.tg.disconnect()).await;
        }
    }

    async fn cancel_auth_flow(&self) {
        let (task, phone_tg, twofa_tg) = {
            let mut flow = self.auth_flow.lock().await;
            if let Some(tx) = flow.qr_cancel.take() {
                let _ = tx.send(true);
            }
            let task = flow.qr_task.take();
            let phone_tg = flow.pending_phone.take().map(|(tg, _)| tg);
            let twofa_tg = flow.pending_2fa.take().map(|(tg, _)| tg);
            (task, phone_tg, twofa_tg)
        };
        if let Some(h) = task {
            h.abort();
        }
        if let Some(tg) = phone_tg {
            let _ = tokio::time::timeout(Duration::from_secs(2), tg.disconnect()).await;
        }
        if let Some(tg) = twofa_tg {
            let _ = tokio::time::timeout(Duration::from_secs(2), tg.disconnect()).await;
        }
        self.status.write().await.qr = QrState::default();
    }

    async fn resolve_api_credentials(
        &self,
        params: &Value,
    ) -> Result<(i32, String, Option<String>), (i32, String)> {
        let mut cfg = self.config.write().await;
        let param_api_id = params.get("api_id").and_then(|v| {
            v.as_i64()
                .map(|n| n as i32)
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i32>().ok()))
        });
        let param_api_hash = params
            .get("api_hash")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());

        if let Some(raw_proxy) = params.get("proxy_url").and_then(|v| v.as_str()) {
            let normalized =
                normalize_proxy_url(Some(raw_proxy)).map_err(|e| (-32602, e.to_string()))?;
            cfg.proxy_url = normalized;
        }

        let api_id = param_api_id.or(cfg.api_id).filter(|&id| id > 0).ok_or((
            -32602,
            "Enter your Telegram API ID (from my.telegram.org)".to_string(),
        ))?;

        let api_hash = match param_api_hash {
            Some(h) => {
                if h.len() != 32 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err((
                        -32602,
                        "API Hash must be 32 hexadecimal characters".to_string(),
                    ));
                }
                let secrets = Arc::clone(&self.secrets);
                let h_clone = h.clone();
                tokio::task::spawn_blocking(move || secrets.set_api_hash(&h_clone))
                    .await
                    .map_err(|e| (-32000, format!("Keychain worker error: {e}")))?
                    .map_err(|e| (-32003, format!("Failed to save api_hash to Keychain: {e}")))?;
                h
            }
            None => {
                let secrets = Arc::clone(&self.secrets);
                tokio::task::spawn_blocking(move || secrets.get_api_hash())
                    .await
                    .map_err(|e| (-32000, format!("Keychain worker error: {e}")))?
                    .map_err(|e| {
                        (
                            -32003,
                            format!("Failed to read api_hash from Keychain: {e}"),
                        )
                    })?
                    .filter(|s| s.len() == 32)
                    .ok_or((
                        -32602,
                        "Enter your Telegram API Hash (32 hex chars from my.telegram.org)"
                            .to_string(),
                    ))?
            }
        };

        cfg.api_id = Some(api_id);
        cfg.save(&self.data_dir)
            .map_err(|e| (-32000, format!("Failed to save config: {e}")))?;
        Ok((api_id, api_hash, cfg.proxy_url.clone()))
    }

    async fn finalize_in_app_login(
        status: &SharedDaemonStatus,
        reconnect_notify: &Arc<Notify>,
        tg: Arc<TelegramStorage>,
    ) {
        // Session is already persisted in Keychain by qr_login / sign_in_with_code / check_password.
        // Disconnect the temporary auth client in the background and wake the supervisor immediately
        // so slow `ensure_channel` / FLOOD_WAIT never causes an IPC timeout in the Login window.
        tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(2), tg.disconnect()).await;
        });
        {
            let mut st = status.write().await;
            st.qr = QrState {
                active: false,
                stage: "done".to_string(),
                ..Default::default()
            };
        }
        reconnect_notify.notify_one();
    }

    async fn run_sync(&self) -> anyhow::Result<Value> {
        let rt = self
            .connected_runtime()
            .await
            .ok_or_else(|| anyhow!("Not connected to Telegram yet"))?;
        {
            self.status.write().await.syncing = true;
        }
        let pending = rt.fs.pending_folder_channels().await;
        let res = rt.sync.full_sync(pending).await;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        {
            let mut st = self.status.write().await;
            st.syncing = false;
            if res.is_ok() {
                st.last_sync_ms = Some(now_ms);
            }
        }
        self.refresh_status().await;
        let report = res?;
        Ok(json!({
            "remote_merged": report.remote_merged,
            "folder_files_imported": report.folder_files_imported,
            "chat_files_imported": report.chat_files_imported,
            "deleted_reconciled": report.deleted_reconciled,
            "backed_up_msg_id": report.backed_up_msg_id,
        }))
    }
}

#[async_trait::async_trait]
impl RpcHandler for DaemonController {
    async fn handle(&self, method: &str, params: Value) -> Result<Value, (i32, String)> {
        match method {
            "status" => {
                self.refresh_status().await;
                let st = self.status.read().await.clone();
                serde_json::to_value(st).map_err(|e| (-32603, e.to_string()))
            }
            "mount" => self
                .mount()
                .await
                .map(|port| {
                    let mp = self
                        .status
                        .try_read()
                        .ok()
                        .and_then(|s| s.mount_point.clone());
                    json!({ "mounted": true, "port": port, "mount_point": mp })
                })
                .map_err(|e| (-32000, e.to_string())),
            "unmount" => self
                .unmount()
                .await
                .map(|()| json!({ "mounted": false }))
                .map_err(|e| (-32000, e.to_string())),
            "sync" => self.run_sync().await.map_err(|e| (-32000, e.to_string())),
            "backup" => {
                let rt = self
                    .connected_runtime()
                    .await
                    .ok_or_else(|| (-32000, "Not connected to Telegram yet".to_string()))?;
                let msg_id = rt
                    .sync
                    .backup_index()
                    .await
                    .map_err(|e| (-32000, e.to_string()))?;
                self.refresh_status().await;
                Ok(json!({ "msg_id": msg_id }))
            }
            "rebuild_folders_v2" => {
                let rt = self
                    .connected_runtime()
                    .await
                    .ok_or_else(|| (-32000, "Not connected to Telegram yet".to_string()))?;
                if rt.fs.dirty_staged_count().await != 0 {
                    return Err((
                        -32000,
                        "Wait for pending writes before rebuilding folders".into(),
                    ));
                }
                let rebuilt = rt
                    .sync
                    .rebuild_folder_channels()
                    .await
                    .map_err(|e| (-32000, e.to_string()))?;
                self.refresh_status().await;
                let items: Vec<Value> = rebuilt
                    .into_iter()
                    .map(|(path, id)| json!({ "path": path, "channel_id": id }))
                    .collect();
                Ok(json!({ "rebuilt": items }))
            }
            "retry" => {
                *self.retry_at.lock().await = None;
                self.reconnect_notify.notify_one();
                Ok(json!({ "retrying": true }))
            }
            "set_proxy" => {
                let raw = params.get("proxy_url").and_then(|v| v.as_str());
                let normalized = normalize_proxy_url(raw).map_err(|e| (-32602, e.to_string()))?;
                {
                    let mut cfg = self.config.write().await;
                    cfg.proxy_url = normalized.clone();
                    cfg.save(&self.data_dir)
                        .map_err(|e| (-32000, e.to_string()))?;
                }
                *self.retry_at.lock().await = None;
                self.reconnect_notify.notify_one();
                Ok(json!({ "proxy_url": normalized }))
            }
            "clear_cache" => {
                let freed = if let Some(rt) = self.connected_runtime().await {
                    rt.fs.clear_caches().await
                } else {
                    let cache_dir = self
                        .config
                        .read()
                        .await
                        .cache_dir
                        .clone()
                        .unwrap_or_else(|| self.data_dir.join("cache"))
                        .join("chunks");
                    tokio::task::spawn_blocking(move || clear_dir_contents(&cache_dir))
                        .await
                        .unwrap_or(0)
                };
                self.refresh_status().await;
                Ok(json!({ "freed_bytes": freed }))
            }
            "tail_log" => {
                let max_lines = params
                    .get("lines")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(120);
                let lines = tokio::task::spawn_blocking(move || read_daemon_log_tail(max_lines))
                    .await
                    .unwrap_or_default();
                Ok(json!({ "lines": lines }))
            }
            "open_finder" => {
                let mp = if let Some(rt) = self.connected_runtime().await {
                    rt.mount_point.clone()
                } else {
                    self.config
                        .read()
                        .await
                        .mount_point
                        .clone()
                        .unwrap_or_else(AppConfig::default_mount_point)
                };
                let _ = tokio::process::Command::new("/usr/bin/open")
                    .arg(&mp)
                    .spawn();
                Ok(json!({ "opened": mp }))
            }
            "encrypt_enable" => {
                let rt = self.connected_runtime().await.ok_or((
                    -32000,
                    "Connect to Telegram before enabling encryption".to_string(),
                ))?;
                let password = params
                    .get("password")
                    .and_then(|v| v.as_str())
                    .ok_or((-32602, "Missing password".to_string()))?;
                if password.len() < 6 {
                    return Err((-32602, "Password must be at least 6 characters".to_string()));
                }
                let existing_vault = rt.index.read().await.key_vault();
                let mk = if let Some(v) = existing_vault {
                    open_vault(&v, password).map_err(|e| (-32002, e.to_string()))?
                } else {
                    let (key, new_vault) =
                        create_vault(password).map_err(|e| (-32002, e.to_string()))?;
                    let mut idx = rt.index.write().await;
                    idx.set_key_vault(&new_vault);
                    idx.save_now().map_err(|e| (-32003, e.to_string()))?;
                    key
                };
                self.secrets
                    .set_master_key(&mk)
                    .map_err(|e| (-32003, e.to_string()))?;
                rt.tg.set_master_key(Some(mk)).await;
                rt.fs.set_encrypt_uploads(true);
                {
                    let mut cfg = self.config.write().await;
                    cfg.encrypt_enabled = true;
                    cfg.save(&self.data_dir)
                        .map_err(|e| (-32003, e.to_string()))?;
                }
                rt.sync
                    .backup_index()
                    .await
                    .map_err(|e| (-32003, e.to_string()))?;
                self.refresh_status().await;
                Ok(json!({ "enabled": true, "unlocked": true }))
            }
            "encrypt_unlock" => {
                let rt = self
                    .connected_runtime()
                    .await
                    .ok_or((-32000, "Not connected to Telegram yet".to_string()))?;
                let password = params
                    .get("password")
                    .and_then(|v| v.as_str())
                    .ok_or((-32602, "Missing password".to_string()))?;
                let vault = rt
                    .index
                    .read()
                    .await
                    .key_vault()
                    .ok_or((-32001, "No encryption vault in account".to_string()))?;
                let mk = open_vault(&vault, password).map_err(|e| (-32002, e.to_string()))?;
                self.secrets
                    .set_master_key(&mk)
                    .map_err(|e| (-32003, e.to_string()))?;
                rt.tg.set_master_key(Some(mk)).await;
                self.refresh_status().await;
                Ok(json!({ "unlocked": true }))
            }
            "encrypt_toggle" => {
                let rt = self
                    .connected_runtime()
                    .await
                    .ok_or((-32000, "Not connected to Telegram yet".to_string()))?;
                let enabled = params
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .ok_or((-32602, "Missing enabled boolean".to_string()))?;
                if enabled && !rt.tg.has_master_key() {
                    return Err((
                        -32004,
                        "Unlock or initialize encryption vault first".to_string(),
                    ));
                }
                {
                    let mut cfg = self.config.write().await;
                    let mut next = cfg.clone();
                    next.encrypt_enabled = enabled;
                    next.save(&self.data_dir)
                        .map_err(|e| (-32003, e.to_string()))?;
                    *cfg = next;
                    rt.fs.set_encrypt_uploads(enabled);
                }
                self.refresh_status().await;
                Ok(json!({ "enabled": enabled }))
            }
            "encrypt_passwd" => {
                let rt = self
                    .connected_runtime()
                    .await
                    .ok_or((-32000, "Not connected to Telegram yet".to_string()))?;
                let current = params
                    .get("current")
                    .and_then(|v| v.as_str())
                    .ok_or((-32602, "Missing current password".to_string()))?;
                let next = params
                    .get("next")
                    .and_then(|v| v.as_str())
                    .ok_or((-32602, "Missing new password".to_string()))?;
                if next.len() < 6 {
                    return Err((
                        -32602,
                        "New password must be at least 6 characters".to_string(),
                    ));
                }
                let vault = rt
                    .index
                    .read()
                    .await
                    .key_vault()
                    .ok_or((-32001, "No encryption vault in account".to_string()))?;
                let mk = open_vault(&vault, current).map_err(|e| (-32002, e.to_string()))?;
                let rewrapped = wrap_key(&mk, next).map_err(|e| (-32002, e.to_string()))?;
                {
                    let mut idx = rt.index.write().await;
                    idx.set_key_vault(&rewrapped);
                    idx.save_now().map_err(|e| (-32003, e.to_string()))?;
                }
                rt.sync
                    .backup_index()
                    .await
                    .map_err(|e| (-32003, e.to_string()))?;
                self.refresh_status().await;
                Ok(json!({ "updated": true }))
            }
            "auth_qr_start" => {
                let (api_id, api_hash, proxy_url) = self.resolve_api_credentials(&params).await?;
                self.cancel_auth_flow().await;

                {
                    let mut st = self.status.write().await;
                    st.api_configured = true;
                    st.qr = QrState {
                        active: true,
                        stage: "connecting".to_string(),
                        ..Default::default()
                    };
                }

                let (cancel_tx, cancel_rx) = watch::channel(false);
                let secrets = Arc::clone(&self.secrets);
                let status = Arc::clone(&self.status);
                let auth_flow = Arc::clone(&self.auth_flow);
                let reconnect_notify = Arc::clone(&self.reconnect_notify);

                let task = tokio::spawn(async move {
                    let tg = match TelegramStorage::connect_with_proxy(
                        api_id, api_hash, secrets, true, proxy_url,
                    ) {
                        Ok(t) => Arc::new(t),
                        Err(e) => {
                            status.write().await.qr = QrState {
                                active: false,
                                stage: "error".to_string(),
                                error: Some(e.to_string()),
                                ..Default::default()
                            };
                            return;
                        }
                    };

                    let status_cb = Arc::clone(&status);
                    let outcome = tg
                        .qr_login(
                            move |url, expires| {
                                if let Ok(mut st) = status_cb.try_write() {
                                    st.qr = QrState {
                                        active: true,
                                        stage: "qr".to_string(),
                                        url: Some(url),
                                        expires_ms: Some(expires * 1000),
                                        needs_password: false,
                                        password_hint: None,
                                        error: None,
                                    };
                                }
                            },
                            cancel_rx,
                        )
                        .await;

                    match outcome {
                        Ok(QrLoginOutcome::Authorized) => {
                            DaemonController::finalize_in_app_login(&status, &reconnect_notify, tg)
                                .await;
                        }
                        Ok(QrLoginOutcome::PasswordRequired) => {
                            match tg.get_password_token().await {
                                Ok(pwd_token) => {
                                    let hint = pwd_token.hint().map(str::to_string);
                                    auth_flow.lock().await.pending_2fa = Some((tg, pwd_token));
                                    status.write().await.qr = QrState {
                                        active: true,
                                        stage: "password".to_string(),
                                        url: None,
                                        expires_ms: None,
                                        needs_password: true,
                                        password_hint: hint,
                                        error: None,
                                    };
                                }
                                Err(e) => {
                                    let _ = tokio::time::timeout(
                                        Duration::from_secs(2),
                                        tg.disconnect(),
                                    )
                                    .await;
                                    status.write().await.qr = QrState {
                                        active: false,
                                        stage: "error".to_string(),
                                        error: Some(format!("Failed to start 2FA check: {e}")),
                                        ..Default::default()
                                    };
                                }
                            }
                        }
                        Ok(QrLoginOutcome::Cancelled) => {
                            let _ =
                                tokio::time::timeout(Duration::from_secs(2), tg.disconnect()).await;
                            status.write().await.qr = QrState::default();
                        }
                        Err(e) => {
                            let _ =
                                tokio::time::timeout(Duration::from_secs(2), tg.disconnect()).await;
                            status.write().await.qr = QrState {
                                active: false,
                                stage: "error".to_string(),
                                error: Some(e.to_string()),
                                ..Default::default()
                            };
                        }
                    }
                });

                {
                    let mut flow = self.auth_flow.lock().await;
                    flow.qr_cancel = Some(cancel_tx);
                    flow.qr_task = Some(task);
                }

                Ok(json!({ "started": true }))
            }
            "auth_phone_request" => {
                let (api_id, api_hash, proxy_url) = self.resolve_api_credentials(&params).await?;
                let phone = params
                    .get("phone")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or((
                        -32602,
                        "Enter your phone number (e.g. +15551234567)".to_string(),
                    ))?
                    .to_string();

                self.cancel_auth_flow().await;
                let tg = Arc::new(
                    TelegramStorage::connect_with_proxy(
                        api_id,
                        api_hash,
                        Arc::clone(&self.secrets),
                        true,
                        proxy_url,
                    )
                    .map_err(|e| (-32000, e.to_string()))?,
                );

                let token =
                    tokio::time::timeout(Duration::from_secs(20), tg.request_login_code(&phone))
                        .await
                        .map_err(|_| {
                            (
                                -32000,
                                "Timed out reaching Telegram. Check VPN or configure SOCKS5 proxy."
                                    .to_string(),
                            )
                        })?
                        .map_err(|e| (-32000, e.to_string()))?;

                self.auth_flow.lock().await.pending_phone = Some((tg, token));
                self.status.write().await.qr = QrState {
                    active: true,
                    stage: "phone_code".to_string(),
                    ..Default::default()
                };
                Ok(json!({ "code_sent": true }))
            }
            "auth_phone_verify" => {
                let code = params
                    .get("code")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or((-32602, "Enter the login code sent to Telegram".to_string()))?;

                let (tg, token) = self
                    .auth_flow
                    .lock()
                    .await
                    .pending_phone
                    .take()
                    .ok_or((-32001, "No active phone login session".to_string()))?;

                match tg.sign_in_with_code(&token, code).await {
                    Ok(()) => {
                        DaemonController::finalize_in_app_login(
                            &self.status,
                            &self.reconnect_notify,
                            tg,
                        )
                        .await;
                        Ok(json!({ "authorized": true }))
                    }
                    Err(kumo_tg::SignInError::PasswordRequired(pwd_token)) => {
                        let hint = pwd_token.hint().map(str::to_string);
                        self.auth_flow.lock().await.pending_2fa = Some((tg, pwd_token));
                        self.status.write().await.qr = QrState {
                            active: true,
                            stage: "password".to_string(),
                            needs_password: true,
                            password_hint: hint.clone(),
                            ..Default::default()
                        };
                        Ok(json!({ "needs_password": true, "password_hint": hint }))
                    }
                    Err(e) => {
                        // Put token back so user can retry a mistyped code
                        self.auth_flow.lock().await.pending_phone = Some((tg, token));
                        Err((-32002, format!("Sign in failed: {e}")))
                    }
                }
            }
            "auth_submit_2fa" => {
                let password = params
                    .get("password")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .ok_or((-32602, "Enter your Telegram 2FA cloud password".to_string()))?;

                let (tg, token) = self
                    .auth_flow
                    .lock()
                    .await
                    .pending_2fa
                    .take()
                    .ok_or((-32001, "No active 2FA session".to_string()))?;

                match tg.check_password(token, password).await {
                    Ok(()) => {
                        DaemonController::finalize_in_app_login(
                            &self.status,
                            &self.reconnect_notify,
                            tg,
                        )
                        .await;
                        Ok(json!({ "authorized": true }))
                    }
                    Err(e) => {
                        if let Ok(fresh) = tg.get_password_token().await {
                            self.auth_flow.lock().await.pending_2fa = Some((tg, fresh));
                        } else {
                            let _ =
                                tokio::time::timeout(Duration::from_secs(2), tg.disconnect()).await;
                        }
                        Err((-32002, format!("2FA password rejected: {e}")))
                    }
                }
            }
            "auth_cancel" => {
                self.cancel_auth_flow().await;
                Ok(json!({ "cancelled": true }))
            }
            "prepare_update" => {
                if let Some(rt) = self.connected_runtime().await {
                    let _idle = rt.sync.try_pause().ok_or_else(|| {
                        (
                            -32000,
                            "Synchronization in progress. Try again after sync.".to_owned(),
                        )
                    })?;
                    if rt.fs.dirty_staged_count().await != 0
                        || !rt.fs.active_transfers().await.is_empty()
                    {
                        return Err((
                            -32000,
                            "Wait for pending writes before updating.".to_owned(),
                        ));
                    }
                    self.unmount().await.map_err(|e| (-32000, e.to_string()))?;
                    if rt.fs.dirty_staged_count().await != 0 {
                        return Err((-32000, "Pending writes could not be uploaded.".to_owned()));
                    }
                }
                let _ = self.shutdown_tx.send(true);
                Ok(json!({ "shutting_down": true }))
            }
            "shutdown" => {
                let _ = self.shutdown_tx.send(true);
                Ok(json!({ "shutting_down": true }))
            }
            _ => Err((-32601, format!("Unknown RPC method: {method}"))),
        }
    }
}

fn acquire_daemon_lock(data_dir: &Path) -> anyhow::Result<std::fs::File> {
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(data_dir.join("daemon.lock"))?;
    lock.try_lock()
        .context("Kumo daemon is already running or the directory cannot be locked")?;
    Ok(lock)
}

async fn establish_runtime(
    data_dir: &Path,
    secrets: &Arc<dyn SecretStore>,
    cfg_arc: &Arc<RwLock<AppConfig>>,
    mountpoint_override: Option<PathBuf>,
    write_mode_override: Option<WriteMode>,
    read_cache_mb_override: Option<u64>,
) -> Result<(Arc<ConnectedRuntime>, Option<kumo_tg::storage::UserSummary>), (bool, anyhow::Error)> {
    let mut cfg = cfg_arc.read().await.clone();
    let Some(api_id) = cfg.api_id else {
        return Err((
            true,
            anyhow!("Not signed in. Run `kumo login` or click Sign In."),
        ));
    };
    let secrets_for_hash = Arc::clone(secrets);
    let hash_res = tokio::task::spawn_blocking(move || secrets_for_hash.get_api_hash())
        .await
        .map_err(|e| (false, anyhow!("Keychain worker failed: {e}")))?;
    let api_hash = match hash_res {
        Ok(Some(h)) if !h.is_empty() => h,
        Ok(_) => {
            return Err((
                true,
                anyhow!("Telegram api_hash missing from Keychain. Sign in again."),
            ));
        }
        Err(e) => return Err((false, e.into())),
    };

    let tg = Arc::new(
        TelegramStorage::connect_with_proxy(
            api_id,
            api_hash,
            Arc::clone(secrets),
            false,
            cfg.proxy_url.clone(),
        )
        .map_err(|e| (false, e))?,
    );

    // 60s timeout allows Telegram FLOOD_WAIT (e.g. 13-30s on messages.getDialogs right after login) to settle cleanly
    let connect_res = tokio::time::timeout(Duration::from_secs(60), async {
        let authorized = tg.is_authorized().await?;
        if !authorized {
            return Ok::<_, anyhow::Error>(None);
        }
        let user = tg.me().await.ok();
        let (ch, created) = tg.ensure_channel(cfg.channel.as_ref()).await?;
        let community = tg
            .ensure_community(cfg.community.as_ref())
            .await
            .ok()
            .flatten();
        Ok(Some((user, ch, created, community)))
    })
    .await;

    let (user, ch, created, community) = match connect_res {
        Ok(Ok(Some(tuple))) => tuple,
        Ok(Ok(None)) => {
            let _ = tokio::time::timeout(Duration::from_secs(2), tg.disconnect()).await;
            return Err((
                true,
                anyhow!("Telegram session is not authorized. Sign in via QR code."),
            ));
        }
        Ok(Err(e)) => {
            let _ = tokio::time::timeout(Duration::from_secs(2), tg.disconnect()).await;
            return Err((false, e));
        }
        Err(_) => {
            let _ = tokio::time::timeout(Duration::from_secs(2), tg.disconnect()).await;
            let hint = if cfg.proxy_url.is_some() {
                "Timed out connecting to Telegram via proxy. Check proxy server or link."
            } else {
                "Timed out connecting to Telegram. Check internet, VPN, or configure MTProxy / SOCKS5 in Settings."
            };
            return Err((false, anyhow!("{hint}")));
        }
    };

    cfg.channel = Some(ch);
    if let Some(comm) = community {
        cfg.community = Some(comm);
    }
    let username = user
        .as_ref()
        .map(|u| u.username.as_str())
        .filter(|s| !s.is_empty());
    let host_label = username.unwrap_or("Kumo").to_string();

    let mp = mountpoint_override
        .or_else(|| cfg.mount_point.clone())
        .unwrap_or_else(|| AppConfig::default_mount_point_for(username));
    if let Some(wm) = write_mode_override {
        cfg.write_mode = wm;
    }
    if let Some(mb) = read_cache_mb_override {
        cfg.read_cache_mb = mb;
    }
    cfg.mount_point = Some(mp.clone());
    if let Err(e) = cfg.save(data_dir) {
        warn!("Failed to save updated config: {e}");
    }
    *cfg_arc.write().await = cfg.clone();

    let mut store = IndexStore::new(AppConfig::index_path(data_dir));
    store.load().map_err(|e| (false, e.into()))?;
    let index = Arc::new(RwLock::new(store));

    let storage_dyn: Arc<dyn StorageBackend> = tg.clone();
    let sync = Arc::new(SyncEngine::new(
        data_dir.to_path_buf(),
        index.clone(),
        storage_dyn.clone(),
        cfg_arc.clone(),
    ));

    if !created {
        match tokio::time::timeout(Duration::from_secs(25), sync.pull_and_merge()).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => warn!("Initial index pull failed (will retry in background): {e}"),
            Err(_) => warn!("Initial index pull timed out (mounting with cached index)"),
        }
    }

    if let Ok(Some(mk)) = secrets.get_master_key() {
        let vault_ok = {
            let idx = index.read().await;
            idx.key_vault()
                .is_none_or(|v| v.id.is_empty() || v.id == mk.id())
        };
        if vault_ok {
            tg.set_master_key(Some(mk)).await;
        }
    }

    let cache_root = cfg
        .cache_dir
        .clone()
        .unwrap_or_else(|| data_dir.join("cache"));

    // Load bundled AppIcon.icns (if running inside Kumo.app) to serve as `.VolumeIcon.icns`
    let volume_icon_icns = std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.parent()
                .and_then(|p| p.parent())
                .map(|c| c.join("Resources/AppIcon.icns"))
        })
        .and_then(|icns_path| std::fs::read(icns_path).ok())
        .map(Arc::new);

    let vfs_cfg = VfsConfig {
        staging_dir: cache_root.join("staging"),
        read_cache_dir: Some(cache_root.join("chunks")),
        read_cache_ram_mb: cfg.read_cache_mb,
        write_mode: cfg.write_mode,
        encrypt_uploads: cfg.encrypt_enabled,
        flush_debounce: Duration::from_millis(1200),
        volume_icon_icns,
    };

    let stage = vfs_cfg.staging_dir.clone();
    let recovery = data_dir.join("Recovered");
    let recovered = tokio::task::spawn_blocking(move || {
        kumo_vfs::staging::WriteStaging::recover_interrupted(&stage, &recovery)
    })
    .await
    .map_err(|e| (false, e.into()))?
    .map_err(|e| (false, e.into()))?;
    if recovered > 0 {
        warn!("Recovered {recovered} interrupted writes locally");
    }
    let fs = KumoFs::new(index.clone(), storage_dyn, vfs_cfg);
    Ok((
        Arc::new(ConnectedRuntime {
            tg,
            index,
            sync,
            fs,
            mount_handle: Mutex::new(None),
            mount_point: mp,
            host_label,
        }),
        user,
    ))
}

async fn run_mount_daemon(
    data_dir: &Path,
    mountpoint: Option<PathBuf>,
    write_mode_override: Option<WriteMode>,
    read_cache_mb_override: Option<u64>,
    open_finder: bool,
    proxy_override: Option<String>,
) -> anyhow::Result<()> {
    let _daemon_lock = acquire_daemon_lock(data_dir)?;
    #[cfg(unix)]
    if data_dir == AppConfig::default_data_dir() {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    // Older daemons predate the file lock. Never signal a PID from a stale file.
    if tokio::net::UnixStream::connect(AppConfig::socket_path(data_dir))
        .await
        .is_ok()
    {
        anyhow::bail!("Kumo daemon is already listening");
    }
    let pid_path = data_dir.join("daemon.pid");
    tokio::fs::write(&pid_path, format!("{}\n", std::process::id())).await?;
    let secrets = keychain();
    let mut cfg = AppConfig::load(data_dir)?;
    if let Some(p) = proxy_override {
        cfg.proxy_url = normalize_proxy_url(Some(&p))?;
        cfg.save(data_dir)?;
    }

    let cfg_arc = Arc::new(RwLock::new(cfg.clone()));
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let reconnect_notify = Arc::new(Notify::new());

    let status = Arc::new(RwLock::new(DaemonStatus {
        phase: "starting".to_string(),
        proxy_url: cfg.proxy_url.clone(),
        ..Default::default()
    }));

    let ctrl = Arc::new(DaemonController {
        data_dir: data_dir.to_path_buf(),
        secrets: secrets.clone(),
        config: cfg_arc.clone(),
        runtime: RwLock::new(None),
        retry_at: Mutex::new(None),
        status,
        shutdown_tx: shutdown_tx.clone(),
        reconnect_notify: reconnect_notify.clone(),
        auth_flow: Arc::new(Mutex::new(AuthFlowState::new())),
    });

    // Start Unix socket JSON-RPC IPC server IMMEDIATELY so CLI and Kumo.app
    // get live connecting/reconnecting status even when offline or behind a firewall.
    let ipc_sock = AppConfig::socket_path(data_dir);
    println!("Kumo daemon starting (IPC: {})", ipc_sock.display());
    let ipc_ctrl: Arc<dyn RpcHandler> = ctrl.clone();
    let ipc_shutdown = shutdown_rx.clone();
    let ipc_task = tokio::spawn(async move {
        if let Err(e) = run_ipc_server(ipc_sock, ipc_ctrl, ipc_shutdown).await {
            warn!("IPC server exited with error: {e}");
        }
    });

    // Connection & sync supervisor loop
    let sup_ctrl = ctrl.clone();
    let sup_data_dir = data_dir.to_path_buf();
    let mut sup_shutdown = shutdown_rx.clone();
    let supervisor_task = tokio::spawn(async move {
        let mut backoff_secs = 5u64;
        let mut opened_once = false;

        loop {
            if *sup_shutdown.borrow() {
                break;
            }

            // Reload config from disk in case user ran `kumo login` or edited proxy
            if let Ok(disk_cfg) = AppConfig::load(&sup_data_dir) {
                let mut guard = sup_ctrl.config.write().await;
                if guard.api_id.is_none() && disk_cfg.api_id.is_some() {
                    *guard = disk_cfg;
                } else if guard.channel.is_none() && disk_cfg.channel.is_some() {
                    guard.channel = disk_cfg.channel;
                }
            }

            sup_ctrl.set_phase("connecting", None, None).await;
            match establish_runtime(
                &sup_data_dir,
                &sup_ctrl.secrets,
                &sup_ctrl.config,
                mountpoint.clone(),
                write_mode_override,
                read_cache_mb_override,
            )
            .await
            {
                Ok((rt, user)) => {
                    backoff_secs = 5;
                    {
                        sup_ctrl.status.write().await.user = user;
                        *sup_ctrl.runtime.write().await = Some(rt.clone());
                    }

                    match sup_ctrl.mount().await {
                        Ok(port) => {
                            info!(
                                "Kumo mounted at {} (NFSv3 127.0.0.1:{port})",
                                rt.mount_point.display()
                            );
                            println!(
                                "Kumo mounted at {} (NFSv3 127.0.0.1:{port})",
                                rt.mount_point.display()
                            );
                            if open_finder && !opened_once {
                                opened_once = true;
                                let _ = tokio::process::Command::new("/usr/bin/open")
                                    .arg(&rt.mount_point)
                                    .spawn();
                            }
                        }
                        Err(e) => {
                            warn!("Mount failed: {e}");
                            sup_ctrl
                                .set_phase("connected", Some(format!("Mount error: {e}")), None)
                                .await;
                        }
                    }

                    // Run realtime event-driven sync & index backup until reconnect or shutdown
                    let (conn_stop_tx, mut conn_stop_rx) = watch::channel(false);
                    let tg_push_notify = Arc::new(Notify::new());
                    let watched_main_id: Option<i64> = rt
                        .tg
                        .main_channel()
                        .await
                        .and_then(|c| c.id.parse::<i64>().ok());
                    let watched_comm_id: Option<i64> = rt
                        .tg
                        .community()
                        .await
                        .and_then(|c| c.id.parse::<i64>().ok());
                    let watched_index = rt.index.clone();
                    let push_watcher = rt
                        .tg
                        .spawn_channel_updates_watcher(
                            tg_push_notify.clone(),
                            conn_stop_rx.clone(),
                            move |cid| {
                                if watched_main_id == Some(cid) || watched_comm_id == Some(cid) {
                                    return true;
                                }
                                if let Ok(idx) = watched_index.try_read() {
                                    let cid_str = cid.to_string();
                                    return kumo_core::sync::folder_channels(&idx).values().any(
                                        |e| {
                                            !e.is_off()
                                                && e.channel_ref.id.as_deref()
                                                    == Some(cid_str.as_str())
                                        },
                                    );
                                }
                                false
                            },
                        )
                        .await;
                    let bg_ctrl = sup_ctrl.clone();
                    let bg_rt = rt.clone();
                    let dirty_notify = rt.fs.index_dirty_notify();
                    let relocate_notify = rt.fs.relocate_notify();
                    let bg_handle = tokio::spawn(async move {
                        // On startup, link existing folder channels into the Kumo Community and
                        // materialize channels for any unmapped root folders (e.g. folders created earlier).
                        bg_rt.sync.sync_community_links().await;
                        let startup_unmapped = bg_rt.sync.unmapped_root_folders().await;
                        if !startup_unmapped.is_empty() {
                            match bg_rt.sync.sync_relocations(startup_unmapped).await {
                                Ok(true) => {
                                    let _ = bg_rt.fs.take_index_dirty();
                                    bg_ctrl.refresh_status().await;
                                }
                                Ok(false) => {}
                                Err(e) => warn!("Startup folder channel sync failed: {e}"),
                            }
                        }

                        let mut full_sync_tick = tokio::time::interval(Duration::from_secs(300));
                        full_sync_tick
                            .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        full_sync_tick.tick().await;

                        let mut pending_backup_deadline: Option<tokio::time::Instant> = None;
                        let mut pending_relocate_deadline: Option<tokio::time::Instant> = None;
                        let mut pending_push_sync_deadline: Option<tokio::time::Instant> = None;
                        let mut last_local_mutation =
                            tokio::time::Instant::now() - Duration::from_secs(60);

                        loop {
                            let backup_sleep = async {
                                match pending_backup_deadline {
                                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                                    None => std::future::pending().await,
                                }
                            };
                            let relocate_sleep = async {
                                match pending_relocate_deadline {
                                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                                    None => std::future::pending().await,
                                }
                            };
                            let push_sync_sleep = async {
                                match pending_push_sync_deadline {
                                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                                    None => std::future::pending().await,
                                }
                            };

                            tokio::select! {
                                _ = dirty_notify.notified() => {
                                    last_local_mutation = tokio::time::Instant::now();
                                    pending_backup_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(3));
                                }
                                _ = relocate_notify.notified() => {
                                    last_local_mutation = tokio::time::Instant::now();
                                    pending_relocate_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                }
                                _ = tg_push_notify.notified() => {
                                    // Debounce real-time MTProto channel updates; ignore echo of our own writes
                                    if tokio::time::Instant::now().saturating_duration_since(last_local_mutation) > Duration::from_secs(4) {
                                        pending_push_sync_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                    }
                                }
                                _ = relocate_sleep => {
                                    pending_relocate_deadline = None;
                                    if bg_rt.fs.dirty_staged_count().await > 0 {
                                        pending_relocate_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                    } else {
                                        last_local_mutation = tokio::time::Instant::now();
                                        let pending = bg_rt.fs.pending_folder_channels().await;
                                        match bg_rt.sync.sync_relocations(pending).await {
                                            Ok(true) => {
                                                let _ = bg_rt.fs.take_index_dirty();
                                                bg_ctrl.refresh_status().await;
                                            }
                                            Ok(false) => {}
                                            Err(e) => warn!("Realtime relocation failed: {e}"),
                                        }
                                    }
                                }
                                _ = backup_sleep => {
                                    pending_backup_deadline = None;
                                    if bg_rt.fs.dirty_staged_count().await > 0 {
                                        pending_backup_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                    } else if bg_rt.fs.take_index_dirty() {
                                        last_local_mutation = tokio::time::Instant::now();
                                        if let Err(e) = bg_rt.sync.backup_index().await {
                                            warn!("Scheduled index backup failed: {e}");
                                        }
                                        bg_ctrl.refresh_status().await;
                                    }
                                }
                                _ = push_sync_sleep => {
                                    pending_push_sync_deadline = None;
                                    if bg_rt.fs.dirty_staged_count().await == 0 {
                                        if let Err(e) = bg_ctrl.run_sync().await {
                                            warn!("Realtime Telegram push sync failed: {e}");
                                        }
                                    } else {
                                        pending_push_sync_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(3));
                                    }
                                }
                                _ = full_sync_tick.tick() => {
                                    if let Err(e) = bg_ctrl.run_sync().await {
                                        warn!("Background full sync failed: {e}");
                                    }
                                }
                                _ = conn_stop_rx.changed() => {
                                    if *conn_stop_rx.borrow() {
                                        break;
                                    }
                                }
                            }
                        }
                        if let Some(pw) = push_watcher {
                            pw.abort();
                        }
                    });

                    // Wait for reconnect request (e.g. proxy changed) or daemon shutdown
                    tokio::select! {
                        _ = sup_ctrl.reconnect_notify.notified() => {
                            info!("Reconnect requested, cycling connection...");
                            let _ = conn_stop_tx.send(true);
                            let _ = tokio::time::timeout(Duration::from_secs(2), bg_handle).await;
                            sup_ctrl.teardown_runtime().await;
                        }
                        _ = sup_shutdown.changed() => {
                            let _ = conn_stop_tx.send(true);
                            let _ = tokio::time::timeout(Duration::from_secs(2), bg_handle).await;
                            break;
                        }
                    }
                }
                Err((unauthenticated, err)) => {
                    warn!("Telegram connection attempt failed: {err}");
                    if unauthenticated {
                        sup_ctrl
                            .set_phase("unauthenticated", Some(err.to_string()), None)
                            .await;
                        tokio::select! {
                            _ = sup_ctrl.reconnect_notify.notified() => {}
                            _ = sup_shutdown.changed() => break,
                        }
                    } else {
                        let wait = Duration::from_secs(backoff_secs);
                        backoff_secs = (backoff_secs * 2).min(30);
                        let retry_at = Instant::now() + wait;
                        sup_ctrl
                            .set_phase("reconnecting", Some(err.to_string()), Some(retry_at))
                            .await;
                        tokio::select! {
                            _ = sup_ctrl.reconnect_notify.notified() => {
                                backoff_secs = 5;
                            }
                            _ = tokio::time::sleep(wait) => {}
                            _ = sup_shutdown.changed() => break,
                        }
                    }
                }
            }
        }
    });

    // Wait for SIGINT / SIGTERM / RPC shutdown
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("Received SIGINT, shutting down...");
                let _ = shutdown_tx.send(true);
            }
            _ = sigterm.recv() => {
                info!("Received SIGTERM, shutting down...");
                let _ = shutdown_tx.send(true);
            }
            _ = shutdown_rx.changed() => {}
        }
    }

    // Bounded graceful teardown so SIGTERM never hangs even when offline
    let _ = tokio::time::timeout(Duration::from_secs(3), supervisor_task).await;
    ctrl.teardown_runtime().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), ipc_task).await;
    let _ = tokio::fs::remove_file(&pid_path).await;
    println!("Kumo daemon stopped cleanly.");
    Ok(())
}

async fn sha256_file(path: &Path) -> anyhow::Result<String> {
    let mut f = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = tokio::io::AsyncReadExt::read(&mut f, &mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let data_dir = cli.data_dir.unwrap_or_else(AppConfig::default_data_dir);
    if !matches!(cli.command, Commands::RebuildFolders { dry_run: true }) {
        tokio::fs::create_dir_all(&data_dir).await?;
    }

    match cli.command {
        Commands::Login {
            api_id,
            api_hash,
            phone,
            proxy,
        } => cmd_login(&data_dir, api_id, api_hash, phone, proxy).await,

        Commands::Mount {
            mountpoint,
            write_mode,
            read_cache_mb,
            open,
            proxy,
        } => {
            run_mount_daemon(
                &data_dir,
                mountpoint,
                write_mode.map(Into::into),
                read_cache_mb,
                open,
                proxy,
            )
            .await
        }

        Commands::Proxy { url, clear } => {
            let mut cfg = AppConfig::load(&data_dir)?;
            if clear {
                cfg.proxy_url = None;
                cfg.save(&data_dir)?;
                let sock = AppConfig::socket_path(&data_dir);
                if sock.exists() {
                    let _ =
                        call_daemon(&sock, "set_proxy", json!({ "proxy_url": Value::Null })).await;
                }
                println!("Proxy cleared (direct connection).");
            } else if let Some(u) = url {
                let normalized = normalize_proxy_url(Some(&u))?;
                cfg.proxy_url = normalized.clone();
                cfg.save(&data_dir)?;
                let sock = AppConfig::socket_path(&data_dir);
                if sock.exists() {
                    let _ =
                        call_daemon(&sock, "set_proxy", json!({ "proxy_url": normalized })).await;
                }
                println!("Proxy configured.");
            } else {
                println!(
                    "Proxy: {}",
                    if cfg.proxy_url.is_some() {
                        "configured"
                    } else {
                        "direct"
                    }
                );
            }
            Ok(())
        }

        Commands::Unmount { mountpoint } => {
            let sock = AppConfig::socket_path(&data_dir);
            if sock.exists() && call_daemon(&sock, "unmount", Value::Null).await.is_ok() {
                println!("Unmounted via running daemon.");
                return Ok(());
            }
            let cfg = AppConfig::load(&data_dir)?;
            let mp = mountpoint
                .or(cfg.mount_point)
                .unwrap_or_else(AppConfig::default_mount_point);
            unmount_macos(&mp).await?;
            println!("Unmounted {}", mp.display());
            Ok(())
        }

        Commands::Status { json: as_json } => {
            let sock = AppConfig::socket_path(&data_dir);
            if sock.exists()
                && let Ok(val) = call_daemon(&sock, "status", Value::Null).await
            {
                if as_json {
                    let mut public = val;
                    if public["proxy_url"].is_string() {
                        public["proxy_url"] = json!("[redacted]");
                    }
                    if let Some(qr) = public["qr"].as_object_mut() {
                        qr.remove("url");
                        qr.remove("password_hint");
                    }
                    if let Some(channel) = public["channel"].as_object_mut() {
                        channel.remove("hash");
                    }
                    println!("{}", serde_json::to_string_pretty(&public)?);
                } else {
                    let st: DaemonStatus = serde_json::from_value(val)?;
                    println!("Daemon: running (phase={})", st.phase);
                    println!("Connected: {}", st.connected);
                    println!(
                        "Mounted: {} ({})",
                        st.mounted,
                        st.mount_point.as_deref().unwrap_or("-")
                    );
                    if let Some(u) = st.user {
                        println!("Account: {} (@{})", u.name, u.username);
                    }
                    if st.proxy_url.is_some() {
                        println!("Proxy: configured");
                    }
                    if let Some(err) = st.last_error {
                        println!("Last Error: {err}");
                    }
                    if let Some(secs) = st.retry_in_secs {
                        println!("Retry in: {secs}s");
                    }
                    println!(
                        "Index: {} files, {} folders, {} bytes",
                        st.stats.files, st.stats.dirs, st.stats.bytes
                    );
                    println!(
                        "Encryption: enabled={}, vault={}, unlocked={}",
                        st.encryption.enabled, st.encryption.vault_exists, st.encryption.unlocked
                    );
                    println!("Disk cache: {} bytes", st.cache_bytes);
                }
                return Ok(());
            }

            let cfg = AppConfig::load(&data_dir)?;
            let mut store = IndexStore::new(AppConfig::index_path(&data_dir));
            store.load()?;
            let stats = store.stats();
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "daemon_running": false,
                        "api_configured": cfg.api_id.is_some(),
                        "channel": cfg.channel.map(|c| json!({"title": c.title, "id": c.id})),
                        "mount_point": cfg.mount_point,
                        "stats": stats,
                        "encrypt_enabled": cfg.encrypt_enabled,
                    }))?
                );
            } else {
                println!("Daemon: stopped");
                println!(
                    "Channel: {}",
                    cfg.channel
                        .as_ref()
                        .map(|c| c.title.as_str())
                        .unwrap_or("(not linked)")
                );
                println!(
                    "Local Index: {} files, {} folders, {} bytes",
                    stats.files, stats.dirs, stats.bytes
                );
            }
            Ok(())
        }

        Commands::Sync => {
            let sock = AppConfig::socket_path(&data_dir);
            if sock.try_exists()? {
                let val = call_daemon(&sock, "sync", Value::Null).await?;
                println!("Synced via daemon: {}", serde_json::to_string_pretty(&val)?);
                return Ok(());
            }
            let secrets = keychain();
            let (tg, cfg, index) = connect_authorized(&data_dir, &secrets).await?;
            let sync = SyncEngine::new(
                data_dir.clone(),
                index,
                tg.clone(),
                Arc::new(RwLock::new(cfg)),
            );
            let report = sync.full_sync(Vec::new()).await?;
            println!("Sync complete: {report:?}");
            tg.disconnect().await;
            Ok(())
        }

        Commands::Encrypt { action } => cmd_encrypt(&data_dir, action).await,

        Commands::Backup => {
            let sock = AppConfig::socket_path(&data_dir);
            if sock.try_exists()? {
                let val = call_daemon(&sock, "backup", Value::Null).await?;
                println!(
                    "Backed up via daemon: {}",
                    serde_json::to_string_pretty(&val)?
                );
                return Ok(());
            }
            let secrets = keychain();
            let (tg, cfg, index) = connect_authorized(&data_dir, &secrets).await?;
            let sync = SyncEngine::new(
                data_dir.clone(),
                index,
                tg.clone(),
                Arc::new(RwLock::new(cfg)),
            );
            let msg_id = sync.backup_index().await?;
            println!("Index backed up & pinned (msgId={msg_id})");
            tg.disconnect().await;
            Ok(())
        }

        Commands::RebuildFolders { dry_run: true } => {
            let mut store = IndexStore::new(AppConfig::index_path(&data_dir));
            anyhow::ensure!(store.load()?, "No saved local index");
            let targets = SyncEngine::rebuild_targets(&store);
            println!(
                "Local preview: {} folder(s). Original channels will be retained.",
                targets.len()
            );
            for top in targets {
                println!("{top}");
            }
            Ok(())
        }

        Commands::RebuildFolders { dry_run: false } => {
            let sock = AppConfig::socket_path(&data_dir);
            if sock.try_exists()? {
                let val = call_daemon(&sock, "rebuild_folders_v2", Value::Null).await?;
                println!(
                    "Rebuilt folder channels via daemon: {}",
                    serde_json::to_string_pretty(&val)?
                );
                return Ok(());
            }
            let _daemon_lock = acquire_daemon_lock(&data_dir)?;
            let secrets = keychain();
            let (tg, cfg, index) = connect_authorized(&data_dir, &secrets).await?;
            let sync = SyncEngine::new(
                data_dir.clone(),
                index,
                tg.clone(),
                Arc::new(RwLock::new(cfg)),
            );
            let rebuilt = sync.rebuild_folder_channels().await?;
            println!("Rebuilt {} folder channel(s): {rebuilt:?}", rebuilt.len());
            tg.disconnect().await;
            Ok(())
        }

        Commands::Logout => {
            let secrets = keychain();
            let mut cfg = AppConfig::load(&data_dir)?;
            if let (Some(api_id), Ok(Some(api_hash))) = (cfg.api_id, secrets.get_api_hash())
                && let Ok(tg) = TelegramStorage::connect_with_proxy(
                    api_id,
                    api_hash,
                    Arc::clone(&secrets),
                    false,
                    cfg.proxy_url.clone(),
                )
            {
                let _ = tg.logout().await;
                tg.disconnect().await;
            }
            let _ = secrets.delete(kumo_tg::keychain::ACCOUNT_SESSION);
            let _ = secrets.delete_master_key();
            cfg.channel = None;
            cfg.last_backup_msg_id = None;
            cfg.encrypt_enabled = false;
            cfg.save(&data_dir)?;
            let _ = tokio::fs::remove_file(AppConfig::index_path(&data_dir)).await;
            let _ = tokio::fs::remove_file(AppConfig::base_index_path(&data_dir)).await;
            println!("Logged out and cleared Keychain session/master key.");
            Ok(())
        }

        Commands::Daemon { action } => match action {
            DaemonAction::Run { mountpoint, proxy } => {
                run_mount_daemon(&data_dir, mountpoint, None, None, false, proxy).await
            }
            DaemonAction::Install { mountpoint } => {
                let cfg = AppConfig::load(&data_dir)?;
                let mp = mountpoint
                    .or(cfg.mount_point)
                    .unwrap_or_else(AppConfig::default_mount_point);
                let plist = launchd::install_launch_agent(&mp).await?;
                println!("Installed and loaded LaunchAgent: {}", plist.display());
                Ok(())
            }
            DaemonAction::Uninstall => {
                launchd::uninstall_launch_agent().await?;
                println!("Unloaded and removed LaunchAgent.");
                Ok(())
            }
        },

        Commands::Ls { path } => cmd_ls(&data_dir, &path).await,
        Commands::Put {
            local_file,
            remote_path,
        } => cmd_put(&data_dir, &local_file, remote_path).await,
        Commands::Get {
            remote_path,
            local_out,
        } => cmd_get(&data_dir, &remote_path, &local_out).await,

        Commands::Mkdir { remote_path } => {
            let secrets = keychain();
            let (tg, cfg, index) = connect_authorized(&data_dir, &secrets).await?;
            let p = norm(&remote_path);
            {
                let mut idx = index.write().await;
                idx.mkdirp(&p, false)?;
                idx.save_now()?;
            }
            let sync = SyncEngine::new(
                data_dir.clone(),
                index,
                tg.clone(),
                Arc::new(RwLock::new(cfg)),
            );
            sync.backup_index().await?;
            println!("Created folder {p}");
            tg.disconnect().await;
            Ok(())
        }

        Commands::Rm { remote_path } => {
            let secrets = keychain();
            let (tg, cfg, index) = connect_authorized(&data_dir, &secrets).await?;
            let p = norm(&remote_path);
            let removed = {
                let mut idx = index.write().await;
                let parts = idx.remove(&p)?;
                idx.save_now()?;
                parts
            };
            let sync = SyncEngine::new(
                data_dir.clone(),
                index,
                tg.clone(),
                Arc::new(RwLock::new(cfg)),
            );
            sync.backup_index().await?;
            sync.delete_orphans(&removed).await;
            println!("Removed {p}");
            tg.disconnect().await;
            Ok(())
        }

        Commands::Mv { from, to } => {
            let secrets = keychain();
            let (tg, cfg, index) = connect_authorized(&data_dir, &secrets).await?;
            let f = norm(&from);
            let t = norm(&to);
            let removed = {
                let mut idx = index.write().await;
                let r = idx.move_entry(&f, &t, true)?;
                idx.save_now()?;
                r
            };
            let sync = SyncEngine::new(
                data_dir.clone(),
                index,
                tg.clone(),
                Arc::new(RwLock::new(cfg)),
            );
            sync.backup_index().await?;
            sync.delete_orphans(&removed).await;
            println!("Moved {f} -> {t}");
            tg.disconnect().await;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_lock_is_exclusive_and_released_on_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = acquire_daemon_lock(tmp.path()).unwrap();
        assert!(acquire_daemon_lock(tmp.path()).is_err());
        drop(lock);
        assert!(acquire_daemon_lock(tmp.path()).is_ok());
    }
}
