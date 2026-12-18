use crate::keychain::{SavedChannel, SecretStore};
use crate::mtproxy::{MtProxyBridge, MtProxyConfig};
use crate::qr::login_token_url;
use crate::session::KeychainSession;
use anyhow::{Context, anyhow};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::stream::{FuturesUnordered, StreamExt};
use grammers_client::client::LoginToken;
use grammers_client::{Client, SignInError};
use grammers_mtsender::{
    AutoSleep, ConnectionParams, InvocationError, SenderPool, SenderPoolHandle,
};
use grammers_session::Session;
use grammers_session::updates::UpdatesLike;
use grammers_tl_types as tl;
use kumo_core::crypto::{CtrStreamCipher, MasterKey, apply_ctr_in_place};
use kumo_core::index::{ChatRef, FilePart, IndexDocument, base_of};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{Mutex, RwLock, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

pub const CHANNEL_TITLE: &str = "Kumo";
pub const CHANNEL_MARK: &str = "#kumo-v1";
pub const FOLDER_CHANNEL_MARK: &str = "#kumo-folder";
pub const INDEX_FILE_NAME: &str = "kumo-index.json";
pub const ALT_INDEX_FILE_NAME: &str = "indice.json";

/// Split threshold: 1900 MiB (safely below Telegram's 2 GiB file limit).
pub const PART_SIZE: u64 = 1900 * 1024 * 1024;
/// Upload chunk size: 512 KiB (Telegram max part size).
pub const UPLOAD_CHUNK_SIZE: usize = 512 * 1024;
/// Big file upload threshold: 10 MiB.
pub const BIG_FILE_THRESHOLD: u64 = 10 * 1024 * 1024;
/// Concurrent upload workers.
pub const UPLOAD_WORKERS: usize = 6;
/// Download chunk size: 512 KiB (universally accepted across all DCs & media types).
pub const READ_CHUNK_SIZE: usize = 512 * 1024;
/// Concurrent download workers for multi-chunk range reads.
pub const DOWNLOAD_WORKERS: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserSummary {
    pub id: String,
    pub name: String,
    pub username: String,
    pub phone: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DialogSummary {
    pub key: String,
    pub title: String,
    pub kind: String,
    pub chat_ref: ChatRef,
    pub creator: bool,
    pub admin: bool,
    pub private: bool,
}

#[derive(Debug, Clone)]
pub struct ScannedMedia {
    pub msg_id: i64,
    pub date_sec: i64,
    pub caption: String,
    pub name: String,
    pub size: u64,
    pub mime: String,
    pub thumb: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RemoteIndexResult {
    pub msg_id: i64,
    pub unchanged: bool,
    pub document: Option<IndexDocument>,
}

#[derive(Debug, Clone)]
pub enum QrLoginOutcome {
    Authorized,
    PasswordRequired,
    Cancelled,
}

pub type ProgressCallback = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// Abstract storage backend for VFS, CLI, and sync engine.
/// Implemented by `TelegramStorage` in production and by `InMemoryStorage` in tests.
#[async_trait]
pub trait StorageBackend: Send + Sync {
    async fn read_part_chunk(
        &self,
        part: &FilePart,
        aligned_offset: u64,
    ) -> anyhow::Result<Vec<u8>>;

    async fn read_range(
        &self,
        parts: &[FilePart],
        offset: u64,
        len: usize,
    ) -> anyhow::Result<Vec<u8>>;

    async fn upload_bytes(
        &self,
        virtual_path: &str,
        data: &[u8],
        channel_ref: Option<&ChatRef>,
        encrypt: bool,
    ) -> anyhow::Result<Vec<FilePart>>;

    async fn upload_file(
        &self,
        virtual_path: &str,
        local_path: &std::path::Path,
        channel_ref: Option<&ChatRef>,
        encrypt: bool,
    ) -> anyhow::Result<Vec<FilePart>> {
        self.upload_file_with_progress(virtual_path, local_path, channel_ref, encrypt, None)
            .await
    }

    async fn upload_file_with_progress(
        &self,
        virtual_path: &str,
        local_path: &std::path::Path,
        channel_ref: Option<&ChatRef>,
        encrypt: bool,
        on_progress: Option<ProgressCallback>,
    ) -> anyhow::Result<Vec<FilePart>>;

    async fn delete_messages(
        &self,
        ids: &[i64],
        channel_ref: Option<&ChatRef>,
    ) -> anyhow::Result<()>;

    async fn backup_index(&self, doc: &IndexDocument) -> anyhow::Result<i64>;

    async fn find_latest_index(
        &self,
        known_msg_id: Option<i64>,
    ) -> anyhow::Result<Option<RemoteIndexResult>>;

    async fn create_folder_channel(&self, title: &str) -> anyhow::Result<ChatRef>;
    async fn rename_channel(&self, channel_ref: &ChatRef, title: &str) -> anyhow::Result<()>;
    async fn link_channel_to_community(&self, _channel_ref: &ChatRef) -> anyhow::Result<bool> {
        Ok(false)
    }
    async fn unlink_channel_from_community(&self, _channel_ref: &ChatRef) -> anyhow::Result<bool> {
        Ok(false)
    }
    async fn forward_messages(
        &self,
        from_ref: Option<&ChatRef>,
        ids: &[i64],
        to_ref: &ChatRef,
    ) -> anyhow::Result<Vec<Option<i64>>>;
    async fn forward_to_main(
        &self,
        _from_ref: &ChatRef,
        ids: &[i64],
    ) -> anyhow::Result<Vec<Option<i64>>> {
        Ok(vec![None; ids.len()])
    }
    async fn edit_caption(
        &self,
        _channel_ref: Option<&ChatRef>,
        _msg_id: i64,
        _caption: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn scan_main_channel_media(&self, _min_id: i64) -> anyhow::Result<Vec<ScannedMedia>> {
        Ok(Vec::new())
    }
    async fn list_my_private_channels(&self) -> anyhow::Result<Vec<SavedChannel>>;
    async fn channel_exists(&self, channel_ref: &ChatRef) -> anyhow::Result<bool>;
    async fn messages_exist(
        &self,
        channel_ref: Option<&ChatRef>,
        ids: &[i64],
    ) -> anyhow::Result<Vec<bool>>;
    async fn list_dialogs(&self) -> anyhow::Result<Vec<DialogSummary>>;
    async fn scan_channel_media(
        &self,
        channel_ref: &ChatRef,
        min_id: i64,
    ) -> anyhow::Result<Vec<ScannedMedia>>;
    async fn scan_chat_media(
        &self,
        chat_ref: &ChatRef,
        min_id: i64,
    ) -> anyhow::Result<Vec<ScannedMedia>>;
    fn has_master_key(&self) -> bool;
}

#[derive(Clone)]
struct CachedLocation {
    dc_id: i32,
    location: tl::enums::InputFileLocation,
    cached_at: Instant,
}

pub struct TelegramStorage {
    client: Client,
    pool_handle: SenderPoolHandle,
    session: Arc<KeychainSession>,
    runner_task: Mutex<Option<JoinHandle<()>>>,
    updates_rx: Mutex<Option<mpsc::Receiver<UpdatesLike>>>,
    api_id: i32,
    api_hash: String,
    main_channel: RwLock<Option<SavedChannel>>,
    community: RwLock<Option<SavedChannel>>,
    mtproxy_bridge: Mutex<Option<MtProxyBridge>>,
    master_key: RwLock<Option<MasterKey>>,
    location_cache: RwLock<HashMap<String, CachedLocation>>,
    auth_dcs: Mutex<HashSet<i32>>,
}

impl TelegramStorage {
    pub fn connect(
        api_id: i32,
        api_hash: String,
        secret_store: Arc<dyn SecretStore>,
        fresh_session: bool,
    ) -> anyhow::Result<Self> {
        Self::connect_with_proxy(api_id, api_hash, secret_store, fresh_session, None)
    }

    pub fn connect_with_proxy(
        api_id: i32,
        api_hash: String,
        secret_store: Arc<dyn SecretStore>,
        fresh_session: bool,
        proxy_url: Option<String>,
    ) -> anyhow::Result<Self> {
        let session = if fresh_session {
            Arc::new(KeychainSession::fresh(secret_store))
        } else {
            Arc::new(
                KeychainSession::load(secret_store)
                    .context("failed to load session from Keychain")?,
            )
        };

        let cleaned_proxy = proxy_url
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let (effective_proxy_url, mtproxy_bridge, use_intermediate) = if let Some(ref raw) =
            cleaned_proxy
            && MtProxyConfig::is_mtproxy_url(raw)
        {
            let mt_cfg =
                MtProxyConfig::parse(raw).context("Failed to parse Telegram MTProxy URL")?;
            let dc_map = Arc::new(session.dc_ip_map());
            let bridge = MtProxyBridge::start_sync(mt_cfg, dc_map)
                .context("Failed to start local MTProxy bridge")?;
            let local_url = bridge.socks5_url();
            tracing::info!("MTProxy bridge active at {local_url}");
            (Some(local_url), Some(bridge), true)
        } else {
            (cleaned_proxy, None, false)
        };

        let mut params = ConnectionParams {
            device_model: "Kumo".to_string(),
            system_version: "macOS".to_string(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            proxy_url: effective_proxy_url,
            retry_policy: Box::new(AutoSleep {
                tries: NonZeroU32::new(8).unwrap(),
                threshold: Duration::from_secs(60),
                io_errors_as_flood_of: Some(Duration::from_secs(2)),
            }),
            ..Default::default()
        };
        if use_intermediate {
            params.transport =
                Box::new(|| Box::new(grammers_mtproto::transport::Intermediate::new()));
        }

        let pool = SenderPool::with_configuration(Arc::clone(&session), api_id, params);
        let pool_handle = pool.handle.thin.clone();
        let client = Client::new(pool.handle);
        let updates_rx = pool.updates;
        let runner = pool.runner;
        let runner_task = tokio::spawn(async move {
            runner.run().await;
        });

        Ok(Self {
            client,
            pool_handle,
            session,
            runner_task: Mutex::new(Some(runner_task)),
            updates_rx: Mutex::new(Some(updates_rx)),
            api_id,
            api_hash,
            main_channel: RwLock::new(None),
            community: RwLock::new(None),
            mtproxy_bridge: Mutex::new(mtproxy_bridge),
            master_key: RwLock::new(None),
            location_cache: RwLock::new(HashMap::new()),
            auth_dcs: Mutex::new(HashSet::new()),
        })
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn session(&self) -> &Arc<KeychainSession> {
        &self.session
    }

    pub async fn set_master_key(&self, key: Option<MasterKey>) {
        *self.master_key.write().await = key;
    }

    pub async fn master_key(&self) -> Option<MasterKey> {
        self.master_key.read().await.clone()
    }

    pub async fn set_main_channel(&self, channel: SavedChannel) {
        *self.main_channel.write().await = Some(channel);
    }

    pub async fn main_channel(&self) -> Option<SavedChannel> {
        self.main_channel.read().await.clone()
    }

    pub async fn set_community(&self, community: Option<SavedChannel>) {
        *self.community.write().await = community;
    }

    pub async fn community(&self) -> Option<SavedChannel> {
        self.community.read().await.clone()
    }

    async fn forward_messages_impl(
        &self,
        from_ref: Option<&ChatRef>,
        ids: &[i64],
        to_ref: Option<&ChatRef>,
    ) -> anyhow::Result<Vec<Option<i64>>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let from_peer = self.input_peer_for(from_ref).await?;
        let to_peer = self.input_peer_for(to_ref).await?;
        let msg_ids: Vec<i32> = ids.iter().map(|&i| i as i32).collect();
        let random_ids: Vec<i64> = ids.iter().map(|_| random_i64()).collect();

        let updates = self
            .client
            .invoke(&tl::functions::messages::ForwardMessages {
                silent: true,
                background: false,
                with_my_score: false,
                drop_author: true,
                drop_media_captions: false,
                noforwards: false,
                allow_paid_floodskip: false,
                from_ephemeral: false,
                from_peer,
                id: msg_ids,
                random_id: random_ids.clone(),
                to_peer,
                top_msg_id: None,
                reply_to: None,
                schedule_date: None,
                schedule_repeat_period: None,
                send_as: None,
                quick_reply_shortcut: None,
                effect: None,
                video_timestamp: None,
                allow_paid_stars: None,
                suggested_post: None,
            })
            .await?;

        Ok(extract_forwarded_ids(&updates, &random_ids))
    }

    /// Spawn an event-driven MTProto push-update listener (0% idle CPU, zero polling)
    /// that triggers `notify` ONLY when one of Kumo's watched channels/community receives an update.
    pub async fn spawn_channel_updates_watcher<F>(
        &self,
        notify: Arc<tokio::sync::Notify>,
        mut shutdown: watch::Receiver<bool>,
        is_watched: F,
    ) -> Option<JoinHandle<()>>
    where
        F: Fn(i64) -> bool + Send + Sync + 'static,
    {
        let mut rx = self.updates_rx.lock().await.take()?;
        Some(tokio::spawn(async move {
            loop {
                tokio::select! {
                    maybe_upd = rx.recv() => {
                        let Some(upd) = maybe_upd else {
                            break;
                        };
                        if is_watched_channel_activity(&upd, &is_watched) {
                            notify.notify_one();
                        }
                    }
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        }))
    }

    pub async fn disconnect(&self) {
        self.pool_handle.quit();
        if let Some(handle) = self.runner_task.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
        }
        if let Some(bridge) = self.mtproxy_bridge.lock().await.take() {
            bridge.stop();
        }
    }

    pub async fn is_authorized(&self) -> anyhow::Result<bool> {
        Ok(self.client.is_authorized().await?)
    }

    pub async fn me(&self) -> anyhow::Result<UserSummary> {
        let users = self
            .client
            .invoke(&tl::functions::users::GetUsers {
                id: vec![tl::enums::InputUser::UserSelf],
            })
            .await?;
        let user = users
            .into_iter()
            .find_map(|u| match u {
                tl::enums::User::User(u) => Some(u),
                tl::enums::User::Empty(_) => None,
            })
            .ok_or_else(|| anyhow!("Could not retrieve current Telegram user"))?;
        let name = [user.first_name.as_deref(), user.last_name.as_deref()]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        Ok(UserSummary {
            id: user.id.to_string(),
            name,
            username: user.username.unwrap_or_default(),
            phone: user.phone.unwrap_or_default(),
        })
    }

    // ---------- Auth: Phone + 2FA ----------

    pub async fn request_login_code(&self, phone: &str) -> anyhow::Result<LoginToken> {
        let token = self
            .client
            .request_login_code(phone, &self.api_hash)
            .await?;
        self.session.persist()?;
        Ok(token)
    }

    pub async fn sign_in_with_code(
        &self,
        token: &LoginToken,
        code: &str,
    ) -> Result<(), SignInError> {
        self.client.sign_in(token, code.trim()).await?;
        let _ = self.session.persist();
        Ok(())
    }

    pub async fn get_password_token(
        &self,
    ) -> anyhow::Result<grammers_client::client::PasswordToken> {
        let pwd: tl::types::account::Password = self
            .client
            .invoke(&tl::functions::account::GetPassword {})
            .await?
            .into();
        Ok(grammers_client::client::PasswordToken::new(pwd))
    }

    pub async fn check_password(
        &self,
        token: grammers_client::client::PasswordToken,
        password: &str,
    ) -> Result<(), SignInError> {
        self.client
            .check_password(token, password.as_bytes())
            .await?;
        let _ = self.session.persist();
        Ok(())
    }

    // ---------- Auth: QR Login ----------

    pub async fn qr_login<F>(
        &self,
        mut on_qr: F,
        mut cancel: watch::Receiver<bool>,
    ) -> anyhow::Result<QrLoginOutcome>
    where
        F: FnMut(String, i64) + Send,
    {
        let mut updates_rx = self.updates_rx.lock().await.take();

        loop {
            if *cancel.borrow() {
                if let Some(rx) = updates_rx {
                    *self.updates_rx.lock().await = Some(rx);
                }
                return Ok(QrLoginOutcome::Cancelled);
            }

            let req = tl::functions::auth::ExportLoginToken {
                api_id: self.api_id,
                api_hash: self.api_hash.clone(),
                except_ids: Vec::new(),
            };
            let invoke_fut = self.client.invoke(&req);

            let res = tokio::select! {
                _ = cancel.changed() => {
                    if let Some(rx) = updates_rx {
                        *self.updates_rx.lock().await = Some(rx);
                    }
                    return Ok(QrLoginOutcome::Cancelled);
                }
                timed = tokio::time::timeout(Duration::from_secs(20), invoke_fut) => {
                    match timed {
                        Ok(Ok(r)) => r,
                        Ok(Err(InvocationError::Rpc(e))) if e.name == "SESSION_PASSWORD_NEEDED" => {
                            let _ = self.session.persist();
                            if let Some(rx) = updates_rx {
                                *self.updates_rx.lock().await = Some(rx);
                            }
                            return Ok(QrLoginOutcome::PasswordRequired);
                        }
                        Ok(Err(e)) => {
                            if let Some(rx) = updates_rx {
                                *self.updates_rx.lock().await = Some(rx);
                            }
                            return Err(e.into());
                        }
                        Err(_) => {
                            if let Some(rx) = updates_rx {
                                *self.updates_rx.lock().await = Some(rx);
                            }
                            anyhow::bail!("Timed out reaching Telegram (20s). Check VPN or set a SOCKS5 proxy.");
                        }
                    }
                }
            };

            match res {
                tl::enums::auth::LoginToken::Success(_) => {
                    self.session.persist()?;
                    if let Some(rx) = updates_rx {
                        *self.updates_rx.lock().await = Some(rx);
                    }
                    return Ok(QrLoginOutcome::Authorized);
                }
                tl::enums::auth::LoginToken::MigrateTo(mig) => {
                    let old_dc = self.session.home_dc_id()?;
                    self.pool_handle.disconnect_from_dc(old_dc);
                    self.session.set_home_dc_id(mig.dc_id).await?;
                    match self
                        .client
                        .invoke(&tl::functions::auth::ImportLoginToken { token: mig.token })
                        .await
                    {
                        Ok(tl::enums::auth::LoginToken::Success(_)) => {
                            self.session.persist()?;
                            if let Some(rx) = updates_rx {
                                *self.updates_rx.lock().await = Some(rx);
                            }
                            return Ok(QrLoginOutcome::Authorized);
                        }
                        Err(InvocationError::Rpc(e)) if e.name == "SESSION_PASSWORD_NEEDED" => {
                            let _ = self.session.persist();
                            if let Some(rx) = updates_rx {
                                *self.updates_rx.lock().await = Some(rx);
                            }
                            return Ok(QrLoginOutcome::PasswordRequired);
                        }
                        Ok(_) => continue,
                        Err(e) => {
                            if let Some(rx) = updates_rx {
                                *self.updates_rx.lock().await = Some(rx);
                            }
                            return Err(e.into());
                        }
                    }
                }
                tl::enums::auth::LoginToken::Token(tok) => {
                    let url = login_token_url(&tok.token);
                    let expires_ms = (tok.expires as i64) * 1000;
                    on_qr(url, expires_ms);

                    let now_sec = Utc::now().timestamp();
                    let wait_secs = ((tok.expires as i64) - now_sec - 2).clamp(3, 28) as u64;
                    let deadline = tokio::time::sleep(Duration::from_secs(wait_secs));
                    tokio::pin!(deadline);

                    // Wait for UpdateLoginToken, cancellation, or token expiry
                    loop {
                        tokio::select! {
                            _ = &mut deadline => break,
                            _ = cancel.changed() => {
                                if *cancel.borrow() {
                                    if let Some(rx) = updates_rx {
                                        *self.updates_rx.lock().await = Some(rx);
                                    }
                                    return Ok(QrLoginOutcome::Cancelled);
                                }
                            }
                            upd = async {
                                match updates_rx.as_mut() {
                                    Some(rx) => rx.recv().await,
                                    None => std::future::pending().await,
                                }
                            } => {
                                if let Some(u) = upd && is_login_token_update(&u) {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    pub async fn logout(&self) -> anyhow::Result<()> {
        let _ = self.client.sign_out().await;
        self.session.clear()?;
        Ok(())
    }

    // ---------- Channel discovery / creation ----------

    pub async fn ensure_channel(
        &self,
        saved: Option<&SavedChannel>,
    ) -> anyhow::Result<(SavedChannel, bool)> {
        if let Some(ch) = saved
            && let (Ok(id), Ok(hash)) = (ch.id.parse::<i64>(), ch.hash.parse::<i64>())
        {
            let check = self
                .client
                .invoke(&tl::functions::channels::GetChannels {
                    id: vec![tl::enums::InputChannel::Channel(tl::types::InputChannel {
                        channel_id: id,
                        access_hash: hash,
                    })],
                })
                .await;
            if let Ok(chats) = check {
                let list = match chats {
                    tl::enums::messages::Chats::Chats(c) => c.chats,
                    tl::enums::messages::Chats::Slice(c) => c.chats,
                };
                if list
                    .iter()
                    .any(|c| matches!(c, tl::enums::Chat::Channel(cc) if !cc.left))
                {
                    let res = ch.clone();
                    self.set_main_channel(res.clone()).await;
                    return Ok((res, false));
                }
            }
        }

        // Search recent dialogs (bounded to 300 dialogs / 3 pages max so we never hit FLOOD_WAIT)
        let channels = self.fetch_creator_channels(300).await?;
        for ch in channels {
            if ch.title == CHANNEL_TITLE
                && let (Ok(id), Ok(hash)) = (ch.id.parse::<i64>(), ch.hash.parse::<i64>())
                && let Ok(tl::enums::messages::ChatFull::Full(full)) = self
                    .client
                    .invoke(&tl::functions::channels::GetFullChannel {
                        channel: tl::enums::InputChannel::Channel(tl::types::InputChannel {
                            channel_id: id,
                            access_hash: hash,
                        }),
                    })
                    .await
            {
                let about = match full.full_chat {
                    tl::enums::ChatFull::ChannelFull(cf) => cf.about,
                    tl::enums::ChatFull::Full(cf) => cf.about,
                    _ => String::new(),
                };
                if about.contains(CHANNEL_MARK) {
                    self.set_main_channel(ch.clone()).await;
                    return Ok((ch, false));
                }
            }
        }

        // Create new private channel
        let updates = self
            .client
            .invoke(&tl::functions::channels::CreateChannel {
                broadcast: true,
                megagroup: false,
                for_import: false,
                forum: false,
                title: CHANNEL_TITLE.to_string(),
                about: format!("Kumo storage. Do not delete the messages here. {CHANNEL_MARK}"),
                geo_point: None,
                address: None,
                ttl_period: None,
            })
            .await?;

        let created = extract_channel_from_updates(&updates)
            .ok_or_else(|| anyhow!("CreateChannel returned no channel entity"))?;
        self.set_main_channel(created.clone()).await;
        Ok((created, true))
    }

    /// Ensures a Telegram Layer 233 Community (`Kumo`) exists around the main channel so all
    /// subfolder private channels can be linked directly inside it (`communities.togglePeerLink`).
    /// Falls back gracefully to `Ok(None)` if Telegram rejects `communities.*` on this account.
    pub async fn ensure_community(
        &self,
        saved: Option<&SavedChannel>,
    ) -> anyhow::Result<Option<SavedChannel>> {
        // 1. Check joined communities first (verifies saved ID or discovers existing Kumo community)
        match self
            .client
            .invoke(&tl::functions::communities::GetJoinedCommunities {})
            .await
        {
            Ok(chats) => {
                let list = match chats {
                    tl::enums::messages::Chats::Chats(c) => c.chats,
                    tl::enums::messages::Chats::Slice(c) => c.chats,
                };
                if let Some(saved_comm) = saved
                    && let Some((found, collapsed)) = list.iter().find_map(|c| match c {
                        tl::enums::Chat::Community(cm)
                            if !cm.left && cm.id.to_string() == saved_comm.id =>
                        {
                            Some((
                                SavedChannel {
                                    id: cm.id.to_string(),
                                    hash: cm
                                        .access_hash
                                        .map(|h| h.to_string())
                                        .unwrap_or_else(|| saved_comm.hash.clone()),
                                    title: cm.title.clone(),
                                },
                                cm.collapsed_in_dialogs,
                            ))
                        }
                        _ => None,
                    })
                {
                    self.set_community(Some(found.clone())).await;
                    if !collapsed {
                        self.enable_community_single_chat_mode().await;
                    }
                    return Ok(Some(found));
                }
                if let Some((found, collapsed)) = list.iter().find_map(|c| match c {
                    tl::enums::Chat::Community(cm)
                        if cm.creator && !cm.left && cm.title == CHANNEL_TITLE =>
                    {
                        Some((
                            SavedChannel {
                                id: cm.id.to_string(),
                                hash: cm.access_hash.unwrap_or(0).to_string(),
                                title: cm.title.clone(),
                            },
                            cm.collapsed_in_dialogs,
                        ))
                    }
                    _ => None,
                }) {
                    self.set_community(Some(found.clone())).await;
                    if !collapsed {
                        self.enable_community_single_chat_mode().await;
                    }
                    return Ok(Some(found));
                }
            }
            Err(InvocationError::Rpc(e)) => {
                warn!(
                    "Telegram communities.getJoinedCommunities returned RPC {} ({}); skipping community wrap",
                    e.code, e.name
                );
                return Ok(None);
            }
            Err(e) => {
                warn!("Telegram communities.getJoinedCommunities failed: {e}");
                return Ok(None);
            }
        }

        // 2. Create a new Community wrapping the main Kumo channel
        let main_peer = self.input_peer_for(None).await?;
        match self
            .client
            .invoke(&tl::functions::communities::Create {
                hidden: false,
                title: CHANNEL_TITLE.to_string(),
                about: Some(format!("Kumo Cloud Drive Community. {CHANNEL_MARK}")),
                peer: main_peer,
            })
            .await
        {
            Ok(updates) => {
                if let Some(created) = extract_community_from_updates(&updates) {
                    tracing::info!(
                        "Created Telegram Community '{}' (id={})",
                        created.title,
                        created.id
                    );
                    self.set_community(Some(created.clone())).await;
                    self.enable_community_single_chat_mode().await;
                    Ok(Some(created))
                } else {
                    warn!("communities.create succeeded but returned no Community entity");
                    Ok(None)
                }
            }
            Err(InvocationError::Rpc(e)) => {
                warn!(
                    "Telegram communities.create unavailable on this account (RPC {} {}); using standalone folder channels",
                    e.code, e.name
                );
                Ok(None)
            }
            Err(e) => {
                warn!("Telegram communities.create failed: {e}");
                Ok(None)
            }
        }
    }

    /// Enables Telegram's "Show as one chat" (`collapsed_in_dialogs = true`) toggle on the Kumo Community
    /// so all linked subfolder channels stay neatly collapsed inside the single Kumo Community entry.
    async fn enable_community_single_chat_mode(&self) {
        let Some(community) = self.community_input_channel().await else {
            return;
        };
        match self
            .client
            .invoke(
                &tl::functions::communities::ToggleCommunityCollapsedInDialogs {
                    collapsed: true,
                    community,
                },
            )
            .await
        {
            Ok(_) => {
                tracing::info!(
                    "Enabled 'Show as one chat' (collapsed_in_dialogs) on Kumo Community"
                );
            }
            Err(InvocationError::Rpc(e)) => {
                warn!(
                    "communities.toggleCommunityCollapsedInDialogs returned RPC {} {}",
                    e.code, e.name
                );
            }
            Err(e) => {
                warn!("communities.toggleCommunityCollapsedInDialogs failed: {e}");
            }
        }
    }

    async fn community_input_channel(&self) -> Option<tl::enums::InputChannel> {
        let comm = self.community.read().await.clone()?;
        let id = comm.id.parse::<i64>().ok()?;
        let hash = comm.hash.parse::<i64>().ok()?;
        Some(tl::enums::InputChannel::Channel(tl::types::InputChannel {
            channel_id: id,
            access_hash: hash,
        }))
    }

    async fn fetch_creator_channels(
        &self,
        max_dialogs: usize,
    ) -> anyhow::Result<Vec<SavedChannel>> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut scanned_dialogs = 0usize;
        let mut offset_date = 0i32;
        let mut offset_id = 0i32;
        let mut offset_peer = tl::enums::InputPeer::Empty;

        while scanned_dialogs < max_dialogs {
            let res = self
                .client
                .invoke(&tl::functions::messages::GetDialogs {
                    exclude_pinned: false,
                    folder_id: None,
                    offset_date,
                    offset_id,
                    offset_peer: offset_peer.clone(),
                    limit: 100,
                    hash: 0,
                })
                .await?;

            let (dialogs, messages, chats, is_final_page) = match res {
                tl::enums::messages::Dialogs::Dialogs(d) => (d.dialogs, d.messages, d.chats, true),
                tl::enums::messages::Dialogs::Slice(d) => (d.dialogs, d.messages, d.chats, false),
                tl::enums::messages::Dialogs::NotModified(_) => break,
            };
            if dialogs.is_empty() {
                break;
            }
            scanned_dialogs += dialogs.len();

            let mut last_peer_ref = tl::enums::InputPeer::Empty;
            let mut last_msg_id = 0i32;
            let mut last_date = 0i32;

            for chat in &chats {
                if let tl::enums::Chat::Channel(c) = chat
                    && c.broadcast
                    && c.creator
                    && !c.left
                    && c.username.as_deref().unwrap_or("").is_empty()
                    && seen.insert(c.id)
                {
                    out.push(SavedChannel {
                        id: c.id.to_string(),
                        hash: c.access_hash.unwrap_or(0).to_string(),
                        title: c.title.clone(),
                    });
                }
            }

            if is_final_page || dialogs.len() < 100 {
                break;
            }

            // Find the last regular dialog (skipping folder stubs) and resolve its message date
            if let Some(last_d) = dialogs.iter().rev().find_map(|d| match d {
                tl::enums::Dialog::Dialog(dd) => Some(dd),
                _ => None,
            }) {
                last_msg_id = last_d.top_message;
                for m in &messages {
                    match m {
                        tl::enums::Message::Message(mm) if mm.id == last_msg_id => {
                            last_date = mm.date;
                            break;
                        }
                        tl::enums::Message::Service(ms) if ms.id == last_msg_id => {
                            last_date = ms.date;
                            break;
                        }
                        _ => {}
                    }
                }
                last_peer_ref = peer_to_input_peer(&last_d.peer, &chats);
            }

            // Guard against zero/stalled cursor to guarantee termination
            if last_msg_id == 0
                || last_date == 0
                || (last_date == offset_date && last_msg_id == offset_id)
            {
                break;
            }
            offset_id = last_msg_id;
            offset_date = last_date;
            offset_peer = last_peer_ref;
        }
        Ok(out)
    }

    // ---------- Peer helpers ----------

    async fn input_peer_for(
        &self,
        channel_ref: Option<&ChatRef>,
    ) -> anyhow::Result<tl::enums::InputPeer> {
        match channel_ref {
            None => {
                let ch = self
                    .main_channel
                    .read()
                    .await
                    .clone()
                    .ok_or_else(|| anyhow!("Main Kumo channel not initialized"))?;
                Ok(tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
                    channel_id: ch.id.parse()?,
                    access_hash: ch.hash.parse()?,
                }))
            }
            Some(r) => match r.kind.as_str() {
                "self" => Ok(tl::enums::InputPeer::PeerSelf),
                "channel" => Ok(tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
                    channel_id: r.id.as_deref().unwrap_or("0").parse()?,
                    access_hash: r.hash.as_deref().unwrap_or("0").parse()?,
                })),
                "chat" => Ok(tl::enums::InputPeer::Chat(tl::types::InputPeerChat {
                    chat_id: r.id.as_deref().unwrap_or("0").parse()?,
                })),
                "user" => Ok(tl::enums::InputPeer::User(tl::types::InputPeerUser {
                    user_id: r.id.as_deref().unwrap_or("0").parse()?,
                    access_hash: r.hash.as_deref().unwrap_or("0").parse()?,
                })),
                other => Err(anyhow!("Unknown chat ref type: {other}")),
            },
        }
    }

    async fn input_channel_for(
        &self,
        channel_ref: Option<&ChatRef>,
    ) -> anyhow::Result<tl::enums::InputChannel> {
        match channel_ref {
            None => {
                let ch = self
                    .main_channel
                    .read()
                    .await
                    .clone()
                    .ok_or_else(|| anyhow!("Main Kumo channel not initialized"))?;
                Ok(tl::enums::InputChannel::Channel(tl::types::InputChannel {
                    channel_id: ch.id.parse()?,
                    access_hash: ch.hash.parse()?,
                }))
            }
            Some(r) if r.kind == "channel" => {
                Ok(tl::enums::InputChannel::Channel(tl::types::InputChannel {
                    channel_id: r.id.as_deref().unwrap_or("0").parse()?,
                    access_hash: r.hash.as_deref().unwrap_or("0").parse()?,
                }))
            }
            _ => Err(anyhow!("Expected channel ref")),
        }
    }

    // ---------- DC auth migration helper ----------

    async fn ensure_auth_in_dc(&self, target_dc: i32) -> anyhow::Result<()> {
        let home_dc = self.session.home_dc_id()?;
        if target_dc == home_dc {
            return Ok(());
        }
        let mut guard = self.auth_dcs.lock().await;
        if guard.contains(&target_dc) {
            return Ok(());
        }
        let tl::enums::auth::ExportedAuthorization::Authorization(exp) = self
            .client
            .invoke(&tl::functions::auth::ExportAuthorization { dc_id: target_dc })
            .await?;
        self.client
            .invoke_in_dc(
                target_dc,
                &tl::functions::auth::ImportAuthorization {
                    id: exp.id,
                    bytes: exp.bytes,
                },
            )
            .await?;
        guard.insert(target_dc);
        Ok(())
    }

    // ---------- Message & FileLocation lookup ----------

    fn cache_key(part: &FilePart) -> String {
        let prefix = match &part.chat {
            Some(c) => c.ref_key(),
            None => "tdc".to_string(),
        };
        match &part.thumb {
            Some(t) => format!("{prefix}:{}:{t}", part.msg_id),
            None => format!("{prefix}:{}", part.msg_id),
        }
    }

    async fn resolve_location(
        &self,
        part: &FilePart,
        force_refresh: bool,
    ) -> anyhow::Result<CachedLocation> {
        let key = Self::cache_key(part);
        if !force_refresh
            && let Some(cached) = self.location_cache.read().await.get(&key)
            && cached.cached_at.elapsed() < Duration::from_secs(25 * 60)
        {
            return Ok(cached.clone());
        }

        let msgs = self
            .fetch_messages_by_id(part.chat.as_ref(), &[part.msg_id])
            .await?;
        let msg = msgs
            .into_iter()
            .find_map(|m| match m {
                tl::enums::Message::Message(mm) if mm.id as i64 == part.msg_id => Some(mm),
                _ => None,
            })
            .ok_or_else(|| anyhow!("ENOENT: Message {} not found on Telegram", part.msg_id))?;

        let loc = extract_file_location(&msg, part.thumb.as_deref())
            .ok_or_else(|| anyhow!("ENOENT: Message {} has no downloadable media", part.msg_id))?;

        let cached = CachedLocation {
            dc_id: loc.0,
            location: loc.1,
            cached_at: Instant::now(),
        };
        self.location_cache
            .write()
            .await
            .insert(key, cached.clone());
        Ok(cached)
    }

    async fn fetch_messages_by_id(
        &self,
        channel_ref: Option<&ChatRef>,
        ids: &[i64],
    ) -> anyhow::Result<Vec<tl::enums::Message>> {
        let input_ids: Vec<tl::enums::InputMessage> = ids
            .iter()
            .map(|&id| tl::enums::InputMessage::Id(tl::types::InputMessageId { id: id as i32 }))
            .collect();

        let is_channel = match channel_ref {
            None => true,
            Some(r) => r.kind == "channel",
        };

        let res = if is_channel {
            let channel = self.input_channel_for(channel_ref).await?;
            self.client
                .invoke(&tl::functions::channels::GetMessages {
                    channel,
                    id: input_ids,
                })
                .await?
        } else {
            self.client
                .invoke(&tl::functions::messages::GetMessages { id: input_ids })
                .await?
        };

        Ok(unpack_tl_messages(res))
    }

    // ---------- Chunked Parallel Upload (>1.9 GiB split + optional AES-256-CTR) ----------

    pub async fn upload_stream_split<R, F>(
        &self,
        virtual_path: &str,
        reader: &mut R,
        total_size: u64,
        channel_ref: Option<&ChatRef>,
        encrypt: bool,
        mut on_progress: F,
    ) -> anyhow::Result<Vec<FilePart>>
    where
        R: AsyncRead + Unpin + Send,
        F: FnMut(u64, u64) + Send,
    {
        if total_size == 0 {
            return Ok(Vec::new());
        }

        let master_key =
            if encrypt {
                Some(
                    self.master_key.read().await.clone().ok_or_else(|| {
                        anyhow!("Encryption enabled but master key is not unlocked")
                    })?,
                )
            } else {
                None
            };

        let total_parts_count = total_size.div_ceil(PART_SIZE).max(1);
        let base_name = base_of(virtual_path);
        let peer = self.input_peer_for(channel_ref).await?;

        let mut uploaded_parts: Vec<FilePart> = Vec::new();
        let mut remaining = total_size;
        let mut uploaded_total = 0u64;

        for part_idx in 0..total_parts_count {
            let this_part_size = remaining.min(PART_SIZE);
            let tg_name = if master_key.is_some() {
                let mut rnd = [0u8; 8];
                rand::rng().fill_bytes(&mut rnd);
                format!("{}.tdc", hex::encode(rnd))
            } else if total_parts_count > 1 {
                format!("{base_name}.parte{:03}", part_idx + 1)
            } else {
                base_name.clone()
            };

            let caption = if master_key.is_some() {
                "🔒 Kumo (encrypted file)".to_string()
            } else if total_parts_count > 1 {
                format!(
                    "📁 {virtual_path} (part {}/{})",
                    part_idx + 1,
                    total_parts_count
                )
            } else {
                format!("📁 {virtual_path}")
            };

            let res = self
                .upload_single_part(
                    reader,
                    this_part_size,
                    &tg_name,
                    &caption,
                    &peer,
                    master_key.as_ref(),
                    |done_in_part| on_progress(uploaded_total + done_in_part, total_size),
                )
                .await;

            match res {
                Ok((msg_id, cx_iv)) => {
                    uploaded_total += this_part_size;
                    remaining -= this_part_size;
                    uploaded_parts.push(FilePart {
                        msg_id,
                        size: this_part_size,
                        chat: channel_ref.cloned(),
                        dono: channel_ref.map(|_| true),
                        cx: cx_iv,
                        thumb: None,
                    });
                }
                Err(e) => {
                    // Roll back any already-uploaded parts on error
                    if !uploaded_parts.is_empty() {
                        let ids: Vec<i64> = uploaded_parts.iter().map(|p| p.msg_id).collect();
                        let _ = self.delete_messages(&ids, channel_ref).await;
                    }
                    return Err(e);
                }
            }
        }

        Ok(uploaded_parts)
    }

    #[allow(clippy::too_many_arguments)]
    async fn upload_single_part<R, F>(
        &self,
        reader: &mut R,
        part_size: u64,
        tg_name: &str,
        caption: &str,
        peer: &tl::enums::InputPeer,
        master_key: Option<&MasterKey>,
        mut on_progress: F,
    ) -> anyhow::Result<(i64, Option<String>)>
    where
        R: AsyncRead + Unpin + Send,
        F: FnMut(u64) + Send,
    {
        let file_id = random_i64();
        let is_big = part_size > BIG_FILE_THRESHOLD;
        let total_chunks = part_size.div_ceil(UPLOAD_CHUNK_SIZE as u64).max(1) as i32;

        let mut cipher = master_key.map(CtrStreamCipher::new);
        let cx_iv = cipher.as_ref().map(|c| c.iv_base64());

        let mut in_flight: FuturesUnordered<JoinHandle<anyhow::Result<usize>>> =
            FuturesUnordered::new();
        let mut remaining = part_size;
        let mut chunk_idx = 0i32;
        let mut sent_bytes = 0u64;

        while remaining > 0 {
            while in_flight.len() >= UPLOAD_WORKERS {
                if let Some(res) = in_flight.next().await {
                    let n = res??;
                    sent_bytes += n as u64;
                    on_progress(sent_bytes);
                }
            }

            let want = (remaining as usize).min(UPLOAD_CHUNK_SIZE);
            let mut buf = vec![0u8; want];
            let mut got = 0usize;
            while got < want {
                let n = reader.read(&mut buf[got..]).await?;
                if n == 0 {
                    return Err(anyhow!(
                        "Unexpected EOF during upload (expected {part_size} bytes)"
                    ));
                }
                got += n;
            }
            if let Some(ref mut c) = cipher {
                c.apply_in_place(&mut buf);
            }
            remaining -= want as u64;

            let client = self.client.clone();
            let idx = chunk_idx;
            chunk_idx += 1;

            let handle = tokio::spawn(async move {
                upload_chunk_with_retry(&client, file_id, idx, total_chunks, is_big, buf).await
            });
            in_flight.push(handle);
        }

        while let Some(res) = in_flight.next().await {
            let n = res??;
            sent_bytes += n as u64;
            on_progress(sent_bytes);
        }

        let input_file = if is_big {
            tl::enums::InputFile::Big(tl::types::InputFileBig {
                id: file_id,
                parts: total_chunks,
                name: tg_name.to_string(),
            })
        } else {
            tl::enums::InputFile::File(tl::types::InputFile {
                id: file_id,
                parts: total_chunks,
                name: tg_name.to_string(),
                md5_checksum: String::new(),
            })
        };

        let media =
            tl::enums::InputMedia::UploadedDocument(tl::types::InputMediaUploadedDocument {
                nosound_video: false,
                force_file: true,
                spoiler: false,
                file: input_file,
                thumb: None,
                mime_type: "application/octet-stream".to_string(),
                attributes: vec![tl::enums::DocumentAttribute::Filename(
                    tl::types::DocumentAttributeFilename {
                        file_name: tg_name.to_string(),
                    },
                )],
                stickers: None,
                video_cover: None,
                video_timestamp: None,
                ttl_seconds: None,
            });

        let caption_trimmed: String = caption.chars().take(1000).collect();
        let updates = self
            .client
            .invoke(&tl::functions::messages::SendMedia {
                silent: true,
                background: false,
                clear_draft: false,
                noforwards: false,
                update_stickersets_order: false,
                invert_media: false,
                allow_paid_floodskip: false,
                peer: peer.clone(),
                reply_to: None,
                media,
                message: caption_trimmed,
                random_id: random_i64(),
                reply_markup: None,
                entities: None,
                schedule_date: None,
                schedule_repeat_period: None,
                send_as: None,
                quick_reply_shortcut: None,
                effect: None,
                allow_paid_stars: None,
                suggested_post: None,
            })
            .await?;

        let msg_id = extract_sent_message_id(&updates)
            .ok_or_else(|| anyhow!("SendMedia did not return a message ID"))?;
        Ok((msg_id, cx_iv))
    }

    async fn download_raw_chunk(
        &self,
        part: &FilePart,
        aligned_offset: u64,
    ) -> anyhow::Result<Vec<u8>> {
        let mut force_refresh = false;
        let mut override_dc: Option<i32> = None;

        for attempt in 0..6u32 {
            let loc = self.resolve_location(part, force_refresh).await?;
            let dc = override_dc.unwrap_or(loc.dc_id);

            let req = tl::functions::upload::GetFile {
                precise: true,
                cdn_supported: false,
                location: loc.location.clone(),
                offset: aligned_offset as i64,
                limit: READ_CHUNK_SIZE as i32,
            };

            match self.client.invoke_in_dc(dc, &req).await {
                Ok(tl::enums::upload::File::File(f)) => return Ok(f.bytes),
                Ok(tl::enums::upload::File::CdnRedirect(_)) => {
                    return Err(anyhow!("Unexpected CDN redirect"));
                }
                Err(InvocationError::Rpc(e)) if e.name == "AUTH_KEY_UNREGISTERED" => {
                    self.ensure_auth_in_dc(dc).await?;
                    continue;
                }
                Err(InvocationError::Rpc(e)) if e.code == 303 => {
                    if let Some(new_dc) = e.value {
                        override_dc = Some(new_dc as i32);
                        continue;
                    }
                    return Err(InvocationError::Rpc(e).into());
                }
                Err(InvocationError::Rpc(e)) if e.name.starts_with("FILE_REFERENCE") => {
                    force_refresh = true;
                    continue;
                }
                Err(InvocationError::Rpc(e)) if e.code == 420 => {
                    let secs = e.value.unwrap_or(2).min(30) as u64;
                    warn!("FLOOD_WAIT {secs}s while reading chunk");
                    tokio::time::sleep(Duration::from_secs(secs)).await;
                    continue;
                }
                Err(e) if attempt < 5 => {
                    debug!("Transient download error (attempt {}): {e}", attempt + 1);
                    tokio::time::sleep(Duration::from_millis(500 * (attempt as u64 + 1))).await;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(anyhow!("Failed to download chunk after retries"))
    }
}

#[async_trait]
impl StorageBackend for TelegramStorage {
    async fn read_part_chunk(
        &self,
        part: &FilePart,
        aligned_offset: u64,
    ) -> anyhow::Result<Vec<u8>> {
        let mut bytes = self.download_raw_chunk(part, aligned_offset).await?;
        if let Some(ref iv_b64) = part.cx {
            let key = self.master_key.read().await.clone().ok_or_else(|| {
                anyhow!("EACCES: File is encrypted; unlock with master password first")
            })?;
            apply_ctr_in_place(&key, iv_b64, aligned_offset, &mut bytes)?;
        }
        Ok(bytes)
    }

    async fn read_range(
        &self,
        parts: &[FilePart],
        offset: u64,
        len: usize,
    ) -> anyhow::Result<Vec<u8>> {
        if len == 0 || parts.is_empty() {
            return Ok(Vec::new());
        }
        let end_exclusive = offset.saturating_add(len as u64);
        let mut out = Vec::with_capacity(len);
        let mut part_start = 0u64;

        for part in parts {
            let part_end = part_start.saturating_add(part.size);
            if part_end > offset && part_start < end_exclusive {
                let rel_start = offset.saturating_sub(part_start);
                let rel_end = end_exclusive.min(part_end) - part_start;

                let first_chunk = (rel_start / READ_CHUNK_SIZE as u64) * READ_CHUNK_SIZE as u64;
                let mut chunk_offsets = Vec::new();
                let mut o = first_chunk;
                while o < rel_end {
                    chunk_offsets.push(o);
                    o += READ_CHUNK_SIZE as u64;
                }

                // Download chunks with bounded concurrency (preserving order)
                let mut fetched: HashMap<u64, Vec<u8>> = HashMap::new();
                for batch in chunk_offsets.chunks(DOWNLOAD_WORKERS) {
                    let mut futs = FuturesUnordered::new();
                    for &co in batch {
                        futs.push(async move {
                            let data = self.read_part_chunk(part, co).await?;
                            Ok::<(u64, Vec<u8>), anyhow::Error>((co, data))
                        });
                    }
                    while let Some(res) = futs.next().await {
                        let (co, data) = res?;
                        fetched.insert(co, data);
                    }
                }

                for co in chunk_offsets {
                    if let Some(chunk) = fetched.get(&co) {
                        let s = rel_start.saturating_sub(co) as usize;
                        let e = ((rel_end - co) as usize).min(chunk.len());
                        if s < e {
                            out.extend_from_slice(&chunk[s..e]);
                        }
                        if chunk.len() < READ_CHUNK_SIZE {
                            break;
                        }
                    }
                }
            }
            part_start = part_end;
        }
        Ok(out)
    }

    async fn upload_bytes(
        &self,
        virtual_path: &str,
        data: &[u8],
        channel_ref: Option<&ChatRef>,
        encrypt: bool,
    ) -> anyhow::Result<Vec<FilePart>> {
        let mut cursor = std::io::Cursor::new(data);
        self.upload_stream_split(
            virtual_path,
            &mut cursor,
            data.len() as u64,
            channel_ref,
            encrypt,
            |_, _| {},
        )
        .await
    }

    async fn upload_file_with_progress(
        &self,
        virtual_path: &str,
        local_path: &std::path::Path,
        channel_ref: Option<&ChatRef>,
        encrypt: bool,
        on_progress: Option<ProgressCallback>,
    ) -> anyhow::Result<Vec<FilePart>> {
        let mut file = tokio::fs::File::open(local_path).await?;
        let size = file.metadata().await?.len();
        self.upload_stream_split(
            virtual_path,
            &mut file,
            size,
            channel_ref,
            encrypt,
            |done, total| {
                if let Some(ref cb) = on_progress {
                    cb(done, total);
                }
            },
        )
        .await
    }

    async fn delete_messages(
        &self,
        ids: &[i64],
        channel_ref: Option<&ChatRef>,
    ) -> anyhow::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        if let Some(r) = channel_ref
            && r.kind != "channel"
        {
            return Ok(()); // Only delete inside Kumo channels
        }
        let channel = self.input_channel_for(channel_ref).await?;
        for batch in ids.chunks(100) {
            let batch_i32: Vec<i32> = batch.iter().map(|&id| id as i32).collect();
            self.client
                .invoke(&tl::functions::channels::DeleteMessages {
                    channel: channel.clone(),
                    id: batch_i32,
                })
                .await?;
        }
        Ok(())
    }

    async fn backup_index(&self, doc: &IndexDocument) -> anyhow::Result<i64> {
        let bytes = serde_json::to_vec(doc)?;
        let peer = self.input_peer_for(None).await?;
        let caption = format!("{CHANNEL_MARK} index rev {}", doc.rev);
        let mut cursor = std::io::Cursor::new(bytes.as_slice());
        let (msg_id, _) = self
            .upload_single_part(
                &mut cursor,
                bytes.len() as u64,
                INDEX_FILE_NAME,
                &caption,
                &peer,
                None,
                |_| {},
            )
            .await?;

        // Pin index silently
        self.client
            .invoke(&tl::functions::messages::UpdatePinnedMessage {
                silent: true,
                unpin: false,
                pm_oneside: false,
                peer,
                id: msg_id as i32,
            })
            .await?;

        Ok(msg_id)
    }

    async fn find_latest_index(
        &self,
        known_msg_id: Option<i64>,
    ) -> anyhow::Result<Option<RemoteIndexResult>> {
        let peer = self.input_peer_for(None).await?;

        // 1. Check recent channel history first (avoids search indexing lag)
        let hist = self
            .client
            .invoke(&tl::functions::messages::GetHistory {
                peer: peer.clone(),
                offset_id: 0,
                offset_date: 0,
                add_offset: 0,
                limit: 30,
                max_id: 0,
                min_id: 0,
                hash: 0,
            })
            .await?;

        let mut best = find_best_index_message(&unpack_tl_messages(hist));

        // 2. Fallback to channel search if not in last 30 messages
        if best.is_none() {
            let searched = self
                .client
                .invoke(&tl::functions::messages::Search {
                    peer,
                    q: INDEX_FILE_NAME.to_string(),
                    from_id: None,
                    saved_peer_id: None,
                    saved_reaction: None,
                    top_msg_id: None,
                    filter: tl::enums::MessagesFilter::InputMessagesFilterDocument,
                    min_date: 0,
                    max_date: 0,
                    offset_id: 0,
                    add_offset: 0,
                    limit: 30,
                    max_id: 0,
                    min_id: 0,
                    hash: 0,
                })
                .await?;
            best = find_best_index_message(&unpack_tl_messages(searched));
        }

        let Some((msg_id, size)) = best else {
            return Ok(None);
        };

        if let Some(known) = known_msg_id
            && msg_id <= known
        {
            return Ok(Some(RemoteIndexResult {
                msg_id,
                unchanged: true,
                document: None,
            }));
        }

        let part = FilePart {
            msg_id,
            size,
            chat: None,
            dono: None,
            cx: None,
            thumb: None,
        };
        let raw = self.read_range(&[part], 0, size as usize).await?;
        let doc: IndexDocument = serde_json::from_slice(&raw)?;
        Ok(Some(RemoteIndexResult {
            msg_id,
            unchanged: false,
            document: Some(doc),
        }))
    }

    async fn create_folder_channel(&self, title: &str) -> anyhow::Result<ChatRef> {
        let trimmed: String = title.chars().take(128).collect();
        let updates = self
            .client
            .invoke(&tl::functions::channels::CreateChannel {
                broadcast: true,
                megagroup: false,
                for_import: false,
                forum: false,
                title: trimmed,
                about: format!(
                    "Kumo folder. Whatever you send here shows up in the folder on your computer. {FOLDER_CHANNEL_MARK}"
                ),
                geo_point: None,
                address: None,
                ttl_period: None,
            })
            .await?;
        let created = extract_channel_from_updates(&updates)
            .ok_or_else(|| anyhow!("CreateChannel returned no channel entity"))?;
        let cref = ChatRef::channel(created.id, created.hash);
        if let Err(e) = self.link_channel_to_community(&cref).await {
            debug!(
                "Could not link folder channel '{}' into Kumo community: {e}",
                created.title
            );
        }
        Ok(cref)
    }

    async fn link_channel_to_community(&self, channel_ref: &ChatRef) -> anyhow::Result<bool> {
        let Some(community) = self.community_input_channel().await else {
            return Ok(false);
        };
        let peer = self.input_peer_for(Some(channel_ref)).await?;
        match self
            .client
            .invoke(&tl::functions::communities::TogglePeerLink {
                visible: true,
                hidden: false,
                deleted: false,
                community,
                peer,
            })
            .await
        {
            Ok(ok) => {
                debug!(
                    "Linked channel {:?} into Kumo community (ok={ok})",
                    channel_ref.id
                );
                Ok(ok)
            }
            Err(InvocationError::Rpc(e)) if e.name == "PEER_LINK_NOT_MODIFIED" => Ok(true),
            Err(InvocationError::Rpc(e)) => {
                warn!(
                    "communities.togglePeerLink(visible=true) returned RPC {} {} for channel {:?}",
                    e.code, e.name, channel_ref.id
                );
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }

    async fn unlink_channel_from_community(&self, channel_ref: &ChatRef) -> anyhow::Result<bool> {
        let Some(community) = self.community_input_channel().await else {
            return Ok(false);
        };
        let peer = self.input_peer_for(Some(channel_ref)).await?;
        match self
            .client
            .invoke(&tl::functions::communities::TogglePeerLink {
                visible: false,
                hidden: false,
                deleted: true,
                community,
                peer,
            })
            .await
        {
            Ok(ok) => Ok(ok),
            Err(InvocationError::Rpc(e)) if e.name == "PEER_LINK_NOT_MODIFIED" => Ok(true),
            Err(InvocationError::Rpc(e)) => {
                warn!(
                    "communities.togglePeerLink(deleted=true) returned RPC {} {} for channel {:?}",
                    e.code, e.name, channel_ref.id
                );
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }

    async fn rename_channel(&self, channel_ref: &ChatRef, title: &str) -> anyhow::Result<()> {
        let channel = self.input_channel_for(Some(channel_ref)).await?;
        let trimmed: String = title.chars().take(128).collect();
        self.client
            .invoke(&tl::functions::channels::EditTitle {
                channel,
                title: trimmed,
            })
            .await?;
        Ok(())
    }

    async fn forward_messages(
        &self,
        from_ref: Option<&ChatRef>,
        ids: &[i64],
        to_ref: &ChatRef,
    ) -> anyhow::Result<Vec<Option<i64>>> {
        self.forward_messages_impl(from_ref, ids, Some(to_ref))
            .await
    }

    async fn forward_to_main(
        &self,
        from_ref: &ChatRef,
        ids: &[i64],
    ) -> anyhow::Result<Vec<Option<i64>>> {
        self.forward_messages_impl(Some(from_ref), ids, None).await
    }

    async fn edit_caption(
        &self,
        channel_ref: Option<&ChatRef>,
        msg_id: i64,
        caption: &str,
    ) -> anyhow::Result<()> {
        let peer = self.input_peer_for(channel_ref).await?;
        let res = self
            .client
            .invoke(&tl::functions::messages::EditMessage {
                no_webpage: false,
                invert_media: false,
                peer,
                id: msg_id as i32,
                message: Some(caption.to_string()),
                media: None,
                reply_markup: None,
                entities: None,
                schedule_date: None,
                schedule_repeat_period: None,
                quick_reply_shortcut_id: None,
                rich_message: None,
            })
            .await;
        match res {
            Ok(_) => Ok(()),
            Err(InvocationError::Rpc(e)) if e.name == "MESSAGE_NOT_MODIFIED" => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    async fn scan_main_channel_media(&self, min_id: i64) -> anyhow::Result<Vec<ScannedMedia>> {
        let Some(main_ch) = self.main_channel().await else {
            return Ok(Vec::new());
        };
        let cref = ChatRef::channel(main_ch.id, main_ch.hash);
        self.scan_channel_media(&cref, min_id).await
    }

    async fn list_my_private_channels(&self) -> anyhow::Result<Vec<SavedChannel>> {
        let main_id = self
            .main_channel
            .read()
            .await
            .as_ref()
            .map(|c| c.id.clone());

        // When the Kumo Community is active, discover ONLY channels linked into the Kumo Community
        // (plus any channel explicitly tagged with #kumo-folder), never unrelated personal channels.
        if let Some(comm_ic) = self.community_input_channel().await
            && let Ok(tl::enums::messages::ChatFull::Full(full)) = self
                .client
                .invoke(&tl::functions::channels::GetFullChannel { channel: comm_ic })
                .await
            && let tl::enums::ChatFull::CommunityFull(cf) = full.full_chat
        {
            let linked_ids: HashSet<i64> = cf
                .linked_peers
                .iter()
                .filter_map(|lp| match lp {
                    tl::enums::CommunityPeer::Peer(p) => match &p.peer {
                        tl::enums::Peer::Channel(pc) => Some(pc.channel_id),
                        _ => None,
                    },
                })
                .collect();
            let mut out = Vec::new();
            for chat in full.chats {
                if let tl::enums::Chat::Channel(c) = chat
                    && !c.left
                    && linked_ids.contains(&c.id)
                    && Some(c.id.to_string()) != main_id
                {
                    out.push(SavedChannel {
                        id: c.id.to_string(),
                        hash: c.access_hash.unwrap_or(0).to_string(),
                        title: c.title,
                    });
                }
            }
            let summary: Vec<String> = out
                .iter()
                .map(|c| format!("'{}'({})", c.title, c.id))
                .collect();
            tracing::info!(
                "Kumo Community has {} linked subfolder channel(s): [{}]",
                out.len(),
                summary.join(", ")
            );
            return Ok(out);
        }

        // Fallback when Community is unavailable: only include creator private channels tagged with #kumo-folder
        let all = self.fetch_creator_channels(300).await?;
        let mut out = Vec::new();
        for ch in all {
            if Some(&ch.id) == main_id.as_ref() {
                continue;
            }
            if let (Ok(id), Ok(hash)) = (ch.id.parse::<i64>(), ch.hash.parse::<i64>())
                && let Ok(tl::enums::messages::ChatFull::Full(full)) = self
                    .client
                    .invoke(&tl::functions::channels::GetFullChannel {
                        channel: tl::enums::InputChannel::Channel(tl::types::InputChannel {
                            channel_id: id,
                            access_hash: hash,
                        }),
                    })
                    .await
            {
                let about = match full.full_chat {
                    tl::enums::ChatFull::ChannelFull(cf) => cf.about,
                    tl::enums::ChatFull::Full(cf) => cf.about,
                    _ => String::new(),
                };
                if about.contains(FOLDER_CHANNEL_MARK) {
                    out.push(ch);
                }
            }
        }
        Ok(out)
    }

    async fn channel_exists(&self, channel_ref: &ChatRef) -> anyhow::Result<bool> {
        let channel = self.input_channel_for(Some(channel_ref)).await?;
        match self
            .client
            .invoke(&tl::functions::channels::GetChannels { id: vec![channel] })
            .await
        {
            Ok(chats) => {
                let list = match chats {
                    tl::enums::messages::Chats::Chats(c) => c.chats,
                    tl::enums::messages::Chats::Slice(c) => c.chats,
                };
                Ok(list
                    .first()
                    .is_some_and(|c| matches!(c, tl::enums::Chat::Channel(cc) if !cc.left)))
            }
            Err(InvocationError::Rpc(e))
                if e.name.contains("CHANNEL_INVALID")
                    || e.name.contains("CHANNEL_PRIVATE")
                    || e.name.contains("CHANNEL_PUBLIC_GROUP_NA") =>
            {
                Ok(false)
            }
            Err(_) => Ok(true), // Network error: assume exists rather than deleting user folders
        }
    }

    async fn messages_exist(
        &self,
        channel_ref: Option<&ChatRef>,
        ids: &[i64],
    ) -> anyhow::Result<Vec<bool>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let msgs = self.fetch_messages_by_id(channel_ref, ids).await?;
        let mut present = HashSet::new();
        for m in msgs {
            if let tl::enums::Message::Message(mm) = m
                && mm.media.is_some()
            {
                present.insert(mm.id as i64);
            }
        }
        Ok(ids.iter().map(|id| present.contains(id)).collect())
    }

    async fn list_dialogs(&self) -> anyhow::Result<Vec<DialogSummary>> {
        let main_id = self
            .main_channel
            .read()
            .await
            .as_ref()
            .map(|c| c.id.clone());

        let mut list = vec![DialogSummary {
            key: "self".to_string(),
            title: "Saved Messages".to_string(),
            kind: "salvas".to_string(),
            chat_ref: ChatRef::self_chat(),
            creator: true,
            admin: true,
            private: true,
        }];

        let mut seen = HashSet::new();
        let mut offset_date = 0i32;
        let mut offset_id = 0i32;
        let mut offset_peer = tl::enums::InputPeer::Empty;

        for _ in 0..20 {
            let res = self
                .client
                .invoke(&tl::functions::messages::GetDialogs {
                    exclude_pinned: false,
                    folder_id: None,
                    offset_date,
                    offset_id,
                    offset_peer: offset_peer.clone(),
                    limit: 100,
                    hash: 0,
                })
                .await?;
            let (dialogs, messages, chats) = match res {
                tl::enums::messages::Dialogs::Dialogs(d) => (d.dialogs, d.messages, d.chats),
                tl::enums::messages::Dialogs::Slice(d) => (d.dialogs, d.messages, d.chats),
                tl::enums::messages::Dialogs::NotModified(_) => break,
            };
            if dialogs.is_empty() {
                break;
            }

            for chat in &chats {
                match chat {
                    tl::enums::Chat::Channel(c) => {
                        if c.left || Some(c.id.to_string()) == main_id {
                            continue;
                        }
                        let key = format!("c{}", c.id);
                        if seen.insert(key.clone()) {
                            list.push(DialogSummary {
                                key,
                                title: if c.title.is_empty() {
                                    "Untitled".to_string()
                                } else {
                                    c.title.clone()
                                },
                                kind: if c.megagroup { "grupo" } else { "canal" }.to_string(),
                                chat_ref: ChatRef::channel(
                                    c.id.to_string(),
                                    c.access_hash.unwrap_or(0).to_string(),
                                ),
                                creator: c.creator,
                                admin: c.admin_rights.is_some(),
                                private: c.username.as_deref().unwrap_or("").is_empty(),
                            });
                        }
                    }
                    tl::enums::Chat::Chat(c) => {
                        if c.deactivated || c.left || c.migrated_to.is_some() {
                            continue;
                        }
                        let key = format!("g{}", c.id);
                        if seen.insert(key.clone()) {
                            list.push(DialogSummary {
                                key,
                                title: if c.title.is_empty() {
                                    "Untitled".to_string()
                                } else {
                                    c.title.clone()
                                },
                                kind: "grupo".to_string(),
                                chat_ref: ChatRef::chat(c.id.to_string()),
                                creator: c.creator,
                                admin: c.admin_rights.is_some(),
                                private: true,
                            });
                        }
                    }
                    _ => {}
                }
            }

            if dialogs.len() < 100 {
                break;
            }
            if let Some(last_d) = dialogs.iter().rev().find_map(|d| match d {
                tl::enums::Dialog::Dialog(dd) => Some(dd),
                _ => None,
            }) {
                let next_id = last_d.top_message;
                let next_date = messages
                    .iter()
                    .find_map(|m| match m {
                        tl::enums::Message::Message(mm) if mm.id == next_id => Some(mm.date),
                        tl::enums::Message::Service(ms) if ms.id == next_id => Some(ms.date),
                        _ => None,
                    })
                    .unwrap_or(0);
                if next_id == 0
                    || next_date == 0
                    || (next_date == offset_date && next_id == offset_id)
                {
                    break;
                }
                offset_id = next_id;
                offset_date = next_date;
                offset_peer = peer_to_input_peer(&last_d.peer, &chats);
            } else {
                break;
            }
        }
        Ok(list)
    }

    async fn scan_channel_media(
        &self,
        channel_ref: &ChatRef,
        min_id: i64,
    ) -> anyhow::Result<Vec<ScannedMedia>> {
        let peer = self.input_peer_for(Some(channel_ref)).await?;
        let mut results = Vec::new();
        let mut offset_id = 0i32;

        loop {
            let res = self
                .client
                .invoke(&tl::functions::messages::GetHistory {
                    peer: peer.clone(),
                    offset_id,
                    offset_date: 0,
                    add_offset: 0,
                    limit: 100,
                    max_id: 0,
                    min_id: min_id as i32,
                    hash: 0,
                })
                .await?;
            let msgs = unpack_tl_messages(res);
            if msgs.is_empty() {
                break;
            }
            let mut min_seen = i32::MAX;
            for m in &msgs {
                if let tl::enums::Message::Message(mm) = m {
                    min_seen = min_seen.min(mm.id);
                    if (mm.id as i64) <= min_id {
                        continue;
                    }
                    if let Some(info) = extract_media_info(mm, true) {
                        results.push(info);
                    }
                }
            }
            if msgs.len() < 100 || min_seen <= min_id as i32 || min_seen == i32::MAX {
                break;
            }
            offset_id = min_seen;
        }
        Ok(results)
    }

    async fn scan_chat_media(
        &self,
        chat_ref: &ChatRef,
        min_id: i64,
    ) -> anyhow::Result<Vec<ScannedMedia>> {
        let peer = self.input_peer_for(Some(chat_ref)).await?;
        let filters = [
            tl::enums::MessagesFilter::InputMessagesFilterPhotoVideo,
            tl::enums::MessagesFilter::InputMessagesFilterDocument,
            tl::enums::MessagesFilter::InputMessagesFilterMusic,
        ];
        let mut seen = HashSet::new();
        let mut results = Vec::new();

        for filter in filters {
            let mut offset_id = 0i32;
            loop {
                let res = self
                    .client
                    .invoke(&tl::functions::messages::Search {
                        peer: peer.clone(),
                        q: String::new(),
                        from_id: None,
                        saved_peer_id: None,
                        saved_reaction: None,
                        top_msg_id: None,
                        filter: filter.clone(),
                        min_date: 0,
                        max_date: 0,
                        offset_id,
                        add_offset: 0,
                        limit: 100,
                        max_id: 0,
                        min_id: min_id as i32,
                        hash: 0,
                    })
                    .await?;
                let msgs = unpack_tl_messages(res);
                if msgs.is_empty() {
                    break;
                }
                let mut min_seen = i32::MAX;
                for m in &msgs {
                    if let tl::enums::Message::Message(mm) = m {
                        min_seen = min_seen.min(mm.id);
                        if (mm.id as i64) <= min_id || !seen.insert(mm.id) {
                            continue;
                        }
                        if let Some(info) = extract_media_info(mm, false) {
                            results.push(info);
                        }
                    }
                }
                if msgs.len() < 100 || min_seen <= min_id as i32 || min_seen == i32::MAX {
                    break;
                }
                offset_id = min_seen;
            }
        }
        Ok(results)
    }

    fn has_master_key(&self) -> bool {
        self.master_key
            .try_read()
            .map(|g| g.is_some())
            .unwrap_or(false)
    }
}

// ---------- Helpers ----------

fn random_i64() -> i64 {
    let mut bytes = [0u8; 8];
    rand::rng().fill_bytes(&mut bytes);
    let v = i64::from_le_bytes(bytes);
    if v == 0 { 1 } else { v.abs() }
}

async fn upload_chunk_with_retry(
    client: &Client,
    file_id: i64,
    part_idx: i32,
    total_parts: i32,
    is_big: bool,
    bytes: Vec<u8>,
) -> anyhow::Result<usize> {
    let len = bytes.len();
    for attempt in 0..9u32 {
        let res = if is_big {
            client
                .invoke(&tl::functions::upload::SaveBigFilePart {
                    file_id,
                    file_part: part_idx,
                    file_total_parts: total_parts,
                    bytes: bytes.clone(),
                })
                .await
        } else {
            client
                .invoke(&tl::functions::upload::SaveFilePart {
                    file_id,
                    file_part: part_idx,
                    bytes: bytes.clone(),
                })
                .await
        };

        match res {
            Ok(true) => return Ok(len),
            Ok(false) => {
                if attempt < 8 {
                    tokio::time::sleep(Duration::from_secs(attempt as u64 + 1)).await;
                    continue;
                }
                return Err(anyhow!("Telegram rejected uploaded chunk {part_idx}"));
            }
            Err(InvocationError::Rpc(e)) if e.code == 420 => {
                let secs = e.value.unwrap_or(2).min(60) as u64;
                warn!("FLOOD_WAIT {secs}s while uploading chunk {part_idx}");
                tokio::time::sleep(Duration::from_secs(secs)).await;
            }
            Err(e) if attempt < 8 => {
                debug!("Upload chunk {part_idx} retry {}: {e}", attempt + 1);
                tokio::time::sleep(Duration::from_secs(attempt as u64 + 1)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(anyhow!("Upload chunk {part_idx} failed after retries"))
}

fn is_login_token_update(upd: &UpdatesLike) -> bool {
    match upd {
        UpdatesLike::Updates(tl::enums::Updates::UpdateShort(u)) => {
            matches!(u.update, tl::enums::Update::LoginToken)
        }
        UpdatesLike::Updates(tl::enums::Updates::Updates(u)) => u
            .updates
            .iter()
            .any(|x| matches!(x, tl::enums::Update::LoginToken)),
        UpdatesLike::Updates(tl::enums::Updates::Combined(u)) => u
            .updates
            .iter()
            .any(|x| matches!(x, tl::enums::Update::LoginToken)),
        _ => false,
    }
}

fn message_channel_id(m: &tl::enums::Message) -> Option<i64> {
    let peer = match m {
        tl::enums::Message::Message(mm) => &mm.peer_id,
        tl::enums::Message::Service(ms) => &ms.peer_id,
        tl::enums::Message::Empty(_) => return None,
    };
    match peer {
        tl::enums::Peer::Channel(pc) => Some(pc.channel_id),
        _ => None,
    }
}

fn update_channel_id(u: &tl::enums::Update) -> Option<i64> {
    match u {
        tl::enums::Update::NewChannelMessage(m) => message_channel_id(&m.message),
        tl::enums::Update::EditChannelMessage(m) => message_channel_id(&m.message),
        tl::enums::Update::DeleteChannelMessages(m) => Some(m.channel_id),
        tl::enums::Update::PinnedChannelMessages(m) => Some(m.channel_id),
        tl::enums::Update::Channel(m) => Some(m.channel_id),
        _ => None,
    }
}

fn is_watched_channel_activity<F>(upd: &UpdatesLike, is_watched: &F) -> bool
where
    F: Fn(i64) -> bool,
{
    let check = |u: &tl::enums::Update| update_channel_id(u).is_some_and(is_watched);
    match upd {
        UpdatesLike::Updates(tl::enums::Updates::UpdateShort(u)) => check(&u.update),
        UpdatesLike::Updates(tl::enums::Updates::Updates(u)) => u.updates.iter().any(check),
        UpdatesLike::Updates(tl::enums::Updates::Combined(u)) => u.updates.iter().any(check),
        _ => false,
    }
}

fn extract_channel_from_updates(updates: &tl::enums::Updates) -> Option<SavedChannel> {
    let chats = match updates {
        tl::enums::Updates::Updates(u) => &u.chats,
        tl::enums::Updates::Combined(u) => &u.chats,
        _ => return None,
    };
    chats.iter().find_map(|c| match c {
        tl::enums::Chat::Channel(ch) => Some(SavedChannel {
            id: ch.id.to_string(),
            hash: ch.access_hash.unwrap_or(0).to_string(),
            title: ch.title.clone(),
        }),
        _ => None,
    })
}

fn extract_community_from_updates(updates: &tl::enums::Updates) -> Option<SavedChannel> {
    let chats = match updates {
        tl::enums::Updates::Updates(u) => &u.chats,
        tl::enums::Updates::Combined(u) => &u.chats,
        _ => return None,
    };
    chats.iter().find_map(|c| match c {
        tl::enums::Chat::Community(cm) => Some(SavedChannel {
            id: cm.id.to_string(),
            hash: cm.access_hash.unwrap_or(0).to_string(),
            title: cm.title.clone(),
        }),
        _ => None,
    })
}

fn extract_sent_message_id(updates: &tl::enums::Updates) -> Option<i64> {
    match updates {
        tl::enums::Updates::UpdateShortSentMessage(m) => Some(m.id as i64),
        tl::enums::Updates::Updates(u) => u.updates.iter().find_map(|upd| match upd {
            tl::enums::Update::MessageId(m) => Some(m.id as i64),
            tl::enums::Update::NewMessage(m) => message_id_of(&m.message),
            tl::enums::Update::NewChannelMessage(m) => message_id_of(&m.message),
            _ => None,
        }),
        tl::enums::Updates::Combined(u) => u.updates.iter().find_map(|upd| match upd {
            tl::enums::Update::MessageId(m) => Some(m.id as i64),
            tl::enums::Update::NewMessage(m) => message_id_of(&m.message),
            tl::enums::Update::NewChannelMessage(m) => message_id_of(&m.message),
            _ => None,
        }),
        _ => None,
    }
}

fn extract_forwarded_ids(updates: &tl::enums::Updates, random_ids: &[i64]) -> Vec<Option<i64>> {
    let list = match updates {
        tl::enums::Updates::Updates(u) => &u.updates,
        tl::enums::Updates::Combined(u) => &u.updates,
        _ => return vec![None; random_ids.len()],
    };
    // Updates may contain unrelated messages or omit failed forwards. Only random_id
    // establishes which source part a new Telegram message belongs to.
    let by_rnd: HashMap<_, _> = list
        .iter()
        .filter_map(|upd| match upd {
            tl::enums::Update::MessageId(m) => Some((m.random_id, i64::from(m.id))),
            _ => None,
        })
        .collect();
    random_ids
        .iter()
        .map(|rnd| by_rnd.get(rnd).copied())
        .collect()
}

fn message_id_of(m: &tl::enums::Message) -> Option<i64> {
    match m {
        tl::enums::Message::Message(mm) => Some(mm.id as i64),
        tl::enums::Message::Service(mm) => Some(mm.id as i64),
        tl::enums::Message::Empty(_) => None,
    }
}

fn unpack_tl_messages(res: tl::enums::messages::Messages) -> Vec<tl::enums::Message> {
    match res {
        tl::enums::messages::Messages::Messages(m) => m.messages,
        tl::enums::messages::Messages::Slice(m) => m.messages,
        tl::enums::messages::Messages::ChannelMessages(m) => m.messages,
        tl::enums::messages::Messages::NotModified(_) => Vec::new(),
    }
}

fn peer_to_input_peer(peer: &tl::enums::Peer, chats: &[tl::enums::Chat]) -> tl::enums::InputPeer {
    match peer {
        tl::enums::Peer::Channel(pc) => {
            let hash = chats
                .iter()
                .find_map(|c| match c {
                    tl::enums::Chat::Channel(ch) if ch.id == pc.channel_id => ch.access_hash,
                    _ => None,
                })
                .unwrap_or(0);
            tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
                channel_id: pc.channel_id,
                access_hash: hash,
            })
        }
        tl::enums::Peer::Chat(pc) => tl::enums::InputPeer::Chat(tl::types::InputPeerChat {
            chat_id: pc.chat_id,
        }),
        tl::enums::Peer::User(pu) => tl::enums::InputPeer::User(tl::types::InputPeerUser {
            user_id: pu.user_id,
            access_hash: 0,
        }),
    }
}

fn find_best_index_message(msgs: &[tl::enums::Message]) -> Option<(i64, u64)> {
    let mut best: Option<(i64, u64)> = None;
    for m in msgs {
        let tl::enums::Message::Message(mm) = m else {
            continue;
        };
        let Some(tl::enums::MessageMedia::Document(md)) = &mm.media else {
            continue;
        };
        let Some(tl::enums::Document::Document(doc)) = &md.document else {
            continue;
        };
        let is_index = doc.attributes.iter().any(|a| match a {
            tl::enums::DocumentAttribute::Filename(f) => {
                f.file_name == INDEX_FILE_NAME || f.file_name == ALT_INDEX_FILE_NAME
            }
            _ => false,
        });
        if !is_index {
            continue;
        }
        let id = mm.id as i64;
        if best.is_none_or(|(bid, _)| id > bid) {
            best = Some((id, doc.size.max(0) as u64));
        }
    }
    best
}

fn extract_file_location(
    msg: &tl::types::Message,
    thumb_override: Option<&str>,
) -> Option<(i32, tl::enums::InputFileLocation)> {
    match msg.media.as_ref()? {
        tl::enums::MessageMedia::Document(md) => {
            let tl::enums::Document::Document(doc) = md.document.as_ref()? else {
                return None;
            };
            Some((
                doc.dc_id,
                tl::enums::InputFileLocation::InputDocumentFileLocation(
                    tl::types::InputDocumentFileLocation {
                        id: doc.id,
                        access_hash: doc.access_hash,
                        file_reference: doc.file_reference.clone(),
                        thumb_size: String::new(),
                    },
                ),
            ))
        }
        tl::enums::MessageMedia::Photo(mp) => {
            let tl::enums::Photo::Photo(ph) = mp.photo.as_ref()? else {
                return None;
            };
            let thumb = thumb_override
                .map(|s| s.to_string())
                .unwrap_or_else(|| largest_photo_size(ph).0);
            Some((
                ph.dc_id,
                tl::enums::InputFileLocation::InputPhotoFileLocation(
                    tl::types::InputPhotoFileLocation {
                        id: ph.id,
                        access_hash: ph.access_hash,
                        file_reference: ph.file_reference.clone(),
                        thumb_size: thumb,
                    },
                ),
            ))
        }
        _ => None,
    }
}

fn largest_photo_size(ph: &tl::types::Photo) -> (String, u64) {
    let mut best = ("x".to_string(), 0u64);
    for sz in &ph.sizes {
        match sz {
            tl::enums::PhotoSize::Size(s) => {
                let len = s.size.max(0) as u64;
                if !s.r#type.is_empty() && len >= best.1 {
                    best = (s.r#type.clone(), len);
                }
            }
            tl::enums::PhotoSize::Progressive(s) => {
                let len = s.sizes.iter().copied().max().unwrap_or(0).max(0) as u64;
                if !s.r#type.is_empty() && len >= best.1 {
                    best = (s.r#type.clone(), len);
                }
            }
            _ => {}
        }
    }
    best
}

fn format_msg_date(date_sec: i64) -> String {
    DateTime::<Utc>::from_timestamp(date_sec, 0)
        .map(|d| d.format("%Y-%m-%d_%H%M%S").to_string())
        .unwrap_or_else(|| "1970-01-01_000000".to_string())
}

fn ext_for_mime(mime: &str) -> &'static str {
    match mime {
        "video/mp4" => ".mp4",
        "video/quicktime" => ".mov",
        "video/x-matroska" => ".mkv",
        "video/webm" => ".webm",
        "audio/mpeg" => ".mp3",
        "audio/ogg" => ".ogg",
        "audio/mp4" => ".m4a",
        "audio/x-flac" | "audio/flac" => ".flac",
        "image/jpeg" => ".jpg",
        "image/png" => ".png",
        "image/webp" => ".webp",
        "application/pdf" => ".pdf",
        "application/zip" => ".zip",
        "application/vnd.android.package-archive" => ".apk",
        _ => "",
    }
}

fn extract_media_info(msg: &tl::types::Message, include_shorts: bool) -> Option<ScannedMedia> {
    let media = msg.media.as_ref()?;
    match media {
        tl::enums::MessageMedia::Photo(mp) => {
            let tl::enums::Photo::Photo(ph) = mp.photo.as_ref()? else {
                return None;
            };
            let (thumb, size) = largest_photo_size(ph);
            if size == 0 {
                return None;
            }
            Some(ScannedMedia {
                msg_id: msg.id as i64,
                date_sec: msg.date as i64,
                caption: msg.message.clone(),
                name: format!("foto_{}_{}.jpg", format_msg_date(msg.date as i64), msg.id),
                size,
                mime: "image/jpeg".to_string(),
                thumb: Some(thumb),
            })
        }
        tl::enums::MessageMedia::Document(md) => {
            let tl::enums::Document::Document(doc) = md.document.as_ref()? else {
                return None;
            };
            let mut filename: Option<String> = None;
            let mut is_animated = false;
            let mut is_video = false;
            let mut audio_meta: Option<(Option<String>, Option<String>)> = None;

            for attr in &doc.attributes {
                match attr {
                    tl::enums::DocumentAttribute::Sticker(_) => return None,
                    tl::enums::DocumentAttribute::Animated => {
                        if !include_shorts {
                            return None;
                        }
                        is_animated = true;
                    }
                    tl::enums::DocumentAttribute::Audio(a) => {
                        if !include_shorts && a.voice {
                            return None;
                        }
                        audio_meta = Some((a.performer.clone(), a.title.clone()));
                    }
                    tl::enums::DocumentAttribute::Video(v) => {
                        if !include_shorts && v.round_message {
                            return None;
                        }
                        is_video = true;
                    }
                    tl::enums::DocumentAttribute::Filename(f) => {
                        filename = Some(f.file_name.clone());
                    }
                    _ => {}
                }
            }

            let mime = doc
                .mime_type
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_lowercase();

            let name = if let Some(n) = filename {
                n
            } else if let Some((perf, title)) = &audio_meta
                && (perf.is_some() || title.is_some())
            {
                let joined = [perf.as_deref(), title.as_deref()]
                    .into_iter()
                    .flatten()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" - ");
                let ext = ext_for_mime(&mime);
                format!("{joined}{}", if ext.is_empty() { ".mp3" } else { ext })
            } else {
                let kind = if is_video {
                    "video"
                } else if is_animated {
                    "gif"
                } else if audio_meta.is_some() {
                    "audio"
                } else {
                    "file"
                };
                format!(
                    "{kind}_{}_{}{}",
                    format_msg_date(msg.date as i64),
                    msg.id,
                    ext_for_mime(&mime)
                )
            };

            Some(ScannedMedia {
                msg_id: msg.id as i64,
                date_sec: msg.date as i64,
                caption: msg.message.clone(),
                name,
                size: doc.size.max(0) as u64,
                mime,
                thumb: None,
            })
        }
        _ => None,
    }
}

// ---------- In-memory mock StorageBackend for unit & VFS integration tests ----------

#[derive(Default)]
pub struct InMemoryStorage {
    inner: Mutex<InMemoryState>,
    master_key: RwLock<Option<MasterKey>>,
}

#[derive(Default)]
struct InMemoryState {
    next_msg_id: i64,
    next_chan_id: i64,
    messages: HashMap<String, Vec<u8>>,
    index_backups: Vec<(i64, IndexDocument)>,
    channels: HashMap<String, String>,
    pub read_count: usize,
    pub upload_count: usize,
}

impl InMemoryStorage {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn set_master_key(&self, key: Option<MasterKey>) {
        *self.master_key.write().await = key;
    }

    pub async fn read_count(&self) -> usize {
        self.inner.lock().await.read_count
    }

    pub async fn upload_count(&self) -> usize {
        self.inner.lock().await.upload_count
    }

    pub async fn message_count(&self) -> usize {
        self.inner.lock().await.messages.len()
    }

    fn msg_key(channel_ref: Option<&ChatRef>, msg_id: i64) -> String {
        match channel_ref {
            Some(c) => format!("{}:{msg_id}", c.ref_key()),
            None => format!("tdc:{msg_id}"),
        }
    }
}

#[async_trait]
impl StorageBackend for InMemoryStorage {
    async fn read_part_chunk(
        &self,
        part: &FilePart,
        aligned_offset: u64,
    ) -> anyhow::Result<Vec<u8>> {
        let mut st = self.inner.lock().await;
        st.read_count += 1;
        let key = Self::msg_key(part.chat.as_ref(), part.msg_id);
        let data = st
            .messages
            .get(&key)
            .ok_or_else(|| anyhow!("ENOENT: missing mock message {key}"))?;
        let start = (aligned_offset as usize).min(data.len());
        let end = (start + READ_CHUNK_SIZE).min(data.len());
        let mut chunk = data[start..end].to_vec();
        drop(st);

        if let Some(ref iv_b64) = part.cx {
            let mk = self
                .master_key
                .read()
                .await
                .clone()
                .ok_or_else(|| anyhow!("EACCES: missing master key"))?;
            apply_ctr_in_place(&mk, iv_b64, aligned_offset, &mut chunk)?;
        }
        Ok(chunk)
    }

    async fn read_range(
        &self,
        parts: &[FilePart],
        offset: u64,
        len: usize,
    ) -> anyhow::Result<Vec<u8>> {
        if len == 0 || parts.is_empty() {
            return Ok(Vec::new());
        }
        let end_excl = offset.saturating_add(len as u64);
        let mut out = Vec::with_capacity(len);
        let mut part_start = 0u64;
        for part in parts {
            let part_end = part_start + part.size;
            if part_end > offset && part_start < end_excl {
                let rel_start = offset.saturating_sub(part_start);
                let rel_end = end_excl.min(part_end) - part_start;
                let first_chunk = (rel_start / READ_CHUNK_SIZE as u64) * READ_CHUNK_SIZE as u64;
                let mut o = first_chunk;
                while o < rel_end {
                    let chunk = self.read_part_chunk(part, o).await?;
                    let s = rel_start.saturating_sub(o) as usize;
                    let e = ((rel_end - o) as usize).min(chunk.len());
                    if s < e {
                        out.extend_from_slice(&chunk[s..e]);
                    }
                    if chunk.len() < READ_CHUNK_SIZE {
                        break;
                    }
                    o += READ_CHUNK_SIZE as u64;
                }
            }
            part_start = part_end;
        }
        Ok(out)
    }

    async fn upload_bytes(
        &self,
        _virtual_path: &str,
        data: &[u8],
        channel_ref: Option<&ChatRef>,
        encrypt: bool,
    ) -> anyhow::Result<Vec<FilePart>> {
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let mk = if encrypt {
            Some(
                self.master_key
                    .read()
                    .await
                    .clone()
                    .ok_or_else(|| anyhow!("master key not unlocked"))?,
            )
        } else {
            None
        };

        let mut st = self.inner.lock().await;
        st.upload_count += 1;
        let mut parts = Vec::new();
        for slice in data.chunks(PART_SIZE as usize) {
            st.next_msg_id += 1;
            let msg_id = st.next_msg_id;
            let (stored, cx) = if let Some(ref k) = mk {
                let mut c = CtrStreamCipher::new(k);
                let iv = c.iv_base64();
                (c.encrypt_chunk(slice), Some(iv))
            } else {
                (slice.to_vec(), None)
            };
            st.messages
                .insert(Self::msg_key(channel_ref, msg_id), stored);
            parts.push(FilePart {
                msg_id,
                size: slice.len() as u64,
                chat: channel_ref.cloned(),
                dono: channel_ref.map(|_| true),
                cx,
                thumb: None,
            });
        }
        Ok(parts)
    }

    async fn upload_file_with_progress(
        &self,
        virtual_path: &str,
        local_path: &std::path::Path,
        channel_ref: Option<&ChatRef>,
        encrypt: bool,
        on_progress: Option<ProgressCallback>,
    ) -> anyhow::Result<Vec<FilePart>> {
        let data = tokio::fs::read(local_path).await?;
        let total = data.len() as u64;
        let parts = self
            .upload_bytes(virtual_path, &data, channel_ref, encrypt)
            .await?;
        if let Some(cb) = on_progress {
            cb(total, total);
        }
        Ok(parts)
    }

    async fn delete_messages(
        &self,
        ids: &[i64],
        channel_ref: Option<&ChatRef>,
    ) -> anyhow::Result<()> {
        let mut st = self.inner.lock().await;
        for &id in ids {
            st.messages.remove(&Self::msg_key(channel_ref, id));
        }
        Ok(())
    }

    async fn backup_index(&self, doc: &IndexDocument) -> anyhow::Result<i64> {
        let mut st = self.inner.lock().await;
        st.next_msg_id += 1;
        let id = st.next_msg_id;
        st.index_backups.push((id, doc.clone()));
        Ok(id)
    }

    async fn find_latest_index(
        &self,
        known_msg_id: Option<i64>,
    ) -> anyhow::Result<Option<RemoteIndexResult>> {
        let st = self.inner.lock().await;
        let Some((id, doc)) = st.index_backups.last() else {
            return Ok(None);
        };
        if let Some(k) = known_msg_id
            && *id <= k
        {
            return Ok(Some(RemoteIndexResult {
                msg_id: *id,
                unchanged: true,
                document: None,
            }));
        }
        Ok(Some(RemoteIndexResult {
            msg_id: *id,
            unchanged: false,
            document: Some(doc.clone()),
        }))
    }

    async fn create_folder_channel(&self, title: &str) -> anyhow::Result<ChatRef> {
        let mut st = self.inner.lock().await;
        st.next_chan_id += 1;
        let id = st.next_chan_id.to_string();
        st.channels.insert(id.clone(), title.to_string());
        Ok(ChatRef::channel(id, "1"))
    }

    async fn rename_channel(&self, channel_ref: &ChatRef, title: &str) -> anyhow::Result<()> {
        if let Some(id) = &channel_ref.id {
            self.inner
                .lock()
                .await
                .channels
                .insert(id.clone(), title.to_string());
        }
        Ok(())
    }

    async fn forward_messages(
        &self,
        from_ref: Option<&ChatRef>,
        ids: &[i64],
        to_ref: &ChatRef,
    ) -> anyhow::Result<Vec<Option<i64>>> {
        let mut st = self.inner.lock().await;
        let mut out = Vec::new();
        for &id in ids {
            let src_key = Self::msg_key(from_ref, id);
            if let Some(data) = st.messages.get(&src_key).cloned() {
                st.next_msg_id += 1;
                let new_id = st.next_msg_id;
                st.messages
                    .insert(Self::msg_key(Some(to_ref), new_id), data);
                out.push(Some(new_id));
            } else {
                out.push(None);
            }
        }
        Ok(out)
    }

    async fn list_my_private_channels(&self) -> anyhow::Result<Vec<SavedChannel>> {
        let st = self.inner.lock().await;
        Ok(st
            .channels
            .iter()
            .map(|(id, title)| SavedChannel {
                id: id.clone(),
                hash: "1".to_string(),
                title: title.clone(),
            })
            .collect())
    }

    async fn channel_exists(&self, channel_ref: &ChatRef) -> anyhow::Result<bool> {
        let st = self.inner.lock().await;
        Ok(channel_ref
            .id
            .as_ref()
            .is_some_and(|id| st.channels.contains_key(id)))
    }

    async fn messages_exist(
        &self,
        channel_ref: Option<&ChatRef>,
        ids: &[i64],
    ) -> anyhow::Result<Vec<bool>> {
        let st = self.inner.lock().await;
        Ok(ids
            .iter()
            .map(|&id| st.messages.contains_key(&Self::msg_key(channel_ref, id)))
            .collect())
    }

    async fn list_dialogs(&self) -> anyhow::Result<Vec<DialogSummary>> {
        Ok(vec![DialogSummary {
            key: "self".to_string(),
            title: "Saved Messages".to_string(),
            kind: "salvas".to_string(),
            chat_ref: ChatRef::self_chat(),
            creator: true,
            admin: true,
            private: true,
        }])
    }

    async fn scan_channel_media(
        &self,
        _channel_ref: &ChatRef,
        _min_id: i64,
    ) -> anyhow::Result<Vec<ScannedMedia>> {
        Ok(Vec::new())
    }

    async fn scan_chat_media(
        &self,
        _chat_ref: &ChatRef,
        _min_id: i64,
    ) -> anyhow::Result<Vec<ScannedMedia>> {
        Ok(Vec::new())
    }

    fn has_master_key(&self) -> bool {
        self.master_key
            .try_read()
            .map(|g| g.is_some())
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[tokio::test]
    async fn mock_storage_encrypted_upload_and_arbitrary_range_read() {
        let storage = InMemoryStorage::new();
        let key = MasterKey::generate();
        storage.set_master_key(Some(key)).await;

        let payload: Vec<u8> = (0..1_200_000).map(|i| ((i * 31 + 7) % 256) as u8).collect();
        let expected_sha = Sha256::digest(&payload);

        let parts = storage
            .upload_bytes("/Docs/big.bin", &payload, None, true)
            .await
            .unwrap();
        assert_eq!(parts.len(), 1);
        assert!(parts[0].cx.is_some());

        // Read full file back
        let got_all = storage.read_range(&parts, 0, payload.len()).await.unwrap();
        assert_eq!(Sha256::digest(&got_all), expected_sha);

        // Read unaligned range spanning multiple 512 KiB chunks
        let off = 512 * 1024 - 13;
        let len = 512 * 1024 + 97;
        let got_slice = storage.read_range(&parts, off as u64, len).await.unwrap();
        assert_eq!(got_slice, payload[off..off + len]);
    }
}
