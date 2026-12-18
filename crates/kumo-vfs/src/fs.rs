use crate::cache::ChunkCache;
use crate::junk::{JunkStore, is_junk_id, is_macos_junk_name};
use crate::staging::{StagedMeta, WriteStaging};
use async_trait::async_trait;
use kumo_core::index::{
    ChatRef, FilePart, IndexNode, IndexStore, base_of, key_of, norm, parent_of, tag_parte,
};
use kumo_core::sync::{
    FolderMoveEffect, before_folder_delete, folder_channel_for, on_folder_move, root_folder_of,
};
use kumo_tg::keychain::WriteMode;
use kumo_tg::storage::{READ_CHUNK_SIZE, StorageBackend};
use nfsserve::nfs::{
    fattr3, fileid3, filename3, fsinfo3, ftype3, nfspath3, nfsstat3, nfstime3, post_op_attr,
    sattr3, set_mtime, set_size3, specdata3,
};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, Notify, RwLock};
use tracing::{debug, error, info, warn};

pub const ROOT_FILE_ID: fileid3 = 1;
const VOLUME_ICON_FILE_ID: fileid3 = (1u64 << 61) | 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveTransfer {
    pub id: String,
    pub kind: String, // "upload" | "download"
    pub path: String,
    pub done_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct VfsConfig {
    pub staging_dir: PathBuf,
    pub read_cache_dir: Option<PathBuf>,
    pub read_cache_ram_mb: u64,
    pub write_mode: WriteMode,
    pub encrypt_uploads: bool,
    pub flush_debounce: Duration,
    pub volume_icon_icns: Option<Arc<Vec<u8>>>,
}

impl Default for VfsConfig {
    fn default() -> Self {
        let tmp = std::env::temp_dir().join("kumo-vfs");
        Self {
            staging_dir: tmp.join("staging"),
            read_cache_dir: None,
            read_cache_ram_mb: 256,
            write_mode: WriteMode::Direct,
            encrypt_uploads: false,
            flush_debounce: Duration::from_millis(1200),
            volume_icon_icns: None,
        }
    }
}

struct InodeTable {
    next_id: fileid3,
    key_to_id: HashMap<String, fileid3>,
    id_to_key: HashMap<fileid3, String>,
}

impl InodeTable {
    fn new() -> Self {
        let mut t = Self {
            next_id: ROOT_FILE_ID + 1,
            key_to_id: HashMap::new(),
            id_to_key: HashMap::new(),
        };
        t.key_to_id.insert("/".to_string(), ROOT_FILE_ID);
        t.id_to_key.insert(ROOT_FILE_ID, "/".to_string());
        t
    }

    fn id_for_key(&mut self, key: &str) -> fileid3 {
        if let Some(&id) = self.key_to_id.get(key) {
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.key_to_id.insert(key.to_string(), id);
        self.id_to_key.insert(id, key.to_string());
        id
    }

    fn key_for_id(&self, id: fileid3) -> Option<String> {
        self.id_to_key.get(&id).cloned()
    }

    fn rename_prefix(&mut self, old_key: &str, new_key: &str) {
        let old_prefix = format!("{old_key}/");
        let affected: Vec<(String, fileid3)> = self
            .key_to_id
            .iter()
            .filter(|(k, _)| k.as_str() == old_key || k.starts_with(&old_prefix))
            .map(|(k, &id)| (k.clone(), id))
            .collect();

        for (k, _) in &affected {
            self.key_to_id.remove(k);
        }
        for (k, id) in affected {
            let suffix = &k[old_key.len()..];
            let updated = format!("{new_key}{suffix}");
            self.key_to_id.insert(updated.clone(), id);
            self.id_to_key.insert(id, updated);
        }
    }

    fn remove_prefix(&mut self, key: &str) -> Vec<fileid3> {
        let prefix = format!("{key}/");
        let victims: Vec<(String, fileid3)> = self
            .key_to_id
            .iter()
            .filter(|(k, _)| k.as_str() == key || k.starts_with(&prefix))
            .map(|(k, &id)| (k.clone(), id))
            .collect();
        let mut ids = Vec::with_capacity(victims.len());
        for (k, id) in victims {
            self.key_to_id.remove(&k);
            self.id_to_key.remove(&id);
            ids.push(id);
        }
        ids
    }
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn ms_to_nfstime(ms: i64) -> nfstime3 {
    let clamped = ms.max(0) as u64;
    nfstime3 {
        seconds: (clamped / 1000) as u32,
        nseconds: ((clamped % 1000) * 1_000_000) as u32,
    }
}

fn nfstime_to_ms(t: nfstime3) -> i64 {
    (t.seconds as i64) * 1000 + (t.nseconds as i64) / 1_000_000
}

pub(crate) fn uid_gid() -> (u32, u32) {
    // SAFETY: these POSIX functions have no preconditions or pointer arguments.
    unsafe { (libc::geteuid(), libc::getegid()) }
}

/// Virtual filesystem backing NFSv3 for macOS Finder.
pub struct KumoFs {
    index: Arc<RwLock<IndexStore>>,
    storage: Arc<dyn StorageBackend>,
    inodes: Mutex<InodeTable>,
    junk: Mutex<JunkStore>,
    cache: Arc<ChunkCache>,
    staging: Arc<WriteStaging>,
    encrypt_uploads: AtomicBool,
    write_mode: WriteMode,
    flush_debounce: Duration,
    transfers: Arc<Mutex<HashMap<String, ActiveTransfer>>>,
    pending_folder_channels: Mutex<HashSet<String>>,
    index_dirty: AtomicBool,
    staging_notify: Arc<Notify>,
    index_dirty_notify: Arc<Notify>,
    relocate_notify: Arc<Notify>,
    volume_icon_icns: Option<Arc<Vec<u8>>>,
}

impl KumoFs {
    pub fn new(
        index: Arc<RwLock<IndexStore>>,
        storage: Arc<dyn StorageBackend>,
        config: VfsConfig,
    ) -> Arc<Self> {
        let cache = Arc::new(ChunkCache::new(
            config.read_cache_ram_mb,
            config.read_cache_dir.clone(),
        ));
        let staging = Arc::new(WriteStaging::new(config.staging_dir.clone()));

        Arc::new(Self {
            index,
            storage,
            inodes: Mutex::new(InodeTable::new()),
            junk: Mutex::new(JunkStore::new()),
            cache,
            staging,
            encrypt_uploads: AtomicBool::new(config.encrypt_uploads),
            write_mode: config.write_mode,
            flush_debounce: config.flush_debounce,
            transfers: Arc::new(Mutex::new(HashMap::new())),
            pending_folder_channels: Mutex::new(HashSet::new()),
            index_dirty: AtomicBool::new(false),
            staging_notify: Arc::new(Notify::new()),
            index_dirty_notify: Arc::new(Notify::new()),
            relocate_notify: Arc::new(Notify::new()),
            volume_icon_icns: config.volume_icon_icns,
        })
    }

    pub fn index(&self) -> &Arc<RwLock<IndexStore>> {
        &self.index
    }

    pub fn storage(&self) -> &Arc<dyn StorageBackend> {
        &self.storage
    }

    pub fn set_encrypt_uploads(&self, enabled: bool) {
        self.encrypt_uploads.store(enabled, Ordering::Relaxed);
    }

    pub fn encrypt_uploads(&self) -> bool {
        self.encrypt_uploads.load(Ordering::Relaxed)
    }

    fn require_upload_key(&self) -> Result<(), nfsstat3> {
        if self.encrypt_uploads() && !self.storage.has_master_key() {
            return Err(nfsstat3::NFS3ERR_ACCES);
        }
        Ok(())
    }

    pub fn take_index_dirty(&self) -> bool {
        self.index_dirty.swap(false, Ordering::AcqRel)
    }

    pub fn index_dirty_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.index_dirty_notify)
    }

    pub fn relocate_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.relocate_notify)
    }

    fn mark_index_dirty(&self) {
        self.index_dirty.store(true, Ordering::Release);
        self.index_dirty_notify.notify_one();
    }

    pub async fn active_transfers(&self) -> Vec<ActiveTransfer> {
        self.transfers.lock().await.values().cloned().collect()
    }

    pub async fn pending_folder_channels(&self) -> Vec<String> {
        self.pending_folder_channels.lock().await.drain().collect()
    }

    pub async fn dirty_staged_count(&self) -> usize {
        self.staging.dirty_count().await
    }

    pub async fn disk_cache_bytes(&self) -> u64 {
        self.cache.disk_cache_bytes().await
    }

    pub async fn clear_caches(&self) -> u64 {
        self.cache.clear_all().await
    }

    /// Spawn an event-driven write-staging flusher loop (0 CPU wakeups while idle).
    pub fn spawn_flusher(
        self: &Arc<Self>,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let fs = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                match fs.staging.next_flush_delay(fs.flush_debounce).await {
                    None => {
                        tokio::select! {
                            _ = fs.staging_notify.notified() => {}
                            _ = shutdown.changed() => {
                                if *shutdown.borrow() {
                                    fs.flush_all().await;
                                    break;
                                }
                            }
                        }
                    }
                    Some(delay) if delay.is_zero() => {
                        fs.flush_ready(false).await;
                    }
                    Some(delay) => {
                        tokio::select! {
                            _ = tokio::time::sleep(delay) => {
                                fs.flush_ready(false).await;
                            }
                            _ = fs.staging_notify.notified() => {}
                            _ = shutdown.changed() => {
                                if *shutdown.borrow() {
                                    fs.flush_all().await;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        })
    }

    /// Flush all dirty staged files immediately (used before unmount / shutdown / explicit sync).
    pub async fn flush_all(&self) {
        for _ in 0..3 {
            self.flush_ready(true).await;
            if self.staging.dirty_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let idx = self.index.read().await;
        let _ = idx.save_now();
    }

    /// Flush staged files that have settled (or all of them when `force` is true).
    pub async fn flush_ready(&self, force: bool) {
        let ready = self
            .staging
            .collect_ready_for_flush(self.flush_debounce, force)
            .await;
        for meta in ready {
            self.flush_one(meta).await;
        }
    }

    async fn flush_one(&self, meta: StagedMeta) {
        let key = { self.inodes.lock().await.key_for_id(meta.fileid) };
        let Some(key) = key else {
            self.staging
                .finish_flush(meta.fileid, meta.generation, true)
                .await;
            return;
        };

        let node_path = {
            let idx = self.index.read().await;
            idx.get(&key).map(|n| n.path.clone())
        };
        let Some(node_path) = node_path else {
            self.staging
                .finish_flush(meta.fileid, meta.generation, true)
                .await;
            return;
        };

        // Determine target channel for root folder if applicable
        let target_channel: Option<ChatRef> = self.resolve_upload_channel(&node_path).await;
        let encrypt = self.encrypt_uploads();

        let transfer_id = format!("up-{}", meta.fileid);
        self.transfers.lock().await.insert(
            transfer_id.clone(),
            ActiveTransfer {
                id: transfer_id.clone(),
                kind: "upload".to_string(),
                path: node_path.clone(),
                done_bytes: 0,
                total_bytes: meta.size,
            },
        );

        let upload_res = if meta.size == 0 {
            Ok(Vec::new())
        } else {
            let transfers_ref = Arc::clone(&self.transfers);
            let tid = transfer_id.clone();
            let progress_cb: kumo_tg::storage::ProgressCallback = Arc::new(move |done, total| {
                if let Ok(mut guard) = transfers_ref.try_lock()
                    && let Some(t) = guard.get_mut(&tid)
                {
                    t.done_bytes = done;
                    t.total_bytes = total;
                }
            });
            self.storage
                .upload_file_with_progress(
                    &node_path,
                    &meta.temp_path,
                    target_channel.as_ref(),
                    encrypt,
                    Some(progress_cb),
                )
                .await
        };

        self.transfers.lock().await.remove(&transfer_id);

        match upload_res {
            Ok(parts) => {
                // Check if another write happened while uploading; if so, discard superseded upload
                let latest_gen = self
                    .staging
                    .meta(meta.fileid)
                    .await
                    .map(|m| m.generation)
                    .unwrap_or(meta.generation);
                if latest_gen != meta.generation {
                    let ids: Vec<i64> = parts.iter().map(|p| p.msg_id).collect();
                    let _ = self
                        .storage
                        .delete_messages(&ids, target_channel.as_ref())
                        .await;
                    self.staging
                        .finish_flush(meta.fileid, meta.generation, false)
                        .await;
                    return;
                }

                // Warm the cache one chunk at a time, even for multi-gigabyte uploads.
                if self.write_mode == WriteMode::Cache
                    && !parts.is_empty()
                    && let Ok(mut file) = tokio::fs::File::open(&meta.temp_path).await
                {
                    use tokio::io::AsyncReadExt;
                    'parts: for pt in &parts {
                        let mut offset = 0;
                        while offset < pt.size {
                            let len = (pt.size - offset).min(READ_CHUNK_SIZE as u64) as usize;
                            let mut chunk = vec![0; len];
                            if file.read_exact(&mut chunk).await.is_err() {
                                break 'parts;
                            }
                            self.cache.put(pt, offset, chunk).await;
                            offset += len as u64;
                        }
                    }
                }

                let updated = {
                    let mut idx = self.index.write().await;
                    idx.put_file(&node_path, meta.size, parts, Some(meta.mtime_ms))
                        .and_then(|old| {
                            idx.save_now()?;
                            Ok(old)
                        })
                };
                let old_parts = match updated {
                    Ok(old) => {
                        self.mark_index_dirty();
                        old
                    }
                    Err(e) => {
                        error!("Index update failed for {node_path}: {e}");
                        self.staging
                            .finish_flush(meta.fileid, meta.generation, false)
                            .await;
                        return;
                    }
                };

                if !old_parts.is_empty() {
                    // Brief 5s grace period when replacing an existing file so concurrent QuickLook reads finish cleanly
                    let index_ref = Arc::clone(&self.index);
                    let storage_ref = Arc::clone(&self.storage);
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        delete_orphan_parts_inner(&index_ref, &storage_ref, &old_parts).await;
                    });
                }

                info!(
                    "Uploaded {node_path} ({} bytes{})",
                    meta.size,
                    if encrypt { ", encrypted" } else { "" }
                );
                self.staging
                    .finish_flush(meta.fileid, meta.generation, true)
                    .await;
            }
            Err(e) => {
                error!("Upload failed for {node_path}: {e}");
                self.staging
                    .finish_flush(meta.fileid, meta.generation, false)
                    .await;
            }
        }
    }

    async fn resolve_upload_channel(&self, path: &str) -> Option<ChatRef> {
        let top = root_folder_of(path)?;
        if norm(path) == top {
            return None;
        }
        let idx = self.index.read().await;
        let top_node = idx.get(&top)?;
        if !top_node.is_dir() {
            return None;
        }
        if let Some(entry) = folder_channel_for(&idx, &top)
            && !entry.is_off()
        {
            return Some(entry.channel_ref);
        }
        None
    }

    async fn delete_orphan_parts(&self, parts: &[FilePart]) {
        delete_orphan_parts_inner(&self.index, &self.storage, parts).await;
    }

    fn node_to_fattr(
        &self,
        id: fileid3,
        node: &IndexNode,
        staged: Option<&StagedMeta>,
        child_count: usize,
    ) -> fattr3 {
        let (uid, gid) = uid_gid();
        let (ftype, mode, size, nlink, mtime_ms) = if node.is_dir() {
            (
                ftype3::NF3DIR,
                0o040755,
                0,
                2 + child_count as u32,
                node.mtime,
            )
        } else {
            let sz = staged.map(|s| s.size).unwrap_or_else(|| node.file_size());
            let mt = staged.map(|s| s.mtime_ms).unwrap_or(node.mtime);
            (ftype3::NF3REG, 0o100644, sz, 1, mt)
        };
        let mtime = ms_to_nfstime(mtime_ms);
        let ctime = ms_to_nfstime(node.ctime);
        fattr3 {
            ftype,
            mode,
            nlink,
            uid,
            gid,
            size,
            used: size,
            rdev: specdata3::default(),
            fsid: 1,
            fileid: id,
            atime: mtime,
            mtime,
            ctime,
        }
    }

    async fn resolve_child_path(&self, dirid: fileid3, name: &str) -> Result<String, nfsstat3> {
        let dir_key = self
            .inodes
            .lock()
            .await
            .key_for_id(dirid)
            .ok_or(nfsstat3::NFS3ERR_NOENT)?;
        let idx = self.index.read().await;
        let dir_node = idx.get(&dir_key).ok_or(nfsstat3::NFS3ERR_NOENT)?;
        if !dir_node.is_dir() {
            return Err(nfsstat3::NFS3ERR_NOTDIR);
        }
        let child = if dir_node.path == "/" {
            format!("/{name}")
        } else {
            format!("{}/{name}", dir_node.path)
        };
        Ok(norm(&child))
    }
}

