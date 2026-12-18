use crate::crypto::KeyVault;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

pub const APP_ID: &str = "xerife-kumo";
pub const INDEX_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum IndexError {
    #[error("Not found: {0}")]
    NotFound(String),
    #[error("Already exists: {0}")]
    AlreadyExists(String),
    #[error("It is a folder: {0}")]
    IsDir(String),
    #[error("A file with that name already exists: {0}")]
    NotDir(String),
    #[error("Cannot delete the root")]
    CannotDeleteRoot,
    #[error("Cannot move a folder into itself")]
    InvalidMove,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl IndexError {
    pub fn errno_code(&self) -> &'static str {
        match self {
            IndexError::NotFound(_) => "ENOENT",
            IndexError::AlreadyExists(_) => "EEXIST",
            IndexError::IsDir(_) => "EISDIR",
            IndexError::NotDir(_) => "ENOTDIR",
            IndexError::CannotDeleteRoot => "EPERM",
            IndexError::InvalidMove => "EINVAL",
            IndexError::Io(_) => "EIO",
            IndexError::Json(_) => "EINVAL",
        }
    }
}

/// Normalize path to POSIX form starting with `/`, resolving `.` and `..` and `\` (`norm`).
pub fn norm(p: &str) -> String {
    let s = if p.is_empty() { "/" } else { p };
    let replaced = s.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            parts.pop();
        } else {
            parts.push(seg);
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// Case-insensitive normalized path key (`keyOf`).
pub fn key_of(p: &str) -> String {
    norm(p).to_lowercase()
}

/// Parent directory path (`parentOf`).
pub fn parent_of(p: &str) -> String {
    let n = norm(p);
    match n.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(i) => n[..i].to_string(),
    }
}

