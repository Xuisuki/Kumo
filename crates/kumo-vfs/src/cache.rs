use kumo_core::index::{FilePart, tag_parte};
use kumo_tg::storage::{READ_CHUNK_SIZE, StorageBackend};
use lru::LruCache;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, OnceCell, Semaphore};
use tracing::debug;

/// Default persistent disk cache budget (1 GiB, matching original `src/previas.js`).
pub const DEFAULT_DISK_CACHE_BYTES: u64 = 1024 * 1024 * 1024;
/// Bound concurrent background read-ahead / prewarm fetches so we never trigger Telegram FLOOD_WAIT.
const MAX_PREFETCH_CONCURRENCY: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ChunkKey {
    part_tag: String,
    cipher_iv: Option<String>,
    offset: u64,
}

#[derive(Default)]
struct DiskIndex {
    initialized: bool,
    total_bytes: u64,
    /// filename -> (size_bytes, last_used_ms)
    entries: HashMap<String, (u64, u64)>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

type ChunkCell = Arc<OnceCell<Arc<Vec<u8>>>>;

/// Read-ahead + bounded LRU chunk cache (RAM + bounded async disk cache) with in-flight deduplication.
pub struct ChunkCache {
    ram: Mutex<LruCache<ChunkKey, ChunkCell>>,
    disk_dir: Option<PathBuf>,
    disk_budget_bytes: u64,
    disk_index: Mutex<DiskIndex>,
    prefetch_sem: Arc<Semaphore>,
}

impl ChunkCache {
    pub fn new(ram_budget_mb: u64, disk_dir: Option<PathBuf>) -> Self {
        Self::with_disk_budget(ram_budget_mb, disk_dir, DEFAULT_DISK_CACHE_BYTES)
    }

    pub fn with_disk_budget(
        ram_budget_mb: u64,
        disk_dir: Option<PathBuf>,
        disk_budget_bytes: u64,
    ) -> Self {
        let chunk_sz = (READ_CHUNK_SIZE as u64).max(1);
        let max_chunks = ((ram_budget_mb.max(16) * 1024 * 1024) / chunk_sz).max(32) as usize;
        Self {
            ram: Mutex::new(LruCache::new(NonZeroUsize::new(max_chunks).unwrap())),
            disk_dir,
            disk_budget_bytes,
            disk_index: Mutex::new(DiskIndex::default()),
            prefetch_sem: Arc::new(Semaphore::new(MAX_PREFETCH_CONCURRENCY)),
        }
    }

    fn disk_filename(key: &ChunkKey) -> String {
        let safe_tag = key.part_tag.replace(':', "_");
        format!("{safe_tag}_{}.chk", key.offset)
    }

    fn disk_path(&self, key: &ChunkKey) -> Option<(String, PathBuf)> {
        // Storage returns plaintext. Never persist or reuse disk copies of encrypted parts.
        if key.cipher_iv.is_some()
            || self.disk_budget_bytes == 0
            || !key
                .part_tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-'))
        {
            return None;
        }
        let dir = self.disk_dir.as_ref()?;
        let name = Self::disk_filename(key);
        Some((name.clone(), dir.join(name)))
    }

    async fn ensure_disk_index(&self) {
        let Some(dir) = self.disk_dir.clone() else {
            return;
        };
        {
            if self.disk_index.lock().await.initialized {
                return;
            }
        }
        let mut entries = HashMap::new();
        let mut total = 0u64;
        if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
            while let Ok(Some(entry)) = rd.next_entry().await {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.ends_with(".chk") {
                    continue;
                }
                if let Ok(meta) = entry.metadata().await {
                    let sz = meta.len();
                    let ts = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    entries.insert(name, (sz, ts));
                    total += sz;
                }
            }
        }
        let mut idx = self.disk_index.lock().await;
        if !idx.initialized {
            idx.entries = entries;
            idx.total_bytes = total;
            idx.initialized = true;
        }
    }

