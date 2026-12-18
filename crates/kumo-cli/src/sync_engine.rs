use kumo_core::index::{
    ChatRef, FilePart, IndexDocument, IndexStore, base_of, key_of, norm, parent_of, tag_parte,
};
use kumo_core::sync::{
    FolderChannelEntry, PASTA_RAIZ, caminho_livre, categoria, chave_do_ref, folder_channel_by_id,
    folder_channel_for, folder_channels, known_imported_part_keys, mesclar_indices,
    migrar_categorias, nome_seguro, remove_folder_channel, set_folder_channel, set_sync_chat,
    sync_chats,
};
use kumo_tg::keychain::AppConfig;
use kumo_tg::storage::StorageBackend;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, RwLock};
use tracing::{info, warn};

fn checked_ids(ids: Vec<Option<i64>>, expected: usize) -> anyhow::Result<Vec<i64>> {
    let ids: Vec<_> = ids.into_iter().flatten().collect();
    anyhow::ensure!(
        ids.len() == expected
            && ids.iter().all(|id| *id > 0)
            && ids.iter().collect::<HashSet<_>>().len() == expected,
        "Incomplete or ambiguous Telegram forward"
    );
    Ok(ids)
}

const ESPERA_LEGENDA_MS: i64 = 10 * 60 * 1000;

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Default, Clone)]
pub struct SyncReport {
    pub remote_merged: bool,
    pub folder_files_imported: usize,
    pub chat_files_imported: usize,
    pub deleted_reconciled: usize,
    pub backed_up_msg_id: Option<i64>,
}

/// Coordinates 3-way index merging, pinned index backups, folder-channels, and chat media sync.
pub struct SyncEngine {
    data_dir: PathBuf,
    index: Arc<RwLock<IndexStore>>,
    storage: Arc<dyn StorageBackend>,
    config: Arc<RwLock<AppConfig>>,
    serial_lock: Mutex<()>,
}

impl SyncEngine {
    pub fn new(
        data_dir: PathBuf,
        index: Arc<RwLock<IndexStore>>,
        storage: Arc<dyn StorageBackend>,
        config: Arc<RwLock<AppConfig>>,
    ) -> Self {
        Self {
            data_dir,
            index,
            storage,
            config,
            serial_lock: Mutex::new(()),
        }
    }

    pub fn try_pause(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        self.serial_lock.try_lock().ok()
    }