async fn delete_orphan_parts_inner(
    index: &Arc<RwLock<IndexStore>>,
    storage: &Arc<dyn StorageBackend>,
    parts: &[FilePart],
) {
    if parts.is_empty() {
        return;
    }
    let used = { index.read().await.used_tags() };
    let mut by_channel: HashMap<Option<ChatRef>, Vec<i64>> = HashMap::new();
    for pt in parts {
        // Only delete messages owned by Kumo (main channel or folder channels with dono=true)
        if pt.chat.is_some() && !pt.dono.unwrap_or(false) {
            continue;
        }
        if used.contains(&tag_parte(pt)) {
            continue;
        }
        by_channel
            .entry(pt.chat.clone())
            .or_default()
            .push(pt.msg_id);
    }
    for (ch, ids) in by_channel {
        if let Err(e) = storage.delete_messages(&ids, ch.as_ref()).await {
            warn!("Failed to delete orphan Telegram messages: {e}");
        }
    }
}

fn filename_to_str(name: &filename3) -> Result<&str, nfsstat3> {
    std::str::from_utf8(name.as_ref()).map_err(|_| nfsstat3::NFS3ERR_INVAL)
}

#[async_trait]
impl NFSFileSystem for KumoFs {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    fn root_dir(&self) -> fileid3 {
        ROOT_FILE_ID
    }

    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let name = filename_to_str(filename)?;

