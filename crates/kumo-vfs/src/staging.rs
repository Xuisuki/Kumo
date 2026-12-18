use nfsserve::nfs::fileid3;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

#[derive(Debug, Clone)]
pub struct StagedMeta {
    pub fileid: fileid3,
    pub temp_path: PathBuf,
    pub size: u64,
    pub mtime_ms: i64,
    pub generation: u64,
    pub flushed_generation: u64,
    pub last_write: Instant,
    pub upload_in_flight: bool,
    pub hint_complete: bool,
}

/// Manages local write-staging temp files for NFSv3 out-of-order writes, truncates,
/// immediate read-after-write consistency, and debounced generation-safe Telegram uploads.
pub struct WriteStaging {
    staging_dir: PathBuf,
    files: Mutex<HashMap<fileid3, StagedMeta>>,
}

impl WriteStaging {
    pub fn new(staging_dir: PathBuf) -> Self {
        Self {
            staging_dir,
            files: Mutex::new(HashMap::new()),
        }
    }

    /// Never reuse an inode-based temp name after a crash. These files may be
    /// incomplete, so recover them locally without overwriting Telegram content.
    pub fn recover_interrupted(staging: &Path, recovery: &Path) -> std::io::Result<usize> {
        if !staging.try_exists()? {
            return Ok(0);
        }
        let mut count = 0;
        for entry in std::fs::read_dir(staging)? {
            let entry = entry?;
            let src = entry.path();
            let name = entry.file_name();
            let Some(id) = name
                .to_str()
                .and_then(|v| v.strip_prefix("stage_"))
                .and_then(|v| v.strip_suffix(".bin"))
                .and_then(|v| v.parse::<u64>().ok())
            else {
                continue;
            };
            if !entry.file_type()?.is_file() {
                continue;
            }
            let sidecar = src.with_extension("name");
            let label = std::fs::read_to_string(&sidecar).unwrap_or_default();
            let basename = Path::new(&label)
                .file_name()
                .and_then(|v| v.to_str())
                .unwrap_or("file.bin");
            std::fs::create_dir_all(recovery)?;
            let safe: String = basename
                .chars()
                .filter(|c| !c.is_control())
                .take(48)
                .collect();
            for generation in 1u64.. {
                let dst = recovery.join(format!("{id}-{generation}-{safe}.partial"));
                if dst.try_exists()? {
                    continue;
                }
                match std::fs::rename(&src, &dst) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
                        let mut file = std::fs::File::create_new(&dst)?;
                        std::io::copy(&mut std::fs::File::open(&src)?, &mut file)?;
                        file.sync_all()?;
                        std::fs::remove_file(&src)?;
                    }
                    Err(e) => return Err(e),
                }
                let _ = std::fs::remove_file(&sidecar);
                count += 1;
                break;
            }
        }
        Ok(count)
    }

    pub async fn remember_name(&self, id: fileid3, path: &str) {
        let files = self.files.lock().await;
        if let Some(meta) = files.get(&id) {
            let _ = tokio::fs::write(meta.temp_path.with_extension("name"), path.as_bytes()).await;
        }
    }

    pub async fn ensure_dir(&self) -> std::io::Result<()> {
        tokio::fs::create_dir_all(&self.staging_dir).await
    }

    pub async fn is_staged(&self, fileid: fileid3) -> bool {
        self.files.lock().await.contains_key(&fileid)
    }

    pub async fn meta(&self, fileid: fileid3) -> Option<StagedMeta> {
        self.files.lock().await.get(&fileid).cloned()
    }

    /// Create or reset an empty staged file for `fileid`.
    pub async fn create_empty(
        &self,
        fileid: fileid3,
        mtime_ms: i64,
    ) -> std::io::Result<StagedMeta> {
        self.ensure_dir().await?;
        let temp_path = self.staging_dir.join(format!("stage_{fileid}.bin"));
        let tp = temp_path.clone();
        tokio::task::spawn_blocking(move || {
            let f = std::fs::File::create(&tp)?;
            f.set_len(0)
        })
        .await
        .map_err(std::io::Error::other)??;

        let meta = StagedMeta {
            fileid,
            temp_path,
            size: 0,
            mtime_ms,
            generation: 1,
            flushed_generation: 0,
            last_write: Instant::now(),
            upload_in_flight: false,
            hint_complete: false,
        };
        self.files.lock().await.insert(fileid, meta.clone());
        Ok(meta)
    }

    /// Initialize a staged file from existing bytes (when modifying/truncating an existing remote file).
    pub async fn hydrate_from_bytes(
        &self,
        fileid: fileid3,
        initial_data: Vec<u8>,
        mtime_ms: i64,
    ) -> std::io::Result<StagedMeta> {
        self.ensure_dir().await?;
        let temp_path = self.staging_dir.join(format!("stage_{fileid}.bin"));
        let size = initial_data.len() as u64;
        tokio::fs::write(&temp_path, &initial_data).await?;

        let meta = StagedMeta {
            fileid,
            temp_path,
            size,
            mtime_ms,
            generation: 1,
            flushed_generation: 0,
            last_write: Instant::now(),
            upload_in_flight: false,
            hint_complete: false,
        };
        self.files.lock().await.insert(fileid, meta.clone());
        Ok(meta)
    }

    /// Random-offset write (handles out-of-order NFSv3 writes cleanly without blocking tokio).
    pub async fn write_at(
        &self,
        fileid: fileid3,
        offset: u64,
        data: Vec<u8>,
        mtime_ms: i64,
    ) -> std::io::Result<StagedMeta> {
        let temp_path = {
            let guard = self.files.lock().await;
            guard.get(&fileid).map(|m| m.temp_path.clone())
        };
        let temp_path = match temp_path {
            Some(p) => p,
            None => self.create_empty(fileid, mtime_ms).await?.temp_path,
        };

        let write_end = offset.saturating_add(data.len() as u64);
        let tp = temp_path.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&tp)?;
            f.seek(SeekFrom::Start(offset))?;
            f.write_all(&data)?;
            Ok(())
        })
        .await
        .map_err(std::io::Error::other)??;

        let mut guard = self.files.lock().await;
        let entry = guard.entry(fileid).or_insert(StagedMeta {
            fileid,
            temp_path,
            size: 0,
            mtime_ms,
            generation: 0,
            flushed_generation: 0,
            last_write: Instant::now(),
            upload_in_flight: false,
            hint_complete: false,
        });
        entry.size = entry.size.max(write_end);
        entry.mtime_ms = mtime_ms;
        entry.generation += 1;
        entry.last_write = Instant::now();
        entry.hint_complete = false;
        Ok(entry.clone())
    }

    /// Truncate or extend a staged file (`SETATTR` with `size`).
    pub async fn truncate(
        &self,
        fileid: fileid3,
        new_size: u64,
        mtime_ms: i64,
    ) -> std::io::Result<StagedMeta> {
        let temp_path = {
            let guard = self.files.lock().await;
            guard.get(&fileid).map(|m| m.temp_path.clone())
        };
        let temp_path = match temp_path {
            Some(p) => p,
            None => self.create_empty(fileid, mtime_ms).await?.temp_path,
        };

        let tp = temp_path.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&tp)?;
            f.set_len(new_size)
        })
        .await
        .map_err(std::io::Error::other)??;

        let mut guard = self.files.lock().await;
        if let Some(entry) = guard.get_mut(&fileid) {
            entry.size = new_size;
            entry.mtime_ms = mtime_ms;
            entry.generation += 1;
            entry.last_write = Instant::now();
            return Ok(entry.clone());
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "staged file vanished",
        ))
    }

    /// Mark mtime update on a staged file (Finder sets original mtime immediately after finishing copy).
    pub async fn set_mtime_hint(&self, fileid: fileid3, mtime_ms: i64) {
        if let Some(entry) = self.files.lock().await.get_mut(&fileid) {
            entry.mtime_ms = mtime_ms;
            entry.hint_complete = true;
        }
    }

    /// Read bytes from a staged file for immediate read-after-write consistency.
    pub async fn read_at(
        &self,
        fileid: fileid3,
        offset: u64,
        count: u32,
    ) -> std::io::Result<Option<(Vec<u8>, bool)>> {
        let meta = {
            let guard = self.files.lock().await;
            guard.get(&fileid).cloned()
        };
        let Some(meta) = meta else {
            return Ok(None);
        };
        let file_size = meta.size;
        if offset >= file_size {
            return Ok(Some((Vec::new(), true)));
        }
        let want = (count as u64).min(file_size - offset) as usize;
        let tp = meta.temp_path;
        let buf = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
            let mut f = std::fs::File::open(&tp)?;
            f.seek(SeekFrom::Start(offset))?;
            let mut buf = vec![0u8; want];
            let mut got = 0;
            while got < want {
                let n = f.read(&mut buf[got..])?;
                if n == 0 {
                    break;
                }
                got += n;
            }
            buf.truncate(got);
            Ok(buf)
        })
        .await
        .map_err(std::io::Error::other)??;

        let eof = offset + buf.len() as u64 >= file_size;
        Ok(Some((buf, eof)))
    }

    /// Remove and delete staging file (e.g. if user deleted the file before flush).
    pub async fn discard(&self, fileid: fileid3) {
        if let Some(meta) = self.files.lock().await.remove(&fileid) {
            let _ = tokio::fs::remove_file(meta.temp_path.with_extension("name")).await;
            let _ = tokio::fs::remove_file(meta.temp_path).await;
        }
    }

    /// Find staged files that are dirty, not currently uploading, and ready to flush.
    /// When `force` is true (e.g. unmount / explicit sync), returns all dirty staged files immediately.
    pub async fn collect_ready_for_flush(
        &self,
        idle_debounce: Duration,
        force: bool,
    ) -> Vec<StagedMeta> {
        let mut guard = self.files.lock().await;
        let mut ready = Vec::new();
        for meta in guard.values_mut() {
            if meta.upload_in_flight || meta.generation == meta.flushed_generation {
                continue;
            }
            let elapsed = meta.last_write.elapsed();
            let should_flush = force
                || (meta.hint_complete && elapsed >= Duration::from_millis(350))
                || elapsed >= idle_debounce;
            if should_flush {
                meta.upload_in_flight = true;
                ready.push(meta.clone());
            }
        }
        ready
    }

    /// Mark an upload attempt complete. If no newer writes arrived during upload, removes temp file.
    pub async fn finish_flush(&self, fileid: fileid3, uploaded_gen: u64, success: bool) {
        let mut remove_path: Option<PathBuf> = None;
        {
            let mut guard = self.files.lock().await;
            if let Some(meta) = guard.get_mut(&fileid) {
                meta.upload_in_flight = false;
                if !success && meta.generation == uploaded_gen {
                    // A failed upload must not immediately re-enter the ready loop.
                    meta.last_write = Instant::now();
                    meta.hint_complete = false;
                }
                if success {
                    meta.flushed_generation = uploaded_gen;
                    if meta.generation == uploaded_gen {
                        let removed = guard.remove(&fileid);
                        remove_path = removed.map(|m| m.temp_path);
                    }
                }
            }
        }
        if let Some(p) = remove_path {
            let _ = tokio::fs::remove_file(p.with_extension("name")).await;
            let _ = tokio::fs::remove_file(p).await;
        }
    }

    /// Computes the exact duration until the next dirty staged file becomes eligible for flush,
    /// or `None` when there are no dirty files (allowing the flusher task to sleep with 0 wakeups).
    pub async fn next_flush_delay(&self, idle_debounce: Duration) -> Option<Duration> {
        let guard = self.files.lock().await;
        let mut min_wait: Option<Duration> = None;
        let hint_debounce = Duration::from_millis(350);

        for meta in guard.values() {
            if meta.upload_in_flight || meta.generation == meta.flushed_generation {
                continue;
            }
            let target = if meta.hint_complete {
                hint_debounce
            } else {
                idle_debounce
            };
            let remaining = target.saturating_sub(meta.last_write.elapsed());
            min_wait = Some(match min_wait {
                Some(cur) => cur.min(remaining),
                None => remaining,
            });
        }
        min_wait
    }

    pub async fn dirty_count(&self) -> usize {
        self.files
            .lock()
            .await
            .values()
            .filter(|m| m.generation != m.flushed_generation || m.upload_in_flight)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn interrupted_writes_survive_inode_reuse_and_repeat_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("stage");
        let dst = tmp.path().join("Recovered");
        for n in 1..=2 {
            let staging = WriteStaging::new(src.clone());
            staging.write_at(2, 0, vec![n], 1).await.unwrap();
            staging.remember_name(2, "/Docs/item").await;
            drop(staging);
            assert_eq!(WriteStaging::recover_interrupted(&src, &dst).unwrap(), 1);
            assert_eq!(
                std::fs::read(dst.join(format!("2-{n}-item.partial"))).unwrap(),
                vec![n]
            );
        }
        assert_eq!(WriteStaging::recover_interrupted(&src, &dst).unwrap(), 0);
    }
}