/// Basename of a normalized path (`baseOf`).
pub fn base_of(p: &str) -> String {
    let n = norm(p);
    match n.rfind('/') {
        Some(i) => n[i + 1..].to_string(),
        None => n,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChatRef {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

impl ChatRef {
    pub fn self_chat() -> Self {
        Self {
            kind: "self".to_string(),
            id: None,
            hash: None,
        }
    }

    pub fn channel(id: impl Into<String>, hash: impl Into<String>) -> Self {
        Self {
            kind: "channel".to_string(),
            id: Some(id.into()),
            hash: Some(hash.into()),
        }
    }

    pub fn chat(id: impl Into<String>) -> Self {
        Self {
            kind: "chat".to_string(),
            id: Some(id.into()),
            hash: None,
        }
    }

    pub fn user(id: impl Into<String>, hash: impl Into<String>) -> Self {
        Self {
            kind: "user".to_string(),
            id: Some(id.into()),
            hash: Some(hash.into()),
        }
    }

    /// Reference key prefix: `self`, `c<id>`, `g<id>`, `u<id>` (`chaveDoRef`).
    pub fn ref_key(&self) -> String {
        if self.kind == "self" {
            "self".to_string()
        } else {
            let prefix = match self.kind.as_str() {
                "channel" => "c",
                "chat" => "g",
                _ => "u",
            };
            format!("{prefix}{}", self.id.as_deref().unwrap_or(""))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePart {
    #[serde(rename = "msgId")]
    pub msg_id: i64,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat: Option<ChatRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dono: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cx: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
}

/// Unique tag for a Telegram message backing a part (`tagParte`).
pub fn tag_parte(pt: &FilePart) -> String {
    match &pt.chat {
        Some(chat) => format!("{}:{}", chat.ref_key(), pt.msg_id),
        None => format!("tdc:{}", pt.msg_id),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeType {
    Dir,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexNode {
    pub path: String,
    #[serde(rename = "type")]
    pub node_type: NodeType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parts: Option<Vec<FilePart>>,
    pub mtime: i64,
    pub ctime: i64,
}

impl IndexNode {
    pub fn is_dir(&self) -> bool {
        self.node_type == NodeType::Dir
    }

    pub fn is_file(&self) -> bool {
        self.node_type == NodeType::File
    }

    pub fn file_size(&self) -> u64 {
        self.size.unwrap_or(0)
    }

    pub fn file_parts(&self) -> &[FilePart] {
        self.parts.as_deref().unwrap_or(&[])
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexDocument {
    #[serde(default = "default_app")]
    pub app: String,
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub rev: u64,
    #[serde(rename = "savedAt", skip_serializing_if = "Option::is_none")]
    pub saved_at: Option<i64>,
    #[serde(default)]
    pub nodes: Vec<IndexNode>,
    #[serde(default)]
    pub meta: Map<String, Value>,
}

fn default_app() -> String {
    APP_ID.to_string()
}

fn default_version() -> u32 {
    INDEX_VERSION
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexStats {
    pub files: usize,
    pub dirs: usize,
    pub bytes: u64,
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// In-memory directory tree and metadata index, 100% compatible with Kumo `indice.json`.
#[derive(Debug, Clone)]
pub struct IndexStore {
    file: Option<PathBuf>,
    nodes: HashMap<String, IndexNode>,
    children: HashMap<String, BTreeSet<String>>,
    pub rev: u64,
    pub meta: Map<String, Value>,
}

impl Default for IndexStore {
    fn default() -> Self {
        Self::new_in_memory()
    }
}

impl IndexStore {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        let mut store = Self {
            file: Some(file.into()),
            nodes: HashMap::new(),
            children: HashMap::new(),
            rev: 0,
            meta: Map::new(),
        };
        store.reset_at(now_millis());
        store
    }

    pub fn new_in_memory() -> Self {
        let mut store = Self {
            file: None,
            nodes: HashMap::new(),
            children: HashMap::new(),
            rev: 0,
            meta: Map::new(),
        };
        store.reset_at(now_millis());
        store
    }

    pub fn file_path(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    pub fn reset(&mut self) {
        self.reset_at(now_millis());
    }

    pub fn reset_at(&mut self, now: i64) {
        self.nodes.clear();
        self.children.clear();
        self.meta.clear();
        self.rev = 0;
        self.nodes.insert(
            "/".to_string(),
            IndexNode {
                path: "/".to_string(),
                node_type: NodeType::Dir,
                size: None,
                parts: None,
                mtime: now,
                ctime: now,
            },
        );
        self.children.insert("/".to_string(), BTreeSet::new());
    }

    pub fn load(&mut self) -> Result<bool, IndexError> {
        let Some(path) = self.file.clone() else {
            return Ok(false);
        };
        if !path.exists() {
            return Ok(false);
        }
        let content = fs::read_to_string(&path)?;
        let doc: IndexDocument = serde_json::from_str(&content)?;
        self.from_document(doc);
        Ok(true)
    }

    pub fn from_document(&mut self, doc: IndexDocument) {
        self.from_document_at(doc, now_millis());
    }

    pub fn from_document_at(&mut self, doc: IndexDocument, now: i64) {
        self.reset_at(now);
        self.rev = doc.rev;
        self.meta = doc.meta;
        let mut list = doc.nodes;
        list.sort_by_key(|n| n.path.len());
        for n in list {
            if n.path == "/" {
                continue;
            }
            self.insert_internal(n, now);
        }
    }

    pub fn to_document(&self) -> IndexDocument {
        self.to_document_at(now_millis())
    }

    pub fn to_document_at(&self, saved_at: i64) -> IndexDocument {
        let mut nodes: Vec<IndexNode> = self.nodes.values().cloned().collect();
        nodes.sort_by(|a, b| a.path.cmp(&b.path));
        IndexDocument {
            app: APP_ID.to_string(),
            version: INDEX_VERSION,
            rev: self.rev,
            saved_at: Some(saved_at),
            nodes,
            meta: self.meta.clone(),
        }
    }

    pub fn save_now(&self) -> Result<(), IndexError> {
        let Some(path) = &self.file else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        let payload = serde_json::to_vec(&self.to_document())?;
        fs::write(&tmp, payload)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn mark_changed(&mut self) {
        self.rev += 1;
    }

    // ---- Tombstone helpers ----

    pub fn tombstones(&self) -> BTreeMap<String, i64> {
        let mut out = BTreeMap::new();
        if let Some(Value::Object(map)) = self.meta.get("tombstones") {
            for (k, v) in map {
                if let Some(ts) = v.as_i64() {
                    out.insert(k.clone(), ts);
                } else if let Some(ts) = v.as_f64() {
                    out.insert(k.clone(), ts as i64);
                }
            }
        }
        out
    }

    pub fn tombstone_at(&self, path: &str) -> i64 {
        let k = key_of(path);
        self.meta
            .get("tombstones")
            .and_then(|v| v.as_object())
            .and_then(|m| m.get(&k))
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
            .unwrap_or(0)
    }

    fn set_tombstone(&mut self, key: &str, at: i64) {
        let map = self
            .meta
            .entry("tombstones".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !map.is_object() {
            *map = Value::Object(Map::new());
        }
        if let Value::Object(obj) = map {
            obj.insert(key.to_string(), Value::from(at));
        }
    }

    fn clear_tombstone(&mut self, key: &str) {
        let remove_field = if let Some(Value::Object(obj)) = self.meta.get_mut("tombstones") {
            obj.remove(key);
            obj.is_empty()
        } else {
            false
        };
        if remove_field {
            self.meta.remove("tombstones");
        }
    }

    pub fn clear_tombstones_prefix(&mut self, p: &str) {
        let k = key_of(p);
        let pre = if k == "/" {
            "/".to_string()
        } else {
            format!("{k}/")
        };
        let remove_field = if let Some(Value::Object(obj)) = self.meta.get_mut("tombstones") {
            obj.retain(|tk, _| !(tk == &k || tk.starts_with(&pre)));
            obj.is_empty()
        } else {
            false
        };
        if remove_field {
            self.meta.remove("tombstones");
        }
    }

    // ---- Encryption vault metadata helpers ----

    pub fn key_vault(&self) -> Option<KeyVault> {
        self.meta
            .get("cifra")
            .and_then(|v| serde_json::from_value::<KeyVault>(v.clone()).ok())
    }

    pub fn set_key_vault(&mut self, vault: &KeyVault) {
        if let Ok(val) = serde_json::to_value(vault) {
            self.meta.insert("cifra".to_string(), val);
            self.mark_changed();
        }
    }

    // ---- Tree operations ----

    fn insert_internal(&mut self, node: IndexNode, now: i64) {
        let k = key_of(&node.path);
        let parent_path = parent_of(&node.path);
        let pk = key_of(&parent_path);
        if !self.nodes.contains_key(&pk) {
            let _ = self.mkdirp_at(&parent_path, true, now);
        }
        let is_dir = node.is_dir();
        self.nodes.insert(k.clone(), node);
        self.children.entry(pk).or_default().insert(k.clone());
        if is_dir {
            self.children.entry(k).or_default();
        }
    }

    pub fn get(&self, p: &str) -> Option<&IndexNode> {
        self.nodes.get(&key_of(p))
    }

    pub fn get_mut(&mut self, p: &str) -> Option<&mut IndexNode> {
        self.nodes.get_mut(&key_of(p))
    }

    pub fn all_nodes(&self) -> impl Iterator<Item = &IndexNode> {
        self.nodes.values()
    }

    pub fn list(&self, p: &str) -> Vec<&IndexNode> {
        let Some(set) = self.children.get(&key_of(p)) else {
            return Vec::new();
        };
        set.iter().filter_map(|k| self.nodes.get(k)).collect()
    }

    pub fn mkdirp(&mut self, p: &str, silent: bool) -> Result<IndexNode, IndexError> {
        self.mkdirp_at(p, silent, now_millis())
    }

    pub fn mkdirp_at(&mut self, p: &str, silent: bool, now: i64) -> Result<IndexNode, IndexError> {
        let n = norm(p);
        if n == "/" {
            return Ok(self.nodes.get("/").unwrap().clone());
        }
        if let Some(existing) = self.get(&n) {
            if !existing.is_dir() {
                return Err(IndexError::NotDir(n));
            }
            return Ok(existing.clone());
        }
        let parent = parent_of(&n);
        self.mkdirp_at(&parent, true, now)?;
        let node = IndexNode {
            path: n.clone(),
            node_type: NodeType::Dir,
            size: None,
            parts: None,
            mtime: now,
            ctime: now,
        };
        self.insert_internal(node.clone(), now);
        self.clear_tombstone(&key_of(&n));
        if !silent {
            self.mark_changed();
        } else {
            self.rev += 1;
        }
        Ok(node)
    }

    pub fn mkdir(&mut self, p: &str) -> Result<IndexNode, IndexError> {
        self.mkdir_at(p, now_millis())
    }

    pub fn mkdir_at(&mut self, p: &str, now: i64) -> Result<IndexNode, IndexError> {
        let n = norm(p);
        if self.get(&n).is_some() {
            return Err(IndexError::AlreadyExists(n));
        }
        let parent = self.get(&parent_of(&n));
        match parent {
            Some(par) if par.is_dir() => {}
            _ => return Err(IndexError::NotFound(parent_of(&n))),
        }
        let node = self.mkdirp_at(&n, true, now)?;
        self.mark_changed();
        Ok(node)
    }

    /// Create or update a file node. Returns the old parts (for orphan cleanup).
    pub fn put_file(
        &mut self,
        p: &str,
        size: u64,
        parts: Vec<FilePart>,
        mtime: Option<i64>,
    ) -> Result<Vec<FilePart>, IndexError> {
        self.put_file_at(p, size, parts, mtime, now_millis())
    }

    pub fn put_file_at(
        &mut self,
        p: &str,
        size: u64,
        parts: Vec<FilePart>,
        mtime: Option<i64>,
        now: i64,
    ) -> Result<Vec<FilePart>, IndexError> {
        let n = norm(p);
        let parent = self.get(&parent_of(&n));
        match parent {
            Some(par) if par.is_dir() => {}
            _ => return Err(IndexError::NotFound(parent_of(&n))),
        }
        let old = self.get(&n).cloned();
        if let Some(ref existing) = old
            && existing.is_dir()
        {
            return Err(IndexError::IsDir(n));
        }
        let node = IndexNode {
            path: old
                .as_ref()
                .map(|o| o.path.clone())
                .unwrap_or_else(|| n.clone()),
            node_type: NodeType::File,
            size: Some(size),
            parts: Some(parts),
            mtime: mtime.unwrap_or(now),
            ctime: old.as_ref().map(|o| o.ctime).unwrap_or(now),
        };
        if old.is_some() {
            self.nodes.insert(key_of(&n), node);
        } else {
            self.insert_internal(node, now);
        }
        self.clear_tombstone(&key_of(&n));
        self.mark_changed();
        Ok(old.and_then(|o| o.parts).unwrap_or_default())
    }

    /// Update mtime of an existing node.
    pub fn set_mtime(&mut self, p: &str, mtime: i64) -> Result<(), IndexError> {
        let node = self
            .get_mut(p)
            .ok_or_else(|| IndexError::NotFound(norm(p)))?;
        node.mtime = mtime;
        self.mark_changed();
        Ok(())
    }

    /// Recursively remove a file or folder. Returns all removed `FilePart`s.
    pub fn remove(&mut self, p: &str) -> Result<Vec<FilePart>, IndexError> {
        self.remove_at(p, now_millis())
    }

    pub fn remove_at(&mut self, p: &str, now: i64) -> Result<Vec<FilePart>, IndexError> {
        let k = key_of(p);
        if k == "/" {
            return Err(IndexError::CannotDeleteRoot);
        }
        let node = self
            .nodes
            .get(&k)
            .cloned()
            .ok_or_else(|| IndexError::NotFound(norm(p)))?;

        let mut removed = Vec::new();
        self.walk_remove(&k, now, &mut removed);
        if let Some(parent_children) = self.children.get_mut(&key_of(&parent_of(&node.path))) {
            parent_children.remove(&k);
        }
        self.mark_changed();
        Ok(removed)
    }

    fn walk_remove(&mut self, key: &str, now: i64, removed: &mut Vec<FilePart>) {
        let Some(nd) = self.nodes.get(key).cloned() else {
            return;
        };
        if nd.is_dir() {
            let child_keys: Vec<String> = self
                .children
                .get(key)
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default();
            for c in child_keys {
                self.walk_remove(&c, now, removed);
            }
        } else if let Some(parts) = nd.parts {
            removed.extend(parts);
        }
        self.nodes.remove(key);
        self.children.remove(key);
        self.set_tombstone(key, now);
    }

    fn collect_subtree(&self, key: &str, out: &mut Vec<IndexNode>) {
        let Some(nd) = self.nodes.get(key) else {
            return;
        };
        out.push(nd.clone());
        if nd.is_dir()
            && let Some(children) = self.children.get(key)
        {
            for c in children {
                self.collect_subtree(c, out);
            }
        }
    }

    /// Move or rename a file or folder (metadata-only; nothing re-uploaded).
    pub fn move_entry(
        &mut self,
        from: &str,
        to: &str,
        overwrite: bool,
    ) -> Result<Vec<FilePart>, IndexError> {
        self.move_entry_at(from, to, overwrite, now_millis())
    }

    pub fn move_entry_at(
        &mut self,
        from: &str,
        to: &str,
        overwrite: bool,
        now: i64,
    ) -> Result<Vec<FilePart>, IndexError> {
        let src = self
            .get(from)
            .cloned()
            .ok_or_else(|| IndexError::NotFound(norm(from)))?;
        let dst = norm(to);
        let src_key = key_of(from);
        let dst_key = key_of(&dst);

        if dst_key == src_key && src.path == dst {
            return Ok(Vec::new());
        }
        if src_key == "/"
            || dst_key == "/"
            || dst_key.starts_with(&format!("{src_key}/"))
            || src_key.starts_with(&format!("{dst_key}/"))
        {
            return Err(IndexError::InvalidMove);
        }
        let parent = self.get(&parent_of(&dst));
        match parent {
            Some(par) if par.is_dir() => {}
            _ => return Err(IndexError::NotFound(parent_of(&dst))),
        }

        let mut removed = Vec::new();
        if let Some(existing) = self.get(&dst)
            && dst_key != src_key
        {
            if existing.is_dir() != src.is_dir()
                || (existing.is_dir() && !self.list(&dst).is_empty())
            {
                return Err(IndexError::InvalidMove);
            }
            if !overwrite {
                return Err(IndexError::AlreadyExists(dst));
            }
            removed = self.remove_at(&dst, now)?;
        }

        let mut items = Vec::new();
        self.collect_subtree(&src_key, &mut items);
        let src_path = src.path.clone();

        for nd in &items {
            let k = key_of(&nd.path);
            self.nodes.remove(&k);
            self.children.remove(&k);
            self.set_tombstone(&k, now);
        }
        if let Some(parent_children) = self.children.get_mut(&key_of(&parent_of(&src_path))) {
            parent_children.remove(&src_key);
        }

        for mut nd in items {
            let suffix = &nd.path[src_path.len()..];
            nd.path = format!("{dst}{suffix}");
            let new_key = key_of(&nd.path);
            self.insert_internal(nd, now);
            self.clear_tombstone(&new_key);
        }
        self.mark_changed();
        Ok(removed)
    }

    /// Copy a file or folder (shares Telegram messages without re-uploading).
    pub fn copy_entry(
        &mut self,
        from: &str,
        to: &str,
        overwrite: bool,
    ) -> Result<Vec<FilePart>, IndexError> {
        self.copy_entry_at(from, to, overwrite, now_millis())
    }

    pub fn copy_entry_at(
        &mut self,
        from: &str,
        to: &str,
        overwrite: bool,
        now: i64,
    ) -> Result<Vec<FilePart>, IndexError> {
        let src = self
            .get(from)
            .cloned()
            .ok_or_else(|| IndexError::NotFound(norm(from)))?;
        let dst = norm(to);
        let src_key = key_of(from);
        let dst_key = key_of(&dst);
        if src_key == "/"
            || dst_key == "/"
            || src_key == dst_key
            || dst_key.starts_with(&format!("{src_key}/"))
            || src_key.starts_with(&format!("{dst_key}/"))
        {
            return Err(IndexError::InvalidMove);
        }
        if !self.get(&parent_of(&dst)).is_some_and(IndexNode::is_dir) {
            return Err(IndexError::NotFound(parent_of(&dst)));
        }

        let mut removed = Vec::new();
        if let Some(existing) = self.get(&dst) {
            if existing.is_dir() != src.is_dir()
                || (existing.is_dir() && !self.list(&dst).is_empty())
            {
                return Err(IndexError::InvalidMove);
            }
            if !overwrite {
                return Err(IndexError::AlreadyExists(dst));
            }
            removed = self.remove_at(&dst, now)?;
        }

        let src_path = src.path.clone();
        let mut items = Vec::new();
        self.collect_subtree(&key_of(from), &mut items);

        for mut nd in items {
            let suffix = &nd.path[src_path.len()..];
            nd.path = format!("{dst}{suffix}");
            let new_key = key_of(&nd.path);
            self.insert_internal(nd, now);
            self.clear_tombstone(&new_key);
        }
        self.mark_changed();
        Ok(removed)
    }

    /// Set of `tag_parte` still referenced by any file node in the index.
    pub fn used_tags(&self) -> HashSet<String> {
        let mut set = HashSet::new();
        for n in self.nodes.values() {
            if n.is_file() {
                for pt in n.file_parts() {
                    set.insert(tag_parte(pt));
                }
            }
        }
        set
    }

    pub fn stats(&self) -> IndexStats {
        let mut files = 0usize;
        let mut dirs = 0usize;
        let mut bytes = 0u64;
        for n in self.nodes.values() {
            if n.is_file() {
                files += 1;
                bytes += n.file_size();
            } else {
                dirs += 1;
            }
        }
        IndexStats {
            files,
            dirs: dirs.saturating_sub(1),
            bytes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_helpers_match_js() {
        assert_eq!(norm(""), "/");
        assert_eq!(norm("foo\\bar\\..\\baz/./qux/"), "/foo/baz/qux");
        assert_eq!(norm("/../../../a"), "/a");
        assert_eq!(key_of("/Photos/IMG.JPG"), "/photos/img.jpg");
        assert_eq!(parent_of("/"), "/");
        assert_eq!(parent_of("/a"), "/");
        assert_eq!(parent_of("/a/b/c.txt"), "/a/b");
        assert_eq!(base_of("/"), "");
        assert_eq!(base_of("/a/b/c.txt"), "c.txt");
    }

    #[test]
    fn overlapping_moves_and_copies_do_not_destroy_the_source() {
        let mut idx = IndexStore::new_in_memory();
        idx.mkdir("/Docs").unwrap();
        idx.put_file("/Docs/item", 0, vec![], None).unwrap();
        idx.mkdir("/Other").unwrap();
        idx.put_file("/Other/keep", 0, vec![], None).unwrap();
        let before = idx.to_document_at(0);
        assert!(idx.move_entry("/Docs/item", "/Docs", true).is_err());
        assert!(idx.copy_entry("/Docs/item", "/docs/ITEM", true).is_err());
        assert!(idx.copy_entry("/Docs", "/Docs/nested", true).is_err());
        assert!(idx.move_entry("/Docs", "/Other", true).is_err());
        assert_eq!(before, idx.to_document_at(0));
    }

    #[test]
    fn crud_move_copy_tombstones() {
        let mut idx = IndexStore::new_in_memory();
        idx.mkdir("/Docs").unwrap();
        idx.put_file(
            "/Docs/a.txt",
            10,
            vec![FilePart {
                msg_id: 42,
                size: 10,
                chat: None,
                dono: None,
                cx: None,
                thumb: None,
            }],
            Some(1000),
        )
        .unwrap();

        assert_eq!(idx.stats().files, 1);
        assert_eq!(idx.stats().dirs, 1);
        assert_eq!(idx.stats().bytes, 10);
        assert!(idx.used_tags().contains("tdc:42"));

        // Case-insensitive lookup
        assert_eq!(idx.get("/docs/A.TXT").unwrap().path, "/Docs/a.txt");

        // Move folder
        idx.move_entry("/Docs", "/Archive", false).unwrap();
        assert!(idx.get("/Docs").is_none());
        assert_eq!(idx.get("/Archive/a.txt").unwrap().file_size(), 10);
        assert!(idx.tombstone_at("/docs") > 0);
        assert!(idx.tombstone_at("/docs/a.txt") > 0);
        assert_eq!(idx.tombstone_at("/archive/a.txt"), 0);

        // Copy file shares part
        idx.copy_entry("/Archive/a.txt", "/Archive/b.txt", false)
            .unwrap();
        assert_eq!(idx.stats().files, 2);

        // Remove original; part is still used by copy
        let removed = idx.remove("/Archive/a.txt").unwrap();
        assert_eq!(removed.len(), 1);
        assert!(idx.used_tags().contains("tdc:42"));
    }
}