        if name == "." {
            return Ok(dirid);
        }
        if name == ".." {
            if dirid == ROOT_FILE_ID {
                return Ok(ROOT_FILE_ID);
            }
            if is_junk_id(dirid) {
                return Ok(ROOT_FILE_ID);
            }
            let key = self
                .inodes
                .lock()
                .await
                .key_for_id(dirid)
                .ok_or(nfsstat3::NFS3ERR_NOENT)?;
            let parent_key = key_of(&parent_of(&key));
            return Ok(self.inodes.lock().await.id_for_key(&parent_key));
        }

        // Virtual macOS volume icon at root
        if dirid == ROOT_FILE_ID && name == ".VolumeIcon.icns" && self.volume_icon_icns.is_some() {
            return Ok(VOLUME_ICON_FILE_ID);
        }

        // Virtual macOS junk lookup
        if is_junk_id(dirid) || is_macos_junk_name(name) {
            return self
                .junk
                .lock()
                .await
                .lookup(dirid, name)
                .ok_or(nfsstat3::NFS3ERR_NOENT);
        }

        let child_path = self.resolve_child_path(dirid, name).await?;
        let exists = { self.index.read().await.get(&child_path).is_some() };
        if !exists {
            return Err(nfsstat3::NFS3ERR_NOENT);
        }
        let id = self.inodes.lock().await.id_for_key(&key_of(&child_path));
        Ok(id)
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        if id == VOLUME_ICON_FILE_ID
            && let Some(ref icon) = self.volume_icon_icns
        {
            let (uid, gid) = uid_gid();
            let t = ms_to_nfstime(now_millis());
            return Ok(fattr3 {
                ftype: ftype3::NF3REG,
                mode: 0o100444,
                nlink: 1,
                uid,
                gid,
                size: icon.len() as u64,
                used: icon.len() as u64,
                rdev: specdata3::default(),
                fsid: 1,
                fileid: VOLUME_ICON_FILE_ID,
                atime: t,
                mtime: t,
                ctime: t,
            });
        }
        if is_junk_id(id) {
            return self.junk.lock().await.getattr(id);
        }
        let key = self
            .inodes
            .lock()
            .await
            .key_for_id(id)
            .ok_or(nfsstat3::NFS3ERR_STALE)?;