    async fn write_disk_chunk(&self, name: String, path: PathBuf, data: Arc<Vec<u8>>) {
        if self.disk_budget_bytes == 0 {
            return;
        }
        self.ensure_disk_index().await;
        if let Some(parent) = path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let tmp = path.with_extension("chk.tmp");
        if tokio::fs::write(&tmp, data.as_slice()).await.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
            return;
        }
        if tokio::fs::rename(&tmp, &path).await.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
            return;
        }

        let len = data.len() as u64;
        let victims = {
            let mut idx = self.disk_index.lock().await;
            if let Some((old_sz, _)) = idx.entries.insert(name, (len, now_ms())) {
                idx.total_bytes = idx.total_bytes.saturating_sub(old_sz);
            }
            idx.total_bytes += len;

            if idx.total_bytes > self.disk_budget_bytes {
                let target = (self.disk_budget_bytes * 85) / 100;
                let mut ordered: Vec<(String, u64, u64)> = idx
                    .entries
                    .iter()
                    .map(|(k, &(sz, ts))| (k.clone(), sz, ts))
                    .collect();
                ordered.sort_by_key(|x| x.2);

                let mut to_remove = Vec::new();
                for (k, sz, _) in ordered {
                    if idx.total_bytes <= target {
                        break;
                    }
                    idx.entries.remove(&k);
                    idx.total_bytes = idx.total_bytes.saturating_sub(sz);
                    to_remove.push(k);
                }
                to_remove
            } else {
                Vec::new()
            }
        };

        if let Some(dir) = &self.disk_dir {
            for v in victims {
                let _ = tokio::fs::remove_file(dir.join(v)).await;
            }
        }
    }

    /// Insert a decrypted chunk directly into RAM + bounded disk cache.
    pub async fn put(&self, part: &FilePart, aligned_offset: u64, data: Vec<u8>) {
        let key = ChunkKey {
            part_tag: tag_parte(part),
            cipher_iv: part.cx.clone(),
            offset: aligned_offset,
        };
        let arc = Arc::new(data);
        self.ram
            .lock()
            .await
            .put(key.clone(), Arc::new(OnceCell::new_with(Some(arc.clone()))));
        if let Some((name, path)) = self.disk_path(&key) {
            self.write_disk_chunk(name, path, arc).await;
        }
    }

    /// Fetch an aligned `READ_CHUNK_SIZE` chunk with RAM -> Disk -> Telegram lookup and deduplication.
    pub async fn get_or_fetch(
        self: &Arc<Self>,
        storage: &Arc<dyn StorageBackend>,
        part: &FilePart,
        aligned_offset: u64,
    ) -> anyhow::Result<Arc<Vec<u8>>> {
        let key = ChunkKey {
            part_tag: tag_parte(part),
            cipher_iv: part.cx.clone(),
            offset: aligned_offset,
        };

        if part.cx.is_some() && !storage.has_master_key() {
            anyhow::bail!("EACCES: master key locked");
        }
        // OnceCell releases the initializer on cancellation or error, so a dropped
        // NFS read cannot leave other requests asleep waiting for a notification.
        let cell = self
            .ram
            .lock()
            .await
            .get_or_insert(key.clone(), || Arc::new(OnceCell::new()))
            .clone();
        let chunk = cell
            .get_or_try_init(|| async {
                let expected = part
                    .size
                    .saturating_sub(aligned_offset)
                    .min(READ_CHUNK_SIZE as u64);
                if let Some((name, path)) = self.disk_path(&key)
                    && let Ok(bytes) = tokio::fs::read(&path).await
                    && bytes.len() as u64 == expected
                {
                    if let Some(entry) = self.disk_index.lock().await.entries.get_mut(&name) {
                        entry.1 = now_ms();
                    }
                    return Ok::<_, anyhow::Error>(Arc::new(bytes));
                }

                let bytes = storage.read_part_chunk(part, aligned_offset).await?;
                anyhow::ensure!(
                    bytes.len() as u64 == expected,
                    "Unexpected Telegram chunk length"
                );
                let chunk = Arc::new(bytes);
                if let Some((name, path)) = self.disk_path(&key) {
                    let cache = Arc::clone(self);
                    let bytes = Arc::clone(&chunk);
                    tokio::spawn(async move {
                        cache.write_disk_chunk(name, path, bytes).await;
                    });
                }
                Ok(chunk)
            })
            .await?;
        Ok(Arc::clone(chunk))
    }

    /// Spawn a low-priority bounded prefetch for a chunk (used for read-ahead & QuickLook prewarm).
    pub fn spawn_prefetch(
        self: &Arc<Self>,
        storage: &Arc<dyn StorageBackend>,
        part: FilePart,
        aligned_offset: u64,
    ) {
        if aligned_offset >= part.size {
            return;
        }
        let cache = Arc::clone(self);
        let storage = Arc::clone(storage);
        tokio::spawn(async move {
            let key = ChunkKey {
                part_tag: tag_parte(&part),
                cipher_iv: part.cx.clone(),
                offset: aligned_offset,
            };
            if cache.ram.lock().await.contains(&key) {
                return;
            }
            let Ok(_permit) = cache.prefetch_sem.try_acquire() else {
                return;
            };
            debug!("Prefetch {} @ {}", key.part_tag, aligned_offset);
            let _ = cache.get_or_fetch(&storage, &part, aligned_offset).await;
        });
    }

    /// Read arbitrary byte range `[offset, offset + len)` across multi-part file, triggering
    /// bounded background read-ahead of the next chunk for smooth QuickLook / video playback.
    pub async fn read_file(
        self: &Arc<Self>,
        storage: &Arc<dyn StorageBackend>,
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
            let part_end = part_start.saturating_add(part.size);
            if part_end > offset && part_start < end_excl {
                let rel_start = offset.saturating_sub(part_start);
                let rel_end = end_excl.min(part_end) - part_start;
                let first_chunk = (rel_start / READ_CHUNK_SIZE as u64) * READ_CHUNK_SIZE as u64;
                let mut o = first_chunk;
                let mut last_chunk_offset = first_chunk;

                while o < rel_end {
                    let chunk = self.get_or_fetch(storage, part, o).await?;
                    last_chunk_offset = o;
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

                let next_offset = last_chunk_offset + READ_CHUNK_SIZE as u64;
                if next_offset < part.size {
                    self.spawn_prefetch(storage, part.clone(), next_offset);
                }
            }
            part_start = part_end;
        }
        Ok(out)
    }

    pub async fn clear_ram(&self) {
        self.ram.lock().await.clear();
    }

    pub async fn disk_cache_bytes(&self) -> u64 {
        self.ensure_disk_index().await;
        self.disk_index.lock().await.total_bytes
    }

    /// Clear both RAM LRU and persistent disk chunk cache, returning freed disk bytes.
    pub async fn clear_all(&self) -> u64 {
        self.ram.lock().await.clear();
        self.ensure_disk_index().await;
        let (freed, names) = {
            let mut idx = self.disk_index.lock().await;
            let bytes = idx.total_bytes;
            let keys: Vec<String> = idx.entries.keys().cloned().collect();
            idx.entries.clear();
            idx.total_bytes = 0;
            (bytes, keys)
        };
        if let Some(dir) = &self.disk_dir {
            for name in names {
                let _ = tokio::fs::remove_file(dir.join(name)).await;
            }
        }
        freed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kumo_tg::storage::InMemoryStorage;

    #[tokio::test]
    async fn concurrent_reads_share_one_fetch_and_reject_truncated_disk_chunks() {
        let tmp = tempfile::tempdir().unwrap();
        let mock = Arc::new(InMemoryStorage::new());
        let storage: Arc<dyn StorageBackend> = mock.clone();
        let parts = mock
            .upload_bytes("/test", b"payload", None, false)
            .await
            .unwrap();
        let cache = Arc::new(ChunkCache::new(32, Some(tmp.path().to_path_buf())));
        let key = ChunkKey {
            part_tag: tag_parte(&parts[0]),
            cipher_iv: None,
            offset: 0,
        };
        std::fs::write(cache.disk_path(&key).unwrap().1, b"bad").unwrap();
        let mut jobs = tokio::task::JoinSet::new();
        for _ in 0..32 {
            let (cache, storage, part) = (cache.clone(), storage.clone(), parts[0].clone());
            jobs.spawn(async move { cache.get_or_fetch(&storage, &part, 0).await.unwrap() });
        }
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while let Some(result) = jobs.join_next().await {
                assert_eq!(result.unwrap().as_slice(), b"payload");
            }
        })
        .await
        .unwrap();
        assert_eq!(mock.read_count().await, 1);
    }

    #[tokio::test]
    async fn lru_cache_coalesces_and_evicts_disk_over_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let storage: Arc<dyn StorageBackend> = Arc::new(InMemoryStorage::new());
        let payload = vec![0x42u8; 600_000];
        let parts = storage
            .upload_bytes("/video.mp4", &payload, None, false)
            .await
            .unwrap();

        // Small disk budget (400 KB) to exercise eviction
        let cache = Arc::new(ChunkCache::with_disk_budget(
            64,
            Some(tmp.path().to_path_buf()),
            400_000,
        ));
        let slice1 = cache.read_file(&storage, &parts, 0, 4096).await.unwrap();
        let slice2 = cache.read_file(&storage, &parts, 1024, 4096).await.unwrap();
        assert_eq!(slice1.len(), 4096);
        assert_eq!(slice2.len(), 4096);
        assert!(slice1.iter().all(|&b| b == 0x42));

        // Write two 250KB chunks directly -> budget eviction keeps total <= budget
        let mut p2 = parts[0].clone();
        p2.msg_id = 999;
        cache.put(&p2, 0, vec![1u8; 250_000]).await;
        cache.put(&p2, 512 * 1024, vec![2u8; 250_000]).await;
        assert!(cache.disk_index.lock().await.total_bytes <= 400_000);
    }
}
