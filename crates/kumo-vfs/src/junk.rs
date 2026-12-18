use nfsserve::nfs::{fattr3, fileid3, ftype3, nfsstat3, nfstime3, sattr3, set_size3, specdata3};
use std::collections::{BTreeMap, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

/// File IDs with bit 62 set belong exclusively to the local virtual macOS junk stub store.
pub const JUNK_ID_FLAG: u64 = 1u64 << 62;
/// Cap total virtual junk bytes in RAM so Finder metadata can never bloat memory.
const MAX_JUNK_FILE_SIZE: usize = 4 * 1024 * 1024;
const MAX_JUNK_ENTRIES: usize = 4096;

/// Returns `true` if `name` is macOS Finder/system metadata that must never be uploaded to Telegram.
pub fn is_macos_junk_name(name: &str) -> bool {
    if name.starts_with("._") {
        return true;
    }
    matches!(
        name,
        ".DS_Store"
            | ".Spotlight-V100"
            | ".Trashes"
            | ".fseventsd"
            | ".TemporaryItems"
            | ".VolumeIcon.icns"
            | ".metadata_never_index"
            | ".DocumentRevisions-V100"
            | ".com.apple.timemachine.donotpresent"
            | ".PKInstallSandboxManager-SystemSoftware"
            | ".apdisk"
            | ".ql_disablethumbnails"
            | ".ql_disablecache"
    )
}

pub fn is_junk_id(id: fileid3) -> bool {
    (id & JUNK_ID_FLAG) != 0
}

#[derive(Debug, Clone)]
enum JunkKind {
    File(Vec<u8>),
    Dir(BTreeMap<String, fileid3>),
}

#[derive(Debug, Clone)]
struct JunkEntry {
    id: fileid3,
    parent_id: fileid3,
    name: String,
    kind: JunkKind,
    mtime: nfstime3,
    ctime: nfstime3,
}

fn now_nfstime() -> nfstime3 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    nfstime3 {
        seconds: dur.as_secs() as u32,
        nseconds: dur.subsec_nanos(),
    }
}

/// Ephemeral in-memory store for macOS Finder junk files (`.DS_Store`, `._*`, `.Spotlight-V100`, etc.).
/// Keeps Finder happy (no Error -36 / -50) while ensuring zero junk ever touches Telegram or `indice.json`.
#[derive(Debug, Default)]
pub struct JunkStore {
    next_seq: u64,
    entries: HashMap<fileid3, JunkEntry>,
    /// Lookup by `(parent_fileid, exact_name)` -> junk `fileid`.
    by_parent: HashMap<(fileid3, String), fileid3>,
}

impl JunkStore {
    pub fn new() -> Self {
        Self {
            next_seq: 1,
            entries: HashMap::new(),
            by_parent: HashMap::new(),
        }
    }

    fn alloc_id(&mut self) -> fileid3 {
        let id = JUNK_ID_FLAG | self.next_seq;
        self.next_seq += 1;
        id
    }

    fn evict_if_needed(&mut self) {
        if self.entries.len() < MAX_JUNK_ENTRIES {
            return;
        }
        // Drop oldest non-directory entries
        let victims: Vec<fileid3> = self
            .entries
            .values()
            .filter(|e| matches!(e.kind, JunkKind::File(_)))
            .take(MAX_JUNK_ENTRIES / 4)
            .map(|e| e.id)
            .collect();
        for vid in victims {
            if let Some(e) = self.entries.remove(&vid) {
                self.by_parent.remove(&(e.parent_id, e.name));
            }
        }
    }

    pub fn lookup(&self, parent_id: fileid3, name: &str) -> Option<fileid3> {
        self.by_parent.get(&(parent_id, name.to_string())).copied()
    }