        let (node, child_count) = {
            let idx = self.index.read().await;
            let n = idx.get(&key).cloned().ok_or(nfsstat3::NFS3ERR_NOENT)?;
            let count = if n.is_dir() { idx.list(&key).len() } else { 0 };
            (n, count)
        };
        let staged = if node.is_file() {
            self.staging.meta(id).await
        } else {
            None
        };
        Ok(self.node_to_fattr(id, &node, staged.as_ref(), child_count))
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        if is_junk_id(id) {
            return self.junk.lock().await.setattr(id, setattr);
        }
        let key = self
            .inodes
            .lock()
            .await
            .key_for_id(id)
            .ok_or(nfsstat3::NFS3ERR_STALE)?;

        let node = {
            let idx = self.index.read().await;
            idx.get(&key).cloned().ok_or(nfsstat3::NFS3ERR_NOENT)?
        };

        let new_mtime = match setattr.mtime {
            set_mtime::DONT_CHANGE => None,
            set_mtime::SET_TO_SERVER_TIME => Some(now_millis()),
            set_mtime::SET_TO_CLIENT_TIME(t) => Some(nfstime_to_ms(t)),
        };

        if let set_size3::size(new_size) = setattr.size {
            self.require_upload_key()?;
            if node.is_dir() {
                return Err(nfsstat3::NFS3ERR_ISDIR);
            }
            let mtime_ms = new_mtime.unwrap_or_else(now_millis);
            if !self.staging.is_staged(id).await {
                if new_size == 0 || node.file_size() == 0 {
                    self.staging
                        .create_empty(id, mtime_ms)
                        .await
                        .map_err(|_| nfsstat3::NFS3ERR_IO)?;
                } else {
                    // Hydrate existing remote bytes up to min(old_size, new_size)
                    let read_len = (node.file_size().min(new_size)) as usize;
                    let existing_bytes = self
                        .cache
                        .read_file(&self.storage, node.file_parts(), 0, read_len)
                        .await
                        .map_err(|_| nfsstat3::NFS3ERR_IO)?;
                    self.staging
                        .hydrate_from_bytes(id, existing_bytes, mtime_ms)
                        .await
                        .map_err(|_| nfsstat3::NFS3ERR_IO)?;
                }
            }
            self.staging
                .truncate(id, new_size, mtime_ms)
                .await
                .map_err(|_| nfsstat3::NFS3ERR_IO)?;
            self.staging.remember_name(id, &node.path).await;
            self.staging_notify.notify_one();
        }

        if let Some(mt) = new_mtime {
            if self.staging.is_staged(id).await {
                // Finder sets mtime right after copying a file -> hint flusher to upload promptly
                self.staging.set_mtime_hint(id, mt).await;
                self.staging_notify.notify_one();
            } else {
                let mut idx = self.index.write().await;
                let _ = idx.set_mtime(&key, mt);
                self.mark_index_dirty();
            }
        }