    fn load_base(&self) -> anyhow::Result<Option<IndexDocument>> {
        let path = AppConfig::base_index_path(&self.data_dir);
        match std::fs::read(path) {
            Ok(raw) => Ok(Some(serde_json::from_slice(&raw)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn save_base(&self, doc: &IndexDocument) -> anyhow::Result<()> {
        let path = AppConfig::base_index_path(&self.data_dir);
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(doc)?)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }

    /// Pull remote pinned index from Telegram and 3-way merge with local index.
    pub async fn pull_and_merge(&self) -> anyhow::Result<bool> {
        let _guard = self.serial_lock.lock().await;
        self.pull_and_merge_locked().await
    }

    async fn pull_and_merge_locked(&self) -> anyhow::Result<bool> {
        let previous = self.config.read().await.last_backup_msg_id;
        let empty = {
            let idx = self.index.read().await;
            idx.rev == 0 && idx.meta.is_empty() && idx.list("/").is_empty()
        };
        // A saved backup ID can outlive a removed local index. Force a download
        // in that case instead of treating the empty tree as a mass deletion.
        let known_id = if empty { None } else { previous };
        let Some(remote) = self.storage.find_latest_index(known_id).await? else {
            anyhow::ensure!(
                !empty || previous.is_none(),
                "Missing local index and remote backup"
            );
            return Ok(false);
        };
        if remote.unchanged {
            return Ok(false);
        }
        let Some(remote_doc) = remote.document else {
            return Ok(false);
        };

        let local_doc = self.index.read().await.to_document();
        if empty {
            anyhow::ensure!(local_doc.rev == 0, "Index changed during initial download");
            let mut idx = self.index.write().await;
            anyhow::ensure!(idx.rev == local_doc.rev, "Index changed during restore");
            idx.from_document(remote_doc.clone());
            migrar_categorias(&mut idx);
            idx.save_now()?;
            self.save_base(&remote_doc)?;
            let mut cfg = self.config.write().await;
            cfg.last_backup_msg_id = Some(remote.msg_id);
            cfg.save(&self.data_dir)?;
            info!(
                "Restored index from Telegram (msg {}, {} files)",
                remote.msg_id,
                idx.stats().files
            );
            return Ok(true);
        }

        let base_doc = self.load_base()?;
        let merged = mesclar_indices(base_doc.as_ref(), Some(&local_doc), Some(&remote_doc));
        {
            let mut idx = self.index.write().await;
            anyhow::ensure!(idx.rev == local_doc.rev, "Index changed during merge");
            idx.from_document(merged.document);
            migrar_categorias(&mut idx);
            if !merged.equal_to_remote {
                idx.mark_changed();
            }
            idx.save_now()?;
        }
        self.save_base(&remote_doc)?;
        {
            let mut cfg = self.config.write().await;
            cfg.last_backup_msg_id = Some(remote.msg_id);
            cfg.save(&self.data_dir)?;
        }
        info!("Merged remote index (msg {})", remote.msg_id);
        Ok(true)
    }

    /// Merge any remote updates first, then upload & pin current index to Telegram.
    pub async fn backup_index(&self) -> anyhow::Result<i64> {
        let _guard = self.serial_lock.lock().await;
        self.backup_index_locked().await
    }

    async fn backup_index_locked(&self) -> anyhow::Result<i64> {
        self.pull_and_merge_locked().await?;
        let old_id = self.config.read().await.last_backup_msg_id;
        let doc = {
            let idx = self.index.read().await;
            idx.to_document()
        };
        let new_id = self.storage.backup_index(&doc).await?;
        self.save_base(&doc)?;
        {
            let mut cfg = self.config.write().await;
            cfg.last_backup_msg_id = Some(new_id);
            cfg.save(&self.data_dir)?;
        }
        if let Some(old) = old_id
            && old != new_id
        {
            let _ = self.storage.delete_messages(&[old], None).await;
        }
        info!(
            "Backed up index rev {} to Telegram (msg {})",
            doc.rev, new_id
        );
        Ok(new_id)
    }

    /// Returns all top-level user directories in the index that do not yet have an active folder channel.
    pub async fn unmapped_root_folders(&self) -> Vec<String> {
        let idx = self.index.read().await;
        let mut out = Vec::new();
        for node in idx.list("/") {
            if !node.is_dir() {
                continue;
            }
            if key_of(&node.path) == key_of(PASTA_RAIZ) {
                continue;
            }
            let mapped = folder_channel_for(&idx, &node.path).is_some_and(|e| !e.is_off());
            if !mapped {
                out.push(node.path.clone());
            }
        }
        out
    }

    /// Ensures active folder channels are linked into the Telegram Community and disabled ones are unlinked.
    pub async fn sync_community_links(&self) {
        let mapped = { folder_channels(&*self.index.read().await) };
        for entry in mapped.into_values() {
            if entry.is_off() {
                if let Err(e) = self
                    .storage
                    .unlink_channel_from_community(&entry.channel_ref)
                    .await
                {
                    warn!(
                        "Failed to unlink disabled folder channel '{}' from community: {e}",
                        entry.title
                    );
                }
                continue;
            }
            if let Err(e) = self
                .storage
                .link_channel_to_community(&entry.channel_ref)
                .await
            {
                warn!(
                    "Failed to link folder channel '{}' into community: {e}",
                    entry.title
                );
            }
        }
    }

    pub fn rebuild_targets(idx: &IndexStore) -> Vec<String> {
        let reserved = key_of(PASTA_RAIZ);
        idx.list("/")
            .into_iter()
            .filter(|n| n.is_dir() && key_of(&n.path) != reserved)
            .filter(|n| {
                folder_channel_for(idx, &n.path).is_none_or(|e| !e.is_off() && !e.is_deleted())
            })
            .map(|n| n.path.clone())
            .collect()
    }

    // Keep unfinished copies out of automatic channel discovery, including after a crash.
    fn pending_copies(&self) -> anyhow::Result<HashSet<String>> {
        match std::fs::read(self.data_dir.join("rebuild-pending.json")) {
            Ok(raw) => Ok(serde_json::from_slice(&raw)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashSet::new()),
            Err(e) => Err(e.into()),
        }
    }

    fn save_pending_copies(&self, ids: &HashSet<String>) -> anyhow::Result<()> {
        let path = self.data_dir.join("rebuild-pending.json");
        if ids.is_empty() {
            if path.try_exists()? {
                std::fs::remove_file(path)?;
            }
        } else {
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec(ids)?)?;
            std::fs::rename(tmp, path)?;
        }
        Ok(())
    }

    /// Build a separate index while Telegram copies the files. A failed transfer must
    /// leave the live mapping and every original message intact.
    pub async fn rebuild_folder_channels(&self) -> anyhow::Result<Vec<(String, String)>> {
        let _guard = self.serial_lock.lock().await;
        self.pull_and_merge_locked().await?;
        let mut candidate = self.index.read().await.clone();
        let initial_rev = candidate.rev;
        let targets = Self::rebuild_targets(&candidate);
        if targets.is_empty() {
            return Ok(Vec::new());
        }

        let mut files = HashMap::<String, Vec<String>>::new();
        for n in candidate.all_nodes().filter(|n| n.is_file()) {
            if let Some(top) = kumo_core::sync::root_folder_of(&n.path) {
                files.entry(key_of(&top)).or_default().push(n.path.clone());
            }
        }

        let mut pending = self.pending_copies()?;
        let mut rebuilt = Vec::new();
        for top in targets {
            let key = key_of(&top);
            let title = base_of(&top);
            let old = folder_channel_for(&candidate, &top);
            let new_ref = self.storage.create_folder_channel(&title).await?;
            let id = new_ref
                .id
                .clone()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| anyhow::anyhow!("Missing new channel ID for {top}"))?;
            pending.insert(id.clone());
            self.save_pending_copies(&pending)?;
            let mut groups = HashMap::<Option<ChatRef>, Vec<(String, usize, i64)>>::new();
            for path in files.remove(&key).unwrap_or_default() {
                let node = candidate
                    .get(&path)
                    .ok_or_else(|| anyhow::anyhow!("Missing {path}"))?;
                for (i, part) in node.file_parts().iter().enumerate() {
                    groups.entry(part.chat.clone()).or_default().push((
                        path.clone(),
                        i,
                        part.msg_id,
                    ));
                }
            }
            for (source, items) in groups {
                for batch in items.chunks(100) {
                    let ids: Vec<_> = batch.iter().map(|item| item.2).collect();
                    let forwarded = self
                        .storage
                        .forward_messages(source.as_ref(), &ids, &new_ref)
                        .await?;
                    let new_ids = checked_ids(forwarded, ids.len())?;
                    let exists = self
                        .storage
                        .messages_exist(Some(&new_ref), &new_ids)
                        .await?;
                    anyhow::ensure!(
                        exists.len() == ids.len() && exists.iter().all(|ok| *ok),
                        "Could not verify copied media for {top} in channel {id}"
                    );
                    for ((path, i, _), msg_id) in batch.iter().zip(new_ids) {
                        let part = candidate
                            .get_mut(path)
                            .and_then(|n| n.parts.as_mut())
                            .and_then(|parts| parts.get_mut(*i))
                            .ok_or_else(|| anyhow::anyhow!("Missing part of {path}"))?;
                        part.chat = Some(new_ref.clone());
                        part.msg_id = msg_id;
                        part.dono = Some(true);
                    }
                }
            }
            if let Some(old_id) = old.and_then(|e| e.channel_ref.id) {
                anyhow::ensure!(old_id != id, "Channel did not change for {top}");
                let retired = candidate
                    .meta
                    .entry("retiredChannels")
                    .or_insert_with(|| serde_json::json!({}));
                retired
                    .as_object_mut()
                    .ok_or_else(|| anyhow::anyhow!("Invalid retiredChannels"))?
                    .insert(old_id, serde_json::Value::Bool(true));
            }
            let entry = FolderChannelEntry {
                path: top.clone(),
                title,
                channel_ref: new_ref,
                last_id: 0,
                at: now_millis(),
                off: None,
                apagado: None,
            };
            set_folder_channel(&mut candidate, &key, &entry);
            rebuilt.push((top, id));
        }

        {
            let mut idx = self.index.write().await;
            anyhow::ensure!(
                idx.rev == initial_rev,
                "Index changed during rebuild. Original mappings retained"
            );
            candidate.save_now()?;
            *idx = candidate;
        }
        for (_, id) in &rebuilt {
            pending.remove(id);
        }
        if let Err(e) = self.save_pending_copies(&pending) {
            warn!("Could not clear completed channel IDs: {e}");
        }
        self.backup_index_locked().await.map_err(|e| anyhow::anyhow!(
            "Folder mappings saved locally. Backup failed, retry with 'backup' instead of rebuilding: {e}"
        ))?;
        Ok(rebuilt)
    }

    /// Fast realtime relocation pass: create pending folder channels, forward files moved between
    /// folders (or back to `/`) into their target channel, delete old copies, and update index.
    pub async fn sync_relocations(&self, pending_folders: Vec<String>) -> anyhow::Result<bool> {
        let _guard = self.serial_lock.lock().await;
        let rev_before = self.index.read().await.rev;

        for top in pending_folders {
            if let Err(e) = self.ensure_and_relocate_folder(&top).await {
                warn!("Realtime folder relocation failed for {top}: {e}");
            }
        }
        if let Err(e) = self.relocate_root_files_to_main().await {
            warn!("Realtime root relocation failed: {e}");
        }

        let rev_after = self.index.read().await.rev;
        if rev_after != rev_before {
            {
                let idx = self.index.read().await;
                idx.save_now()?;
            }
            self.backup_index_locked().await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Full sync cycle: pull remote index, sync folder-channels (create/detect/import/reconcile),
    /// sync enabled Telegram chats (`/Telegram/<Chat>`), and back up index if changed.
    pub async fn full_sync(&self, pending_folders: Vec<String>) -> anyhow::Result<SyncReport> {
        let _guard = self.serial_lock.lock().await;
        let mut report = SyncReport::default();
        let rev_before = self.index.read().await.rev;

        if self.pull_and_merge_locked().await? {
            report.remote_merged = true;
        }

        // 1. Create channels for pending root folders & relocate files between channels (deleting old copies)
        for top in pending_folders {
            if let Err(e) = self.ensure_and_relocate_folder(&top).await {
                warn!("Folder channel creation/relocation failed for {top}: {e}");
            }
        }
        if let Err(e) = self.relocate_root_files_to_main().await {
            warn!("Root file relocation failed: {e}");
        }

        // 2. Detect private channels created/renamed/deleted on mobile
        if let Err(e) = self.detect_private_channels().await {
            warn!("Private channel detection failed: {e}");
        }

        // 3. Import new messages posted directly into main channel or folder channels (e.g. from phone)
        match self.import_main_channel_messages().await {
            Ok(n) => report.folder_files_imported += n,
            Err(e) => warn!("Main channel import failed: {e}"),
        }
        match self.import_folder_channel_messages().await {
            Ok(n) => report.folder_files_imported += n,
            Err(e) => warn!("Folder channel import failed: {e}"),
        }

        // 4. Reconcile messages deleted directly on Telegram
        match self.reconcile_deleted_messages().await {
            Ok(n) => report.deleted_reconciled = n,
            Err(e) => warn!("Message deletion reconciliation failed: {e}"),
        }

        // 5. Import media from enabled chats into `/Telegram/<Chat>/<Category>/`
        match self.import_selected_chats().await {
            Ok(n) => report.chat_files_imported = n,
            Err(e) => warn!("Chat media sync failed: {e}"),
        }

        let rev_after = self.index.read().await.rev;
        if rev_after != rev_before {
            {
                let idx = self.index.read().await;
                idx.save_now()?;
            }
            match self.backup_index_locked().await {
                Ok(id) => report.backed_up_msg_id = Some(id),
                Err(e) => warn!("Post-sync index backup failed: {e}"),
            }
        }

        Ok(report)
    }

    async fn ensure_and_relocate_folder(&self, top: &str) -> anyhow::Result<()> {
        let (is_dir, existing) = {
            let idx = self.index.read().await;
            let dir = idx.get(top).is_some_and(|n| n.is_dir());
            let ent = folder_channel_for(&idx, top);
            (dir, ent)
        };
        if !is_dir {
            return Ok(());
        }

        let channel_ref = match existing {
            Some(ref e) if !e.is_off() => {
                let _ = self.storage.link_channel_to_community(&e.channel_ref).await;
                e.channel_ref.clone()
            }
            Some(mut e) => {
                e.off = Some(false);
                e.last_id = 0;
                e.at = now_millis();
                let cref = e.channel_ref.clone();
                let _ = self.storage.link_channel_to_community(&cref).await;
                let mut idx = self.index.write().await;
                set_folder_channel(&mut idx, &key_of(top), &e);
                cref
            }
            None => {
                let title = base_of(top);
                let cref = self.storage.create_folder_channel(&title).await?;
                let entry = FolderChannelEntry {
                    path: top.to_string(),
                    title: title.clone(),
                    channel_ref: cref.clone(),
                    last_id: 0,
                    at: now_millis(),
                    off: None,
                    apagado: None,
                };
                let mut idx = self.index.write().await;
                set_folder_channel(&mut idx, &key_of(top), &entry);
                info!("Created private channel '{title}' for folder {top}");
                cref
            }
        };

        // Forward any files in `top` still stored in main channel or another channel into `channel_ref`
        let to_move: Vec<(String, usize, FilePart)> = {
            let idx = self.index.read().await;
            let prefix = format!("{}/", key_of(top));
            let mut items = Vec::new();
            for n in idx.all_nodes() {
                if !n.is_file() || !key_of(&n.path).starts_with(&prefix) {
                    continue;
                }
                for (i, pt) in n.file_parts().iter().enumerate() {
                    let already_there = pt
                        .chat
                        .as_ref()
                        .is_some_and(|c| c.kind == "channel" && c.id == channel_ref.id);
                    if !already_there {
                        items.push((n.path.clone(), i, pt.clone()));
                    }
                }
            }
            items
        };

        let mut by_source: HashMap<Option<ChatRef>, Vec<(String, usize, FilePart)>> =
            HashMap::new();
        for item in to_move {
            by_source.entry(item.2.chat.clone()).or_default().push(item);
        }

        for (src_ref, batch_all) in by_source {
            for batch in batch_all.chunks(100) {
                let ids: Vec<i64> = batch.iter().map(|x| x.2.msg_id).collect();
                let new_ids = self
                    .storage
                    .forward_messages(src_ref.as_ref(), &ids, &channel_ref)
                    .await?;
                let new_ids = checked_ids(new_ids, batch.len())?;
                let mut old_parts = Vec::new();
                let mut new_captions = Vec::new();
                let mut changed = false;
                {
                    let mut idx = self.index.write().await;
                    for ((path, part_idx, old_part), new_id) in batch.iter().zip(new_ids) {
                        if let Some(node) = idx.get_mut(path)
                            && let Some(parts) = node.parts.as_mut()
                        {
                            let total_parts = parts.len();
                            if let Some(slot) = parts.get_mut(*part_idx).filter(|p| *p == old_part)
                            {
                                changed = true;
                                slot.msg_id = new_id;
                                slot.chat = Some(channel_ref.clone());
                                slot.dono = Some(true);
                                if slot.cx.is_none() {
                                    let cap = if total_parts > 1 {
                                        format!(
                                            "📁 {} (part {}/{})",
                                            path,
                                            part_idx + 1,
                                            total_parts
                                        )
                                    } else {
                                        format!("📁 {path}")
                                    };
                                    new_captions.push((new_id, cap));
                                }
                                if old_part.chat.is_none() || old_part.dono.unwrap_or(false) {
                                    old_parts.push(old_part.clone());
                                }
                            }
                        }
                    }
                    if changed {
                        idx.mark_changed();
                        idx.save_now()?;
                    }
                }
                for (new_id, cap) in new_captions {
                    let _ = self
                        .storage
                        .edit_caption(Some(&channel_ref), new_id, &cap)
                        .await;
                }
                self.delete_orphans(&old_parts).await;
            }
        }
        Ok(())
    }

    /// Move files relocated out of folder-channels back to `/` into the main Kumo channel and delete old copies.
    async fn relocate_root_files_to_main(&self) -> anyhow::Result<()> {
        let to_move: Vec<(String, usize, FilePart)> = {
            let idx = self.index.read().await;
            let mut items = Vec::new();
            let reserved = format!("{}/", key_of(PASTA_RAIZ));
            for n in idx.all_nodes() {
                if !n.is_file() {
                    continue;
                }
                if key_of(&n.path).starts_with(&reserved) {
                    continue;
                }
                let in_mapped_folder = kumo_core::sync::root_folder_of(&n.path)
                    .and_then(|top| folder_channel_for(&idx, &top))
                    .is_some_and(|e| !e.is_off());
                if in_mapped_folder {
                    continue;
                }
                for (i, pt) in n.file_parts().iter().enumerate() {
                    if pt.chat.is_some() {
                        items.push((n.path.clone(), i, pt.clone()));
                    }
                }
            }
            items
        };

        let mut by_source: HashMap<ChatRef, Vec<(String, usize, FilePart)>> = HashMap::new();
        for item in to_move {
            if let Some(ch) = item.2.chat.clone() {
                by_source.entry(ch).or_default().push(item);
            }
        }

        for (src_ref, batch_all) in by_source {
            for batch in batch_all.chunks(100) {
                let ids: Vec<i64> = batch.iter().map(|x| x.2.msg_id).collect();
                let new_ids = self.storage.forward_to_main(&src_ref, &ids).await?;
                let new_ids = checked_ids(new_ids, batch.len())?;
                let mut old_parts = Vec::new();
                let mut new_captions = Vec::new();
                let mut changed = false;
                {
                    let mut idx = self.index.write().await;
                    for ((path, part_idx, old_part), new_id) in batch.iter().zip(new_ids) {
                        if let Some(node) = idx.get_mut(path)
                            && let Some(parts) = node.parts.as_mut()
                        {
                            let total_parts = parts.len();
                            if let Some(slot) = parts.get_mut(*part_idx).filter(|p| *p == old_part)
                            {
                                changed = true;
                                slot.msg_id = new_id;
                                slot.chat = None;
                                slot.dono = Some(true);
                                if slot.cx.is_none() {
                                    let cap = if total_parts > 1 {
                                        format!(
                                            "📁 {} (part {}/{})",
                                            path,
                                            part_idx + 1,
                                            total_parts
                                        )
                                    } else {
                                        format!("📁 {path}")
                                    };
                                    new_captions.push((new_id, cap));
                                }
                                if old_part.dono.unwrap_or(false) {
                                    old_parts.push(old_part.clone());
                                }
                            }
                        }
                    }
                    if changed {
                        idx.mark_changed();
                        idx.save_now()?;
                    }
                }
                for (new_id, cap) in new_captions {
                    let _ = self.storage.edit_caption(None, new_id, &cap).await;
                }
                self.delete_orphans(&old_parts).await;
            }
        }
        Ok(())
    }

    /// Import media/documents posted directly into the main Kumo channel from phone/desktop Telegram.
    async fn import_main_channel_messages(&self) -> anyhow::Result<usize> {
        let last_seen = self
            .config
            .read()
            .await
            .last_backup_msg_id
            .unwrap_or(0)
            .saturating_sub(200)
            .max(0);
        let msgs = self.storage.scan_main_channel_media(last_seen).await?;
        if msgs.is_empty() {
            return Ok(0);
        }

        let mut known_tags: HashSet<String> = { self.index.read().await.used_tags() };
        let mut imported = 0usize;
        let mut idx = self.index.write().await;

        for m in msgs {
            let tag = format!("tdc:{}", m.msg_id);
            if known_tags.contains(&tag) {
                continue;
            }
            if m.name == kumo_tg::storage::INDEX_FILE_NAME
                || m.caption.contains(kumo_tg::storage::CHANNEL_MARK)
                || m.caption.starts_with("🔒 ")
            {
                continue;
            }

            let mut dest = format!(
                "/{}",
                nome_seguro(&m.name, Some(&format!("file_{}", m.msg_id)))
            );
            if let Some(rest) = m.caption.strip_prefix("📁 ") {
                let candidate = norm(rest.split(" (part ").next().unwrap_or(rest).trim());
                if candidate != "/" {
                    dest = candidate;
                }
            }

            if idx.get(&dest).is_some() {
                dest = caminho_livre(&idx, &dest);
            }
            let parent = parent_of(&dest);
            if parent != "/" {
                let _ = idx.mkdirp(&parent, true);
            }
            let part = FilePart {
                msg_id: m.msg_id,
                size: m.size,
                cx: None,
                chat: None,
                dono: Some(true),
                thumb: m.thumb,
            };
            if idx
                .put_file(&dest, m.size, vec![part], Some(m.date_sec * 1000))
                .is_ok()
            {
                known_tags.insert(tag);
                imported += 1;
            }
        }
        Ok(imported)
    }

    async fn detect_private_channels(&self) -> anyhow::Result<()> {
        let pending = self.pending_copies()?;
        let channels = self.storage.list_my_private_channels().await?;
        let mut seen_ids = HashSet::new();

        for ch in channels {
            seen_ids.insert(ch.id.clone());
            let mut idx = self.index.write().await;
            if idx
                .meta
                .get("retiredChannels")
                .and_then(|m| m.get(&ch.id))
                .is_some()
            {
                continue;
            }
            if let Some((old_key, mut entry)) = folder_channel_by_id(&idx, &ch.id) {
                if entry.is_off() || entry.title == ch.title {
                    continue;
                }
                let new_path = format!("/{}", nome_seguro(&ch.title, Some("Channel")));
                if key_of(&new_path) != key_of(&entry.path)
                    && idx.get(&new_path).is_none()
                    && idx.get(&entry.path).is_some()
                    && idx.move_entry(&entry.path, &new_path, false).is_ok()
                {
                    remove_folder_channel(&mut idx, &old_key);
                    info!(
                        "Channel renamed on Telegram: {} -> {}",
                        entry.path, new_path
                    );
                    entry.path = new_path.clone();
                }
                entry.title = ch.title;
                entry.at = now_millis();
                set_folder_channel(&mut idx, &key_of(&entry.path), &entry);
                continue;
            }

            if pending.contains(&ch.id) {
                continue;
            }

            // Skip if already synced under `/Telegram/<Chat>`
            let synced = sync_chats(&idx);
            let chat_key = format!("c{}", ch.id);
            if synced.get(&chat_key).is_some_and(|c| c.on) {
                continue;
            }

            let mut p = format!("/{}", nome_seguro(&ch.title, Some("Channel")));
            if idx.get(&p).is_some_and(|n| !n.is_dir()) {
                continue;
            }
            if folder_channel_for(&idx, &p).is_some_and(|e| !e.is_off()) {
                p = format!("{p} (channel)");
                if idx.get(&p).is_some() || folder_channel_for(&idx, &p).is_some() {
                    continue;
                }
            }
            if let Ok(dir_node) = idx.mkdirp(&p, true) {
                let entry = FolderChannelEntry {
                    path: dir_node.path.clone(),
                    title: ch.title.clone(),
                    channel_ref: ChatRef::channel(ch.id, ch.hash),
                    last_id: 0,
                    at: now_millis(),
                    off: None,
                    apagado: None,
                };
                set_folder_channel(&mut idx, &key_of(&dir_node.path), &entry);
                info!(
                    "Private channel '{}' mapped to folder {}",
                    ch.title, dir_node.path
                );
            }
        }

        // Check if any mapped folder channel was deleted on Telegram
        let mapped = { folder_channels(&*self.index.read().await) };
        for (k, entry) in mapped {
            let Some(cid) = entry.channel_ref.id.as_deref() else {
                continue;
            };
            if seen_ids.contains(cid) {
                continue;
            }
            if self.storage.channel_exists(&entry.channel_ref).await? {
                continue;
            }
            let mut idx = self.index.write().await;
            if idx.get(&entry.path).is_some() {
                let _ = idx.remove(&entry.path);
            }
            remove_folder_channel(&mut idx, &k);
            info!("Deleted channel '{}' removed from drive", entry.title);
        }
        Ok(())
    }

    async fn import_folder_channel_messages(&self) -> anyhow::Result<usize> {
        let entries: Vec<(String, FolderChannelEntry)> = {
            folder_channels(&*self.index.read().await)
                .into_iter()
                .filter(|(_, e)| !e.is_off())
                .collect()
        };
        let mut known_tags: HashSet<String> = { self.index.read().await.used_tags() };
        let mut imported_total = 0usize;

        for (k, mut entry) in entries {
            let msgs = self
                .storage
                .scan_channel_media(&entry.channel_ref, entry.last_id)
                .await?;
            if msgs.is_empty() {
                continue;
            }

            let ck = entry.channel_ref.ref_key();
            let mut max_id = entry.last_id;
            let mut min_deferred = i64::MAX;
            let now = now_millis();

            let mut idx = self.index.write().await;
            if idx.get(&entry.path).is_none() {
                let _ = idx.mkdirp(&entry.path, true);
            }

            for m in msgs {
                max_id = max_id.max(m.msg_id);
                let tag = format!("{ck}:{}", m.msg_id);
                if known_tags.contains(&tag) {
                    continue;
                }
                if m.caption.starts_with("🔒 ") {
                    continue;
                }

                let mut dest = format!(
                    "{}/{}",
                    entry.path,
                    nome_seguro(&m.name, Some(&format!("file_{}", m.msg_id)))
                );

                if let Some(rest) = m.caption.strip_prefix("📁 ") {
                    if rest.contains("(parte ") || rest.contains("(part ") {
                        continue;
                    }
                    if now - m.date_sec * 1000 < ESPERA_LEGENDA_MS {
                        min_deferred = min_deferred.min(m.msg_id);
                        continue;
                    }
                    let orig = norm(rest.trim());
                    let rel_parts: Vec<String> = orig
                        .split('/')
                        .skip(2)
                        .filter(|s| !s.is_empty())
                        .map(|s| nome_seguro(s, None))
                        .collect();
                    if !rel_parts.is_empty() {
                        dest = format!("{}/{}", entry.path, rel_parts.join("/"));
                    }
                }

                let dir = parent_of(&dest);
                if idx.get(&dir).is_some_and(|n| !n.is_dir()) {
                    continue;
                }
                let _ = idx.mkdirp(&dir, true);
                let free_path = caminho_livre(&idx, &dest);
                let mtime = if m.date_sec > 0 {
                    m.date_sec * 1000
                } else {
                    now
                };
                if idx.tombstone_at(&free_path) >= mtime {
                    known_tags.insert(tag);
                    continue;
                }

                let part = FilePart {
                    msg_id: m.msg_id,
                    size: m.size,
                    chat: Some(entry.channel_ref.clone()),
                    dono: Some(true),
                    cx: None,
                    thumb: m.thumb,
                };
                if idx
                    .put_file(&free_path, m.size, vec![part], Some(mtime))
                    .is_ok()
                {
                    known_tags.insert(tag);
                    imported_total += 1;
                }
            }

            if min_deferred != i64::MAX {
                max_id = entry.last_id.max(max_id.min(min_deferred - 1));
            }
            if max_id != entry.last_id {
                entry.last_id = max_id;
                set_folder_channel(&mut idx, &k, &entry);
            }
        }
        Ok(imported_total)
    }

    async fn reconcile_deleted_messages(&self) -> anyhow::Result<usize> {
        let mut removed_count = 0usize;

        // Group the snapshot once, instead of scanning the whole tree per channel.
        let groups = {
            let idx = self.index.read().await;
            let folders = folder_channels(&idx);
            let mut groups = HashMap::<Option<ChatRef>, Vec<(String, i64)>>::new();
            for n in idx.all_nodes().filter(|n| n.is_file()) {
                let folder = kumo_core::sync::root_folder_of(&n.path)
                    .and_then(|p| folders.get(&key_of(&p)))
                    .filter(|e| !e.is_off());
                for pt in n.file_parts() {
                    if let Some(chat) = &pt.chat
                        && !folder.is_some_and(|e| e.channel_ref.ref_key() == chat.ref_key())
                    {
                        continue;
                    }
                    groups
                        .entry(pt.chat.clone())
                        .or_default()
                        .push((n.path.clone(), pt.msg_id));
                }
            }
            groups
        };

        let mut missing = Vec::new();
        for (chat, items) in groups {
            for batch in items.chunks(100) {
                let ids: Vec<_> = batch.iter().map(|x| x.1).collect();
                let exists = self.storage.messages_exist(chat.as_ref(), &ids).await?;
                anyhow::ensure!(exists.len() == ids.len(), "Incomplete Telegram media check");
                for ((path, id), ok) in batch.iter().zip(exists) {
                    if !ok {
                        missing.push((path.clone(), chat.clone(), *id));
                    }
                }
            }
        }

        if !missing.is_empty() {
            let mut idx = self.index.write().await;
            for (path, chat, id) in missing {
                // A concurrent write may have replaced the file during the network call.
                if idx.get(&path).is_some_and(|n| {
                    n.file_parts()
                        .iter()
                        .any(|p| p.msg_id == id && p.chat == chat)
                }) && idx.remove(&path).is_ok()
                {
                    removed_count += 1;
                }
            }
        }

        Ok(removed_count)
    }

    async fn import_selected_chats(&self) -> anyhow::Result<usize> {
        let enabled: Vec<_> = {
            sync_chats(&*self.index.read().await)
                .into_values()
                .filter(|c| c.on)
                .collect()
        };
        if enabled.is_empty() {
            return Ok(0);
        }

        let mut known = { known_imported_part_keys(&*self.index.read().await) };
        let mut total = 0usize;

        for mut chat in enabled {
            let folder = format!("{PASTA_RAIZ}/{}", nome_seguro(&chat.title, Some("Chat")));
            let ck = chave_do_ref(&chat.chat_ref);
            let media = self
                .storage
                .scan_chat_media(&chat.chat_ref, chat.last_id)
                .await?;
            let mut max_id = chat.last_id;
            let now = now_millis();

            let mut idx = self.index.write().await;
            for m in media {
                max_id = max_id.max(m.msg_id);
                let key = format!("{ck}:{}", m.msg_id);
                if known.contains(&key) {
                    continue;
                }
                let cat = categoria(&m.name, Some(&m.mime));
                let dir = format!("{folder}/{cat}");
                let _ = idx.mkdirp(&dir, true);
                let raw_path = format!(
                    "{dir}/{}",
                    nome_seguro(&m.name, Some(&format!("file_{}", m.msg_id)))
                );
                let free_path = caminho_livre(&idx, &raw_path);
                let mtime = if m.date_sec > 0 {
                    m.date_sec * 1000
                } else {
                    now
                };
                if idx.tombstone_at(&free_path) >= mtime {
                    known.insert(key);
                    continue;
                }
                let part = FilePart {
                    msg_id: m.msg_id,
                    size: m.size,
                    chat: Some(chat.chat_ref.clone()),
                    dono: None,
                    cx: None,
                    thumb: m.thumb,
                };
                if idx
                    .put_file(&free_path, m.size, vec![part], Some(mtime))
                    .is_ok()
                {
                    known.insert(key);
                    total += 1;
                }
            }
            chat.last_id = max_id;
            chat.sinc = Some(now);
            set_sync_chat(&mut idx, &chat);
        }
        Ok(total)
    }

    /// Delete messages no longer referenced by any file node in the index.
    pub async fn delete_orphans(&self, parts: &[FilePart]) {
        if parts.is_empty() {
            return;
        }
        let used = { self.index.read().await.used_tags() };
        let mut by_chan: HashMap<Option<ChatRef>, Vec<i64>> = HashMap::new();
        for pt in parts {
            if pt.chat.is_some() && !pt.dono.unwrap_or(false) {
                continue;
            }
            if used.contains(&tag_parte(pt)) {
                continue;
            }
            by_chan.entry(pt.chat.clone()).or_default().push(pt.msg_id);
        }
        for (ch, ids) in by_chan {
            let _ = self.storage.delete_messages(&ids, ch.as_ref()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kumo_tg::storage::InMemoryStorage;

    #[test]
    fn refuses_ambiguous_forward_ids() {
        assert!(checked_ids(vec![None, Some(1)], 2).is_err());
        assert!(checked_ids(vec![Some(1), Some(1)], 2).is_err());
        assert!(checked_ids(vec![Some(1)], 2).is_err());
        assert!(checked_ids(vec![Some(0)], 1).is_err());
    }

    async fn folder_fixture(dir: &std::path::Path) -> (SyncEngine, Arc<InMemoryStorage>, ChatRef) {
        let storage = Arc::new(InMemoryStorage::new());
        let old = storage.create_folder_channel("Docs").await.unwrap();
        let mut idx = IndexStore::new(AppConfig::index_path(dir));
        idx.mkdirp("/Docs/Nested", true).unwrap();
        idx.mkdirp("/Telegram", true).unwrap();
        let entry = FolderChannelEntry {
            path: "/Docs".into(),
            title: "Docs".into(),
            channel_ref: old.clone(),
            last_id: 0,
            at: 1,
            off: None,
            apagado: None,
        };
        set_folder_channel(&mut idx, "/docs", &entry);
        let parts = storage
            .upload_bytes("/Docs/Nested/item", b"data", Some(&old), false)
            .await
            .unwrap();
        idx.put_file("/Docs/Nested/item", 4, parts, None).unwrap();
        idx.save_now().unwrap();
        let engine = SyncEngine::new(
            dir.into(),
            Arc::new(RwLock::new(idx)),
            storage.clone(),
            Arc::new(RwLock::new(AppConfig::default())),
        );
        (engine, storage, old)
    }

    #[tokio::test]
    async fn restores_missing_index_despite_known_backup_and_existing_base() {
        let tmp = tempfile::tempdir().unwrap();
        let (engine, _, _) = folder_fixture(tmp.path()).await;
        engine.backup_index().await.unwrap();
        std::fs::remove_file(AppConfig::index_path(tmp.path())).unwrap();
        engine.index.write().await.reset();
        assert!(engine.pull_and_merge().await.unwrap());
        assert_eq!(engine.index.read().await.stats().files, 1);
    }

    #[tokio::test]
    async fn partial_forward_leaves_original_mapping_and_messages_intact() {
        let tmp = tempfile::tempdir().unwrap();
        let (engine, storage, old) = folder_fixture(tmp.path()).await;
        let mut idx = engine.index.write().await;
        let mut missing = idx.get("/Docs/Nested/item").unwrap().file_parts()[0].clone();
        missing.msg_id = 9999;
        idx.put_file("/Docs/missing", 4, vec![missing], None)
            .unwrap();
        idx.save_now().unwrap();
        let before = idx.to_document_at(0);
        drop(idx);
        assert!(engine.rebuild_folder_channels().await.is_err());
        engine.detect_private_channels().await.unwrap();
        let idx = engine.index.read().await;
        assert_eq!(idx.to_document_at(0), before);
        let mut disk = IndexStore::new(AppConfig::index_path(tmp.path()));
        disk.load().unwrap();
        assert_eq!(folder_channel_for(&disk, "/Docs").unwrap().channel_ref, old);
        let parts = disk.get("/Docs/Nested/item").unwrap().file_parts();
        assert_eq!(storage.read_range(parts, 0, 4).await.unwrap(), b"data");
        assert!(storage.find_latest_index(None).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn rebuild_preserves_originals_and_does_not_import_retired_channels() {
        let tmp = tempfile::tempdir().unwrap();
        let (engine, storage, old) = folder_fixture(tmp.path()).await;
        let path = "/Docs/Nested/item";
        let original = engine
            .index
            .read()
            .await
            .get(path)
            .unwrap()
            .file_parts()
            .to_vec();
        let rebuilt = engine.rebuild_folder_channels().await.unwrap();
        assert_eq!(rebuilt.len(), 1);
        assert!(engine.pending_copies().unwrap().is_empty());
        assert_eq!(rebuilt[0].0, "/Docs");
        assert_ne!(Some(&rebuilt[0].1), old.id.as_ref());
        engine.detect_private_channels().await.unwrap();
        let idx = engine.index.read().await;
        assert_eq!(folder_channels(&idx).len(), 1);
        assert_eq!(idx.stats().files, 1);
        let parts = idx.get(path).unwrap().file_parts();
        assert_ne!(parts, original);
        assert_eq!(storage.read_range(&original, 0, 4).await.unwrap(), b"data");
        assert_eq!(storage.read_range(parts, 0, 4).await.unwrap(), b"data");
        let remote = storage
            .find_latest_index(None)
            .await
            .unwrap()
            .unwrap()
            .document
            .unwrap();
        assert_eq!(remote.rev, idx.rev);
        assert_eq!(remote.meta, idx.meta);
        assert_eq!(remote.nodes, idx.to_document().nodes);
    }

    #[tokio::test]
    async fn relocation_keeps_messages_shared_by_another_file() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = Arc::new(InMemoryStorage::new());
        let mut idx = IndexStore::new(AppConfig::index_path(tmp.path()));
        let parts = storage
            .upload_bytes("/keep", b"hello", None, false)
            .await
            .unwrap();
        idx.put_file("/keep", 5, parts.clone(), None).unwrap();
        idx.mkdir("/Docs").unwrap();
        idx.copy_entry("/keep", "/Docs/copy", false).unwrap();
        let engine = SyncEngine::new(
            tmp.path().into(),
            Arc::new(RwLock::new(idx)),
            storage.clone(),
            Arc::new(RwLock::new(AppConfig::default())),
        );
        engine.ensure_and_relocate_folder("/Docs").await.unwrap();
        assert_eq!(storage.read_range(&parts, 0, 5).await.unwrap(), b"hello");
        assert_eq!(storage.message_count().await, 2);
    }

    #[tokio::test]
    async fn full_sync_merges_remote_and_relocates_folder_channel() {
        let tmp = tempfile::tempdir().unwrap();
        let storage_mock = Arc::new(InMemoryStorage::new());
        let storage: Arc<dyn StorageBackend> = storage_mock.clone();

        // Machine A creates initial index with /Photos/img.jpg in main channel and backs it up
        let mut idx_a = IndexStore::new(AppConfig::index_path(tmp.path()));
        idx_a.mkdirp("/Photos", true).unwrap();
        let parts_a = storage
            .upload_bytes("/Photos/img.jpg", b"jpeg-bytes", None, false)
            .await
            .unwrap();
        idx_a
            .put_file("/Photos/img.jpg", 10, parts_a, Some(1000))
            .unwrap();
        idx_a.save_now().unwrap();

        let idx_arc = Arc::new(RwLock::new(idx_a));
        let cfg_arc = Arc::new(RwLock::new(AppConfig::default()));
        let engine = SyncEngine::new(
            tmp.path().to_path_buf(),
            idx_arc.clone(),
            storage.clone(),
            cfg_arc.clone(),
        );
        let first_backup = engine.backup_index().await.unwrap();
        assert!(first_backup > 0);

        // Machine B adds /Notes/todo.txt remotely and uploads a newer backup
        let mut remote_doc = idx_arc.read().await.to_document();
        let parts_b = storage
            .upload_bytes("/Notes/todo.txt", b"buy milk", None, false)
            .await
            .unwrap();
        let mut idx_b = IndexStore::new_in_memory();
        idx_b.from_document(remote_doc);
        idx_b.mkdirp("/Notes", true).unwrap();
        idx_b
            .put_file("/Notes/todo.txt", 8, parts_b, Some(2000))
            .unwrap();
        remote_doc = idx_b.to_document();
        storage.backup_index(&remote_doc).await.unwrap();

        // Machine A runs full_sync with pending folder "/Photos"
        let report = engine.full_sync(vec!["/Photos".to_string()]).await.unwrap();
        assert!(report.remote_merged);
        assert!(report.backed_up_msg_id.is_some());

        let idx = idx_arc.read().await;
        // Remote file merged cleanly
        assert!(idx.get("/Notes/todo.txt").is_some());
        // /Photos mapped to a newly created private folder-channel
        let folder_entry = folder_channel_for(&idx, "/Photos").expect("folder channel created");
        // /Photos/img.jpg relocated into the folder's channel
        let img = idx.get("/Photos/img.jpg").unwrap();
        assert_eq!(
            img.file_parts()[0]
                .chat
                .as_ref()
                .and_then(|c| c.id.as_deref()),
            folder_entry.channel_ref.id.as_deref()
        );
        assert_eq!(img.file_parts()[0].dono, Some(true));
    }
}