    pub fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        let entry = self.entries.get(&id).ok_or(nfsstat3::NFS3ERR_NOENT)?;
        Ok(Self::make_attr(entry))
    }

    fn make_attr(entry: &JunkEntry) -> fattr3 {
        let (ftype, mode, size, nlink) = match &entry.kind {
            JunkKind::File(data) => (ftype3::NF3REG, 0o100644, data.len() as u64, 1),
            JunkKind::Dir(children) => (ftype3::NF3DIR, 0o040755, 0, 2 + children.len() as u32),
        };
        fattr3 {
            ftype,
            mode,
            nlink,
            uid: crate::fs::uid_gid().0,
            gid: crate::fs::uid_gid().1,
            size,
            used: size,
            rdev: specdata3::default(),
            fsid: 1,
            fileid: entry.id,
            atime: entry.mtime,
            mtime: entry.mtime,
            ctime: entry.ctime,
        }
    }

    pub fn create_file(&mut self, parent_id: fileid3, name: &str) -> (fileid3, fattr3) {
        if let Some(existing_id) = self.lookup(parent_id, name) {
            if let Some(entry) = self.entries.get_mut(&existing_id) {
                entry.mtime = now_nfstime();
                if let JunkKind::File(ref mut data) = entry.kind {
                    data.clear();
                }
            }
            let attr = self.getattr(existing_id).unwrap();
            return (existing_id, attr);
        }
        self.evict_if_needed();
        let id = self.alloc_id();
        let now = now_nfstime();
        let entry = JunkEntry {
            id,
            parent_id,
            name: name.to_string(),
            kind: JunkKind::File(Vec::new()),
            mtime: now,
            ctime: now,
        };
        let attr = Self::make_attr(&entry);
        self.by_parent.insert((parent_id, name.to_string()), id);
        if let Some(parent) = self.entries.get_mut(&parent_id)
            && let JunkKind::Dir(ref mut map) = parent.kind
        {
            map.insert(name.to_string(), id);
        }
        self.entries.insert(id, entry);
        (id, attr)
    }

    pub fn create_dir(&mut self, parent_id: fileid3, name: &str) -> (fileid3, fattr3) {
        if let Some(existing_id) = self.lookup(parent_id, name) {
            let attr = self.getattr(existing_id).unwrap();
            return (existing_id, attr);
        }
        self.evict_if_needed();
        let id = self.alloc_id();
        let now = now_nfstime();
        let entry = JunkEntry {
            id,
            parent_id,
            name: name.to_string(),
            kind: JunkKind::Dir(BTreeMap::new()),
            mtime: now,
            ctime: now,
        };
        let attr = Self::make_attr(&entry);
        self.by_parent.insert((parent_id, name.to_string()), id);
        if let Some(parent) = self.entries.get_mut(&parent_id)
            && let JunkKind::Dir(ref mut map) = parent.kind
        {
            map.insert(name.to_string(), id);
        }
        self.entries.insert(id, entry);
        (id, attr)
    }

    pub fn setattr(&mut self, id: fileid3, attr: sattr3) -> Result<fattr3, nfsstat3> {
        let entry = self.entries.get_mut(&id).ok_or(nfsstat3::NFS3ERR_NOENT)?;
        if let set_size3::size(new_size) = attr.size
            && let JunkKind::File(ref mut data) = entry.kind
        {
            let target = (new_size as usize).min(MAX_JUNK_FILE_SIZE);
            data.resize(target, 0);
        }
        entry.mtime = now_nfstime();
        Ok(Self::make_attr(entry))
    }

    pub fn read(&self, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        let entry = self.entries.get(&id).ok_or(nfsstat3::NFS3ERR_NOENT)?;
        let JunkKind::File(ref data) = entry.kind else {
            return Err(nfsstat3::NFS3ERR_ISDIR);
        };
        let start = (offset as usize).min(data.len());
        let end = start.saturating_add(count as usize).min(data.len());
        let eof = end >= data.len();
        Ok((data[start..end].to_vec(), eof))
    }

    pub fn write(&mut self, id: fileid3, offset: u64, buf: &[u8]) -> Result<fattr3, nfsstat3> {
        let entry = self.entries.get_mut(&id).ok_or(nfsstat3::NFS3ERR_NOENT)?;
        let JunkKind::File(ref mut data) = entry.kind else {
            return Err(nfsstat3::NFS3ERR_ISDIR);
        };
        let start = offset as usize;
        let end = start.saturating_add(buf.len());
        if end > MAX_JUNK_FILE_SIZE {
            // Silently accept writes above cap without growing memory endlessly
            entry.mtime = now_nfstime();
            return Ok(Self::make_attr(entry));
        }
        if data.len() < end {
            data.resize(end, 0);
        }
        data[start..end].copy_from_slice(buf);
        entry.mtime = now_nfstime();
        Ok(Self::make_attr(entry))
    }

    pub fn remove(&mut self, parent_id: fileid3, name: &str) -> Result<(), nfsstat3> {
        let Some(id) = self.by_parent.remove(&(parent_id, name.to_string())) else {
            return Err(nfsstat3::NFS3ERR_NOENT);
        };
        if let Some(parent) = self.entries.get_mut(&parent_id)
            && let JunkKind::Dir(ref mut map) = parent.kind
        {
            map.remove(name);
        }
        self.remove_subtree(id);
        Ok(())
    }

    fn remove_subtree(&mut self, id: fileid3) {
        if let Some(entry) = self.entries.remove(&id)
            && let JunkKind::Dir(children) = entry.kind
        {
            for (cname, cid) in children {
                self.by_parent.remove(&(id, cname));
                self.remove_subtree(cid);
            }
        }
    }

    pub fn rename(
        &mut self,
        from_parent: fileid3,
        from_name: &str,
        to_parent: fileid3,
        to_name: &str,
    ) -> Result<(), nfsstat3> {
        let Some(id) = self.by_parent.remove(&(from_parent, from_name.to_string())) else {
            return Err(nfsstat3::NFS3ERR_NOENT);
        };
        if let Some(old_dst) = self.by_parent.remove(&(to_parent, to_name.to_string())) {
            self.remove_subtree(old_dst);
        }
        if let Some(p) = self.entries.get_mut(&from_parent)
            && let JunkKind::Dir(ref mut map) = p.kind
        {
            map.remove(from_name);
        }
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.parent_id = to_parent;
            entry.name = to_name.to_string();
            entry.mtime = now_nfstime();
        }
        if let Some(p) = self.entries.get_mut(&to_parent)
            && let JunkKind::Dir(ref mut map) = p.kind
        {
            map.insert(to_name.to_string(), id);
        }
        self.by_parent.insert((to_parent, to_name.to_string()), id);
        Ok(())
    }

    pub fn list_children(&self, dir_id: fileid3) -> Vec<(fileid3, String, fattr3)> {
        let Some(entry) = self.entries.get(&dir_id) else {
            return Vec::new();
        };
        let JunkKind::Dir(ref map) = entry.kind else {
            return Vec::new();
        };
        map.iter()
            .filter_map(|(name, &cid)| {
                let child = self.entries.get(&cid)?;
                Some((cid, name.clone(), Self::make_attr(child)))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn junk_filter_detects_macos_metadata() {
        assert!(is_macos_junk_name(".DS_Store"));
        assert!(is_macos_junk_name("._photo.jpg"));
        assert!(is_macos_junk_name(".Spotlight-V100"));
        assert!(is_macos_junk_name(".Trashes"));
        assert!(is_macos_junk_name(".fseventsd"));
        assert!(is_macos_junk_name(".TemporaryItems"));
        assert!(!is_macos_junk_name("photo.jpg"));
        assert!(!is_macos_junk_name(".gitignore"));
    }

    #[test]
    fn junk_store_crud() {
        let mut store = JunkStore::new();
        let (id, _) = store.create_file(1, "._test.pdf");
        assert!(is_junk_id(id));
        store.write(id, 0, b"appledouble").unwrap();
        let (bytes, eof) = store.read(id, 0, 100).unwrap();
        assert_eq!(bytes, b"appledouble");
        assert!(eof);
        store.remove(1, "._test.pdf").unwrap();
        assert!(store.lookup(1, "._test.pdf").is_none());
    }
}