        self.getattr(id).await
    }

    async fn read(
        &self,
        id: fileid3,
        offset: u64,
        count: u32,
    ) -> Result<(Vec<u8>, bool), nfsstat3> {
        if id == VOLUME_ICON_FILE_ID
            && let Some(ref icon) = self.volume_icon_icns
        {
            let start = (offset as usize).min(icon.len());
            let end = start.saturating_add(count as usize).min(icon.len());
            return Ok((icon[start..end].to_vec(), end >= icon.len()));
        }
        if is_junk_id(id) {
            return self.junk.lock().await.read(id, offset, count);
        }

        // Immediate read-after-write from local write-staging buffer if staged
        if let Some(res) = self
            .staging
            .read_at(id, offset, count)
            .await
            .map_err(|_| nfsstat3::NFS3ERR_IO)?
        {
            return Ok(res);
        }

        let key = self
            .inodes
            .lock()
            .await
            .key_for_id(id)
            .ok_or(nfsstat3::NFS3ERR_STALE)?;

        let node = {
            let idx = self.index.read().await;
            idx.get(&key).cloned().ok_or(nfsstat3::NFS3ERR_NOENT)?
        };
        if node.is_dir() {
            return Err(nfsstat3::NFS3ERR_ISDIR);
        }

        let file_size = node.file_size();
        if offset >= file_size || count == 0 {
            return Ok((Vec::new(), true));
        }

        let want = (count as u64).min(file_size - offset) as usize;
        let parts = node.file_parts();
        if parts.is_empty() {
            return Ok((Vec::new(), true));
        }
        if parts.iter().any(|p| p.cx.is_some()) && !self.storage.has_master_key() {
            warn!(
                "Blocked read of encrypted file {} (master key locked)",
                node.path
            );
            return Err(nfsstat3::NFS3ERR_ACCES);
        }

        let data = self
            .cache
            .read_file(&self.storage, parts, offset, want)
            .await
            .map_err(|e| {
                error!("Read failed for {} @ {offset}: {e}", node.path);
                if e.to_string().contains("EACCES") {
                    nfsstat3::NFS3ERR_ACCES
                } else {
                    nfsstat3::NFS3ERR_IO
                }
            })?;

        let eof = offset + (data.len() as u64) >= file_size;
        Ok((data, eof))
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        if is_junk_id(id) {
            return self.junk.lock().await.write(id, offset, data);
        }
        self.require_upload_key()?;
        let key = self
            .inodes
            .lock()
            .await
            .key_for_id(id)
            .ok_or(nfsstat3::NFS3ERR_STALE)?;

        let node = {
            let idx = self.index.read().await;
            idx.get(&key).cloned().ok_or(nfsstat3::NFS3ERR_NOENT)?
        };
        if node.is_dir() {
            return Err(nfsstat3::NFS3ERR_ISDIR);
        }

        let now = now_millis();
        let first_write = !self.staging.is_staged(id).await;
        if first_write && node.file_size() > 0 && !node.file_parts().is_empty() {
            let existing = self
                .cache
                .read_file(
                    &self.storage,
                    node.file_parts(),
                    0,
                    node.file_size() as usize,
                )
                .await
                .map_err(|_| nfsstat3::NFS3ERR_IO)?;
            self.staging
                .hydrate_from_bytes(id, existing, now)
                .await
                .map_err(|_| nfsstat3::NFS3ERR_IO)?;
        }

        let staged = self
            .staging
            .write_at(id, offset, data.to_vec(), now)
            .await
            .map_err(|_| nfsstat3::NFS3ERR_IO)?;
        if first_write {
            self.staging.remember_name(id, &node.path).await;
        }
        self.staging_notify.notify_one();

        Ok(self.node_to_fattr(id, &node, Some(&staged), 0))
    }

    async fn create(
        &self,
        dirid: fileid3,
        filename: &filename3,
        attr: sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = filename_to_str(filename)?;
        if is_junk_id(dirid) || is_macos_junk_name(name) {
            let mut junk = self.junk.lock().await;
            return Ok(junk.create_file(dirid, name));
        }

        self.require_upload_key()?;
        let child_path = self.resolve_child_path(dirid, name).await?;
        let mtime_ms = match attr.mtime {
            set_mtime::SET_TO_CLIENT_TIME(t) => nfstime_to_ms(t),
            _ => now_millis(),
        };

        let (node, old_parts) = {
            let mut idx = self.index.write().await;
            let old = idx
                .put_file(&child_path, 0, Vec::new(), Some(mtime_ms))
                .map_err(index_err_to_nfs)?;
            let nd = idx.get(&child_path).cloned().ok_or(nfsstat3::NFS3ERR_IO)?;
            self.mark_index_dirty();
            (nd, old)
        };

        if !old_parts.is_empty() {
            self.delete_orphan_parts(&old_parts).await;
        }

        let id = self.inodes.lock().await.id_for_key(&key_of(&child_path));
        let staged = self
            .staging
            .create_empty(id, mtime_ms)
            .await
            .map_err(|_| nfsstat3::NFS3ERR_IO)?;
        self.staging.remember_name(id, &node.path).await;
        self.staging_notify.notify_one();

        Ok((id, self.node_to_fattr(id, &node, Some(&staged), 0)))
    }

    async fn create_exclusive(
        &self,
        dirid: fileid3,
        filename: &filename3,
    ) -> Result<fileid3, nfsstat3> {
        let name = filename_to_str(filename)?;
        if is_junk_id(dirid) || is_macos_junk_name(name) {
            let mut junk = self.junk.lock().await;
            if junk.lookup(dirid, name).is_some() {
                return Err(nfsstat3::NFS3ERR_EXIST);
            }
            return Ok(junk.create_file(dirid, name).0);
        }

        let child_path = self.resolve_child_path(dirid, name).await?;
        let exists = { self.index.read().await.get(&child_path).is_some() };
        if exists {
            return Err(nfsstat3::NFS3ERR_EXIST);
        }
        let (id, _) = self.create(dirid, filename, sattr3::default()).await?;
        Ok(id)
    }

    async fn mkdir(
        &self,
        dirid: fileid3,
        dirname: &filename3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = filename_to_str(dirname)?;
        if is_junk_id(dirid) || is_macos_junk_name(name) {
            let mut junk = self.junk.lock().await;
            return Ok(junk.create_dir(dirid, name));
        }

        let child_path = self.resolve_child_path(dirid, name).await?;
        let node = {
            let mut idx = self.index.write().await;
            let nd = idx.mkdir(&child_path).map_err(index_err_to_nfs)?;
            idx.save_now().map_err(index_err_to_nfs)?;
            self.mark_index_dirty();
            nd
        };

        if let Some(top) = root_folder_of(&child_path) {
            self.pending_folder_channels.lock().await.insert(top);
            self.relocate_notify.notify_one();
        }

        let id = self.inodes.lock().await.id_for_key(&key_of(&child_path));
        Ok((id, self.node_to_fattr(id, &node, None, 0)))
    }

    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        let name = filename_to_str(filename)?;
        if is_junk_id(dirid) || is_macos_junk_name(name) {
            return self.junk.lock().await.remove(dirid, name);
        }

        let child_path = self.resolve_child_path(dirid, name).await?;
        let (keep_messages, removed_parts, unlinked_channel) = {
            let mut idx = self.index.write().await;
            let mapped_channel = if kumo_core::sync::root_folder_of(&child_path)
                .is_some_and(|top| kumo_core::index::norm(&child_path) == top)
            {
                folder_channel_for(&idx, &child_path)
                    .filter(|e| !e.is_off())
                    .map(|e| e.channel_ref)
            } else {
                None
            };
            let keep = before_folder_delete(&mut idx, &child_path);
            let removed = idx.remove(&child_path).map_err(index_err_to_nfs)?;
            idx.save_now().map_err(index_err_to_nfs)?;
            self.mark_index_dirty();
            (keep, removed, mapped_channel)
        };

        let removed_ids = self.inodes.lock().await.remove_prefix(&key_of(&child_path));
        for rid in removed_ids {
            self.staging.discard(rid).await;
        }

        if let Some(ch_ref) = unlinked_channel {
            let storage = Arc::clone(&self.storage);
            tokio::spawn(async move {
                let _ = storage.unlink_channel_from_community(&ch_ref).await;
            });
        }

        if !keep_messages && !removed_parts.is_empty() {
            self.delete_orphan_parts(&removed_parts).await;
        }
        Ok(())
    }

    async fn rename(
        &self,
        from_dirid: fileid3,
        from_filename: &filename3,
        to_dirid: fileid3,
        to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        let from_name = filename_to_str(from_filename)?;
        let to_name = filename_to_str(to_filename)?;

        let from_is_junk = is_junk_id(from_dirid) || is_macos_junk_name(from_name);
        let to_is_junk = is_junk_id(to_dirid) || is_macos_junk_name(to_name);
        if from_is_junk && to_is_junk {
            return self
                .junk
                .lock()
                .await
                .rename(from_dirid, from_name, to_dirid, to_name);
        }
        if from_is_junk && !to_is_junk {
            self.require_upload_key()?;
            // Handle macOS apps that stage in a junk-matching temp file and atomically rename to a real file
            let maybe_bytes = {
                let junk = self.junk.lock().await;
                junk.lookup(from_dirid, from_name)
                    .and_then(|jid| junk.read(jid, 0, 16 * 1024 * 1024).ok().map(|(b, _)| b))
            };
            if let Some(bytes) = maybe_bytes {
                let to_path = self.resolve_child_path(to_dirid, to_name).await?;
                let now = now_millis();
                {
                    let mut idx = self.index.write().await;
                    idx.put_file(&to_path, bytes.len() as u64, Vec::new(), Some(now))
                        .map_err(index_err_to_nfs)?;
                    self.mark_index_dirty();
                }
                let id = self.inodes.lock().await.id_for_key(&key_of(&to_path));
                self.staging
                    .hydrate_from_bytes(id, bytes, now)
                    .await
                    .map_err(|_| nfsstat3::NFS3ERR_IO)?;
                self.staging_notify.notify_one();
                let _ = self.junk.lock().await.remove(from_dirid, from_name);
                return Ok(());
            }
        }
        if from_is_junk || to_is_junk {
            return Err(nfsstat3::NFS3ERR_EXDEV_OR_INVAL());
        }

        let from_path = self.resolve_child_path(from_dirid, from_name).await?;
        let to_path = self.resolve_child_path(to_dirid, to_name).await?;

        let from_key = key_of(&from_path);
        let to_key = key_of(&to_path);

        let (removed_parts, effect) = {
            let mut idx = self.index.write().await;
            let removed = idx
                .move_entry(&from_path, &to_path, true)
                .map_err(index_err_to_nfs)?;
            let eff = on_folder_move(&mut idx, &from_path, &to_path, false);
            idx.save_now().map_err(index_err_to_nfs)?;
            self.mark_index_dirty();
            (removed, eff)
        };

        // If destination existed and was staged, discard destination's stale staging
        if from_key != to_key {
            let dst_ids = self.inodes.lock().await.remove_prefix(&to_key);
            for did in dst_ids {
                self.staging.discard(did).await;
            }
        }

        let renamed = {
            let mut inodes = self.inodes.lock().await;
            inodes.rename_prefix(&from_key, &to_key);
            inodes.key_to_id.get(&to_key).copied()
        };
        if let Some(id) = renamed {
            self.staging.remember_name(id, &to_path).await;
        }

        if !removed_parts.is_empty() {
            self.delete_orphan_parts(&removed_parts).await;
        }

        match effect {
            FolderMoveEffect::RenameChannel {
                channel_ref,
                new_title,
            } => {
                let storage = Arc::clone(&self.storage);
                tokio::spawn(async move {
                    if let Err(e) = storage.rename_channel(&channel_ref, &new_title).await {
                        warn!("Could not rename folder channel to '{new_title}': {e}");
                    }
                });
            }
            FolderMoveEffect::ScheduleRelocate { top_folder } => {
                self.pending_folder_channels.lock().await.insert(top_folder);
                self.relocate_notify.notify_one();
            }
            FolderMoveEffect::None => {}
        }

        // Check whether moved files need channel relocation (e.g. moved out of a folder channel to `/`)
        // or immediate Telegram caption updates (`📁 /new/path`) when staying in the same channel.
        let (needs_root_relocate, caption_updates) = {
            let idx = self.index.read().await;
            let prefix = format!("{to_key}/");
            let mut root_reloc = false;
            let mut updates: Vec<(Option<ChatRef>, i64, String)> = Vec::new();
            for n in idx.all_nodes() {
                if !n.is_file() {
                    continue;
                }
                let nk = key_of(&n.path);
                if nk != to_key && !nk.starts_with(&prefix) {
                    continue;
                }
                let expected_ch = root_folder_of(&n.path)
                    .and_then(|top| folder_channel_for(&idx, &top))
                    .filter(|e| !e.is_off())
                    .map(|e| e.channel_ref);
                let parts = n.file_parts();
                let total_parts = parts.len();
                for (i, pt) in parts.iter().enumerate() {
                    if expected_ch.is_none() && pt.chat.is_some() {
                        root_reloc = true;
                        continue;
                    }
                    let same_ch = match (&expected_ch, &pt.chat) {
                        (None, None) => true,
                        (Some(a), Some(b)) => a.kind == b.kind && a.id == b.id,
                        _ => false,
                    };
                    if same_ch && pt.cx.is_none() {
                        let cap = if total_parts > 1 {
                            format!("📁 {} (part {}/{})", n.path, i + 1, total_parts)
                        } else {
                            format!("📁 {}", n.path)
                        };
                        updates.push((pt.chat.clone(), pt.msg_id, cap));
                    }
                }
            }
            (root_reloc, updates)
        };

        if needs_root_relocate {
            self.relocate_notify.notify_one();
        }
        if !caption_updates.is_empty() {
            let storage = Arc::clone(&self.storage);
            tokio::spawn(async move {
                for (ch, msg_id, cap) in caption_updates {
                    if let Err(e) = storage.edit_caption(ch.as_ref(), msg_id, &cap).await {
                        debug!("Could not update caption for msg {msg_id}: {e}");
                    }
                }
            });
        }

        debug!("Renamed {from_path} -> {to_path}");
        Ok(())
    }

    async fn readdir(
        &self,
        dirid: fileid3,
        start_after: fileid3,
        max_entries: usize,
    ) -> Result<ReadDirResult, nfsstat3> {
        if is_junk_id(dirid) {
            let children = self.junk.lock().await.list_children(dirid);
            let mut entries = Vec::new();
            let mut skipping = start_after != 0;
            for (cid, name, attr) in children {
                if skipping {
                    if cid == start_after {
                        skipping = false;
                    }
                    continue;
                }
                entries.push(DirEntry {
                    fileid: cid,
                    name: name.into_bytes().into(),
                    attr,
                });
                if entries.len() >= max_entries {
                    return Ok(ReadDirResult {
                        entries,
                        end: false,
                    });
                }
            }
            return Ok(ReadDirResult { entries, end: true });
        }

        let dir_key = self
            .inodes
            .lock()
            .await
            .key_for_id(dirid)
            .ok_or(nfsstat3::NFS3ERR_STALE)?;

        let mut children: Vec<(IndexNode, usize)> = {
            let idx = self.index.read().await;
            let Some(dir_node) = idx.get(&dir_key) else {
                return Err(nfsstat3::NFS3ERR_NOENT);
            };
            if !dir_node.is_dir() {
                return Err(nfsstat3::NFS3ERR_NOTDIR);
            }
            idx.list(&dir_key)
                .into_iter()
                .map(|c| {
                    let cc = if c.is_dir() {
                        idx.list(&c.path).len()
                    } else {
                        0
                    };
                    (c.clone(), cc)
                })
                .collect()
        };

        // Deterministic ordering by path
        children.sort_by(|a, b| a.0.path.cmp(&b.0.path));

        // Gently prewarm first chunk (and tail chunk for container formats) for QuickLook previews
        if start_after == 0 {
            let mut warmed = 0usize;
            for (child, _) in &children {
                if warmed >= 6 || !child.is_file() {
                    continue;
                }
                let parts = child.file_parts();
                if parts.is_empty()
                    || (parts.iter().any(|p| p.cx.is_some()) && !self.storage.has_master_key())
                {
                    continue;
                }
                let lower = child.path.to_lowercase();
                let is_media = [
                    ".jpg", ".jpeg", ".png", ".webp", ".heic", ".gif", ".mp4", ".mov", ".mkv",
                    ".webm", ".pdf", ".mp3", ".m4a", ".flac",
                ]
                .iter()
                .any(|ext| lower.ends_with(ext));
                if !is_media {
                    continue;
                }
                self.cache
                    .spawn_prefetch(&self.storage, parts[0].clone(), 0);
                let has_tail_index = [".mp4", ".mov", ".mkv", ".webm", ".pdf"]
                    .iter()
                    .any(|ext| lower.ends_with(ext));
                if has_tail_index
                    && let Some(last) = parts.last()
                    && last.size > READ_CHUNK_SIZE as u64
                {
                    let tail_off =
                        ((last.size - 1) / READ_CHUNK_SIZE as u64) * READ_CHUNK_SIZE as u64;
                    self.cache
                        .spawn_prefetch(&self.storage, last.clone(), tail_off);
                }
                warmed += 1;
            }
        }

        let mut entries = Vec::new();
        let mut skipping = start_after != 0;
        let total = children.len();

        for (i, (child, cc)) in children.into_iter().enumerate() {
            let cid = self.inodes.lock().await.id_for_key(&key_of(&child.path));
            if skipping {
                if cid == start_after {
                    skipping = false;
                }
                continue;
            }
            let staged = if child.is_file() {
                self.staging.meta(cid).await
            } else {
                None
            };
            let attr = self.node_to_fattr(cid, &child, staged.as_ref(), cc);
            entries.push(DirEntry {
                fileid: cid,
                name: base_of(&child.path).into_bytes().into(),
                attr,
            });
            if entries.len() >= max_entries {
                return Ok(ReadDirResult {
                    entries,
                    end: i + 1 >= total,
                });
            }
        }

        Ok(ReadDirResult { entries, end: true })
    }

    async fn symlink(
        &self,
        _dirid: fileid3,
        _linkname: &filename3,
        _symlink: &nfspath3,
        _attr: &sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn readlink(&self, _id: fileid3) -> Result<nfspath3, nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn fsinfo(&self, root_fileid: fileid3) -> Result<fsinfo3, nfsstat3> {
        let dir_attr = match self.getattr(root_fileid).await {
            Ok(v) => post_op_attr::attributes(v),
            Err(_) => post_op_attr::Void,
        };
        Ok(fsinfo3 {
            obj_attributes: dir_attr,
            rtmax: 1024 * 1024,
            rtpref: 512 * 1024,
            rtmult: 4096,
            wtmax: 1024 * 1024,
            wtpref: 512 * 1024,
            wtmult: 4096,
            dtpref: 64 * 1024,
            maxfilesize: 1024 * 1024 * 1024 * 1024, // 1 TiB
            time_delta: nfstime3 {
                seconds: 0,
                nseconds: 1_000_000,
            },
            properties: nfsserve::nfs::FSF_HOMOGENEOUS | nfsserve::nfs::FSF_CANSETTIME,
        })
    }
}

trait NfsErrExt {
    #[allow(non_snake_case)]
    fn NFS3ERR_EXDEV_OR_INVAL() -> nfsstat3;
}

impl NfsErrExt for nfsstat3 {
    fn NFS3ERR_EXDEV_OR_INVAL() -> nfsstat3 {
        nfsstat3::NFS3ERR_XDEV
    }
}

fn index_err_to_nfs(e: kumo_core::index::IndexError) -> nfsstat3 {
    use kumo_core::index::IndexError;
    match e {
        IndexError::NotFound(_) => nfsstat3::NFS3ERR_NOENT,
        IndexError::AlreadyExists(_) => nfsstat3::NFS3ERR_EXIST,
        IndexError::IsDir(_) => nfsstat3::NFS3ERR_ISDIR,
        IndexError::NotDir(_) => nfsstat3::NFS3ERR_NOTDIR,
        IndexError::CannotDeleteRoot => nfsstat3::NFS3ERR_PERM,
        IndexError::InvalidMove => nfsstat3::NFS3ERR_INVAL,
        IndexError::Io(_) => nfsstat3::NFS3ERR_IO,
        IndexError::Json(_) => nfsstat3::NFS3ERR_INVAL,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kumo_core::crypto::MasterKey;
    use kumo_tg::storage::InMemoryStorage;

    #[tokio::test]
    async fn failed_rename_preserves_destination_and_locked_upload_never_sends_plaintext() {
        let tmp = tempfile::tempdir().unwrap();
        let mock = Arc::new(InMemoryStorage::new());
        let fs = KumoFs::new(
            Arc::new(RwLock::new(IndexStore::new(tmp.path().join("indice.json")))),
            mock.clone(),
            VfsConfig {
                staging_dir: tmp.path().join("staging"),
                encrypt_uploads: true,
                write_mode: WriteMode::Cache,
                read_cache_dir: Some(tmp.path().join("chunks")),
                ..Default::default()
            },
        );
        let name = b"keep.bin".as_slice().into();
        assert!(matches!(
            fs.create(1, &name, sattr3::default()).await,
            Err(nfsstat3::NFS3ERR_ACCES)
        ));
        let key = MasterKey::generate();
        mock.set_master_key(Some(key.clone())).await;
        let (id, _) = fs.create(1, &name, sattr3::default()).await.unwrap();
        fs.write(id, 0, b"saved").await.unwrap();
        assert!(
            fs.rename(1, &b"missing".as_slice().into(), 1, &name)
                .await
                .is_err()
        );
        assert_eq!(fs.read(id, 0, 5).await.unwrap().0, b"saved");
        mock.set_master_key(None).await;
        fs.flush_ready(true).await;
        assert_eq!(mock.upload_count().await, 0);
        assert_eq!(fs.dirty_staged_count().await, 1);
        assert!(
            fs.staging
                .next_flush_delay(fs.flush_debounce)
                .await
                .unwrap()
                > Duration::ZERO
        );
        mock.set_master_key(Some(key)).await;
        fs.flush_ready(true).await;
        assert_eq!(mock.upload_count().await, 1);
        assert_eq!(fs.dirty_staged_count().await, 0);
        assert!(
            fs.index.read().await.get("/keep.bin").unwrap().file_parts()[0]
                .cx
                .is_some()
        );
        assert_eq!(fs.disk_cache_bytes().await, 0);
        assert_eq!(fs.read(id, 0, 5).await.unwrap().0, b"saved");
    }

    #[tokio::test]
    async fn vfs_junk_isolation_out_of_order_writes_rename_and_encrypted_read() {
        let tmp = tempfile::tempdir().unwrap();
        let idx = Arc::new(RwLock::new(IndexStore::new(tmp.path().join("indice.json"))));
        let mock = Arc::new(InMemoryStorage::new());
        mock.set_master_key(Some(MasterKey::generate())).await;
        let storage: Arc<dyn StorageBackend> = mock.clone();

        let fs = KumoFs::new(
            idx.clone(),
            storage,
            VfsConfig {
                staging_dir: tmp.path().join("staging"),
                read_cache_dir: Some(tmp.path().join("rcache")),
                read_cache_ram_mb: 32,
                write_mode: WriteMode::Direct,
                encrypt_uploads: true,
                flush_debounce: Duration::from_millis(50),
                volume_icon_icns: None,
            },
        );

        // 1. Finder junk files must succeed locally and NEVER touch Telegram or index
        let (ds_id, _) = fs
            .create(
                ROOT_FILE_ID,
                &b".DS_Store".as_slice().into(),
                sattr3::default(),
            )
            .await
            .unwrap();
        fs.write(ds_id, 0, b"Bud1finderdata").await.unwrap();
        let (ad_id, _) = fs
            .create(
                ROOT_FILE_ID,
                &b"._report.pdf".as_slice().into(),
                sattr3::default(),
            )
            .await
            .unwrap();
        fs.write(ad_id, 0, b"appledouble-xattr").await.unwrap();
        assert_eq!(mock.upload_count().await, 0);
        assert_eq!(idx.read().await.stats().files, 0);

        // 2. Create directory + create temp file + out-of-order writes + atomic rename + flush
        let (dir_id, _) = fs
            .mkdir(ROOT_FILE_ID, &b"Work".as_slice().into())
            .await
            .unwrap();
        let (fid, _) = fs
            .create(dir_id, &b"report.tmp".as_slice().into(), sattr3::default())
            .await
            .unwrap();

        // Out-of-order writes: write second half first, then first half
        let part_b = vec![0xBBu8; 4096];
        let part_a = vec![0xAAu8; 4096];
        fs.write(fid, 4096, &part_b).await.unwrap();
        fs.write(fid, 0, &part_a).await.unwrap();

        // Read-after-write while still staged
        let (raw, eof) = fs.read(fid, 4090, 12).await.unwrap();
        assert!(!eof);
        assert_eq!(&raw[..6], &[0xAA; 6]);
        assert_eq!(&raw[6..], &[0xBB; 6]);

        // Atomic rename before flush
        fs.rename(
            dir_id,
            &b"report.tmp".as_slice().into(),
            dir_id,
            &b"report.bin".as_slice().into(),
        )
        .await
        .unwrap();

        // Flush to mock Telegram (encrypted!)
        fs.flush_all().await;
        assert_eq!(mock.upload_count().await, 1);
        assert!(idx.read().await.get("/Work/report.bin").is_some());
        assert!(idx.read().await.get("/Work/report.tmp").is_none());

        // Clear RAM cache and verify full read back from encrypted mock Telegram
        let final_id = fs
            .lookup(dir_id, &b"report.bin".as_slice().into())
            .await
            .unwrap();
        assert_eq!(final_id, fid); // stable inode across rename!
        let (all_bytes, eof2) = fs.read(final_id, 0, 16384).await.unwrap();
        assert!(eof2);
        assert_eq!(all_bytes.len(), 8192);
        assert!(all_bytes[..4096].iter().all(|&b| b == 0xAA));
        assert!(all_bytes[4096..].iter().all(|&b| b == 0xBB));

        // Directory listing must NOT include `.DS_Store` or `._report.pdf`
        let root_listing = fs.readdir(ROOT_FILE_ID, 0, 100).await.unwrap();
        let names: Vec<String> = root_listing
            .entries
            .into_iter()
            .map(|e| String::from_utf8_lossy(e.name.as_ref()).to_string())
            .collect();
        assert_eq!(names, vec!["Work".to_string()]);
    }
}
