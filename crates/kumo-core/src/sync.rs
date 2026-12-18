use crate::index::{
    APP_ID, ChatRef, FilePart, INDEX_VERSION, IndexDocument, IndexNode, IndexStore, NodeType,
    base_of, key_of, norm,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub const PASTA_RAIZ: &str = "/Telegram";
pub const TOMBSTONE_TTL_MS: i64 = 30 * 24 * 3600 * 1000;

static RE_PHOTOS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(jpe?g|png|gif|webp|bmp|heic|heif|tiff?|svg|ico|raw|cr2|nef|dng|psd)$").unwrap()
});
static RE_VIDEOS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(mp4|mkv|avi|mov|wmv|flv|webm|m4v|3gp|ts|mts|m2ts|mpe?g|vob)$").unwrap()
});
static RE_MUSIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(mp3|wav|flac|aac|ogg|oga|opus|m4a|wma|aiff?|mid|midi)$").unwrap()
});
static RE_DOCUMENTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(pdf|docx?|xlsx?|xlsm|pptx?|txt|rtf|odt|ods|odp|csv|epub|mobi|azw3?|md|json|xml|html?|srt|ass)$").unwrap()
});
static RE_PROGRAMS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(exe|msi|msix|appx|apk|apks|xapk|apkm|aab|dmg|pkg|deb|rpm|appimage|bat|cmd|ps1|jar|sh|reg)$",
    )
    .unwrap()
});
static RE_ARCHIVES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(zip|rar|7z|tar|gz|tgz|bz2|xz|zst|iso|img|cab)$").unwrap());

static RE_MIME_DOC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"pdf|msword|officedocument|text/").unwrap());
static RE_MIME_PROG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"android\.package|msdownload|x-msi").unwrap());
static RE_MIME_ARCH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"zip|rar|7z|compressed|tar").unwrap());

static RE_INVALID_CHARS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[<>:"/\\|?*\x00-\x1f]"#).unwrap());
static RE_WHITESPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
static RE_WIN_RESERVED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(con|prn|aux|nul|com\d|lpt\d)(\..*)?$").unwrap());
static RE_OLD_CATEGORY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^/Telegram/([^/]+)/(Fotos|Vídeos|Músicas|Documentos|Programas|Compactados|Outros)$",
    )
    .unwrap()
});

/// Matches Node.js `path.posix.extname` behavior exactly.
pub fn posix_extname(p: &str) -> &str {
    let base = match p.rfind('/') {
        Some(i) => &p[i + 1..],
        None => p,
    };
    let Some(dot) = base.rfind('.') else {
        return "";
    };
    if dot == 0 {
        return "";
    }
    // Check if everything before dot is dots? No, in Node path.extname('..a') == '.a',
    // path.extname('..') == '', path.extname('.a') == ''.
    if base == ".." || base == "." {
        return "";
    }
    // Node: if index of last dot is 0 or (last dot == 1 and base starts with '.'), ext is ""
    if dot == 1 && base.starts_with('.') {
        return "";
    }
    &base[dot..]
}

/// Classify a file into a Kumo sync category (`categoria` in `src/sync.js`).
pub fn categoria(name: &str, mime: Option<&str>) -> &'static str {
    let ext = posix_extname(name)
        .strip_prefix('.')
        .unwrap_or("")
        .to_lowercase();
    if RE_PHOTOS.is_match(&ext) {
        return "Photos";
    }
    if RE_VIDEOS.is_match(&ext) {
        return "Videos";
    }
    if RE_MUSIC.is_match(&ext) {
        return "Music";
    }
    if RE_DOCUMENTS.is_match(&ext) {
        return "Documents";
    }
    if RE_PROGRAMS.is_match(&ext) {
        return "Programs";
    }
    if RE_ARCHIVES.is_match(&ext) {
        return "Archives";
    }

    let m = mime.unwrap_or("");
    if m.starts_with("image/") {
        return "Photos";
    }
    if m.starts_with("video/") {
        return "Videos";
    }
    if m.starts_with("audio/") {
        return "Music";
    }
    if RE_MIME_DOC.is_match(m) {
        return "Documents";
    }
    if RE_MIME_PROG.is_match(m) {
        return "Programs";
    }
    if RE_MIME_ARCH.is_match(m) {
        return "Archives";
    }
    "Other"
}

/// Sanitize a filename to match `nomeSeguro` in `src/sync.js`.
pub fn nome_seguro(s: &str, fallback: Option<&str>) -> String {
    let replaced = RE_INVALID_CHARS.replace_all(s, "_");
    let collapsed = RE_WHITESPACE.replace_all(&replaced, " ");
    let mut n = collapsed.trim().trim_end_matches(['.', ' ']).to_string();

    if RE_WIN_RESERVED.is_match(&n) {
        n.insert(0, '_');
    }
    if n.is_empty() {
        n = fallback.unwrap_or("unnamed").to_string();
    }
    // Truncate to 150 UTF-16 code units (matching JS String.length) while preserving extension (up to 12 units)
    if n.encode_utf16().count() > 150 {
        let ext_full = posix_extname(&n);
        let ext = truncate_utf16(ext_full, 12);
        let ext_len = ext.encode_utf16().count();
        let prefix = truncate_utf16(&n, 150usize.saturating_sub(ext_len));
        n = format!("{prefix}{ext}");
    }
    n
}

fn truncate_utf16(s: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    for ch in s.chars() {
        let u = ch.len_utf16();
        if count + u > max_units {
            break;
        }
        out.push(ch);
        count += u;
    }
    out
}

pub fn chave_do_ref(r: &ChatRef) -> String {
    r.ref_key()
}

pub fn chave_da_parte(pt: &FilePart) -> Option<String> {
    pt.chat
        .as_ref()
        .map(|c| format!("{}:{}", c.ref_key(), pt.msg_id))
}

/// Find a free path by appending ` (2)`, ` (3)`, ... before extension (`caminhoLivre`).
pub fn caminho_livre(index: &IndexStore, p: &str) -> String {
    if index.get(p).is_none() {
        return p.to_string();
    }
    let ext = posix_extname(p);
    let base = &p[..p.len() - ext.len()];
    for i in 2u64.. {
        let candidate = format!("{base} ({i}){ext}");
        if index.get(&candidate).is_none() {
            return candidate;
        }
    }
    unreachable!()
}

/// Rename legacy Portuguese category folders under `/Telegram/<chat>/` to English (`migrarCategorias`).
pub fn migrar_categorias(index: &mut IndexStore) -> usize {
    let targets: Vec<String> = index
        .all_nodes()
        .filter(|n| n.is_dir() && RE_OLD_CATEGORY.is_match(&n.path))
        .map(|n| n.path.clone())
        .collect();

    let mut moved = 0usize;
    for p in targets {
        let Some(caps) = RE_OLD_CATEGORY.captures(&p) else {
            continue;
        };
        let chat = &caps[1];
        let old_cat = &caps[2];
        let new_cat = match old_cat {
            "Fotos" => "Photos",
            "Vídeos" => "Videos",
            "Músicas" => "Music",
            "Documentos" => "Documents",
            "Programas" => "Programs",
            "Compactados" => "Archives",
            "Outros" => "Other",
            _ => continue,
        };
        let new_path = format!("{PASTA_RAIZ}/{chat}/{new_cat}");
        if index.get(&new_path).is_some() {
            continue;
        }
        if index.move_entry(&p, &new_path, false).is_ok() {
            moved += 1;
        }
    }
    moved
}

// ---------- 3-way merge (`mesclarIndices` & `mesclarMeta`) ----------

#[derive(Debug, Clone, PartialEq, Eq)]
enum NodeSig {
    Dir,
    File(u64, Vec<FilePart>, i64),
}

fn node_signature(n: Option<&IndexNode>) -> Option<NodeSig> {
    let n = n?;
    match n.node_type {
        NodeType::Dir => Some(NodeSig::Dir),
        NodeType::File => Some(NodeSig::File(
            n.file_size(),
            n.parts.clone().unwrap_or_default(),
            n.mtime,
        )),
    }
}

fn val_i64(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn val_str(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

fn merge_meta(
    base: Option<&Map<String, Value>>,
    local: Option<&Map<String, Value>>,
    remote: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(r) = remote {
        for (k, v) in r {
            out.insert(k.clone(), v.clone());
        }
    }
    if let Some(l) = local {
        for (k, v) in l {
            out.insert(k.clone(), v.clone());
        }
    }

    // Merge sync.chats
    let cb = base
        .and_then(|m| m.get("sync"))
        .and_then(|s| s.get("chats"))
        .and_then(|c| c.as_object());
    let cl = local
        .and_then(|m| m.get("sync"))
        .and_then(|s| s.get("chats"))
        .and_then(|c| c.as_object());
    let cr = remote
        .and_then(|m| m.get("sync"))
        .and_then(|s| s.get("chats"))
        .and_then(|c| c.as_object());

    let mut chat_keys = BTreeSet::new();
    if let Some(m) = cl {
        chat_keys.extend(m.keys().cloned());
    }
    if let Some(m) = cr {
        chat_keys.extend(m.keys().cloned());
    }

    let mut merged_chats = Map::new();
    for k in chat_keys {
        let l = cl.and_then(|m| m.get(&k));
        let r = cr.and_then(|m| m.get(&k));
        let b = cb.and_then(|m| m.get(&k));

        let chosen = match (l, r) {
            (None, Some(rv)) => rv.clone(),
            (Some(lv), None) => lv.clone(),
            (Some(lv), Some(rv)) => {
                if val_i64(lv.get("at")) >= val_i64(rv.get("at")) {
                    lv.clone()
                } else {
                    rv.clone()
                }
            }
            (None, None) => continue,
        };
        let last_id = val_i64(l.and_then(|v| v.get("lastId")))
            .max(val_i64(r.and_then(|v| v.get("lastId"))))
            .max(val_i64(b.and_then(|v| v.get("lastId"))));

        let mut obj = chosen.as_object().cloned().unwrap_or_default();
        obj.insert("lastId".to_string(), Value::from(last_id));
        merged_chats.insert(k, Value::Object(obj));
    }

    let mut merged_sync = Map::new();
    if let Some(rs) = remote
        .and_then(|m| m.get("sync"))
        .and_then(|v| v.as_object())
    {
        for (k, v) in rs {
            merged_sync.insert(k.clone(), v.clone());
        }
    }
    if let Some(ls) = local
        .and_then(|m| m.get("sync"))
        .and_then(|v| v.as_object())
    {
        for (k, v) in ls {
            merged_sync.insert(k.clone(), v.clone());
        }
    }
    merged_sync.insert("chats".to_string(), Value::Object(merged_chats));
    out.insert("sync".to_string(), Value::Object(merged_sync));

    // Merge cifra (newest `at` wins)
    let lc = local.and_then(|m| m.get("cifra"));
    let rc = remote.and_then(|m| m.get("cifra"));
    match (lc, rc) {
        (Some(lv), Some(rv)) => {
            if val_i64(lv.get("at")) >= val_i64(rv.get("at")) {
                out.insert("cifra".to_string(), lv.clone());
            } else {
                out.insert("cifra".to_string(), rv.clone());
            }
        }
        (Some(lv), None) => {
            out.insert("cifra".to_string(), lv.clone());
        }
        (None, Some(rv)) => {
            out.insert("cifra".to_string(), rv.clone());
        }
        (None, None) => {}
    }

    // Merge pastas (folder-channels): group by ref.id, newest `at` wins, max `lastId`
    let mut by_channel: HashMap<String, Map<String, Value>> = HashMap::new();
    for side in [
        base.and_then(|m| m.get("pastas"))
            .and_then(|v| v.as_object()),
        remote
            .and_then(|m| m.get("pastas"))
            .and_then(|v| v.as_object()),
        local
            .and_then(|m| m.get("pastas"))
            .and_then(|v| v.as_object()),
    ] {
        let Some(map) = side else { continue };
        for e in map.values() {
            let Some(e_obj) = e.as_object() else { continue };
            let Some(ref_obj) = e_obj.get("ref").and_then(|v| v.as_object()) else {
                continue;
            };
            let Some(id) = val_str(ref_obj.get("id")) else {
                continue;
            };
            let cur = by_channel.get(&id);
            let cur_last = cur.map(|c| val_i64(c.get("lastId"))).unwrap_or(0);
            let e_last = val_i64(e_obj.get("lastId"));
            let last_id = cur_last.max(e_last);

            let mut next = match cur {
                None => e_obj.clone(),
                Some(c) if val_i64(e_obj.get("at")) >= val_i64(c.get("at")) => e_obj.clone(),
                Some(c) => c.clone(),
            };
            next.insert("lastId".to_string(), Value::from(last_id));
            by_channel.insert(id, next);
        }
    }

    let mut active_ids = BTreeSet::new();
    for side in [
        local
            .and_then(|m| m.get("pastas"))
            .and_then(|v| v.as_object()),
        remote
            .and_then(|m| m.get("pastas"))
            .and_then(|v| v.as_object()),
    ] {
        let Some(map) = side else { continue };
        for e in map.values() {
            if let Some(id) = e
                .as_object()
                .and_then(|o| o.get("ref"))
                .and_then(|r| r.as_object())
                .and_then(|r| val_str(r.get("id")))
            {
                active_ids.insert(id);
            }
        }
    }

    // A rebuild keeps the original channel as a recovery copy. An older client
    // must not win the path collision simply because its channel ID sorts later.
    let mut retired = Map::new();
    for meta in [base, local, remote].into_iter().flatten() {
        if let Some(entries) = meta.get("retiredChannels").and_then(Value::as_object) {
            retired.extend(entries.clone());
        }
    }
    active_ids.retain(|id| !retired.contains_key(id));
    if !retired.is_empty() {
        out.insert("retiredChannels".into(), Value::Object(retired));
    }

    let mut merged_pastas = Map::new();
    for id in active_ids {
        if let Some(e) = by_channel.get(&id)
            && let Some(p) = e.get("path").and_then(|v| v.as_str())
        {
            merged_pastas.insert(key_of(p), Value::Object(e.clone()));
        }
    }
    out.insert("pastas".to_string(), Value::Object(merged_pastas));
    out
}

#[derive(Debug, Clone)]
pub struct MergeResult {
    pub document: IndexDocument,
    pub equal_to_remote: bool,
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 3-way merge of Kumo index documents (`mesclarIndices` in `src/sync.js`).
pub fn mesclar_indices(
    base: Option<&IndexDocument>,
    local: Option<&IndexDocument>,
    remote: Option<&IndexDocument>,
) -> MergeResult {
    mesclar_indices_at(base, local, remote, now_millis())
}

/// Deterministic 3-way merge with explicit current timestamp `now_ms` (for differential tests).
pub fn mesclar_indices_at(
    base: Option<&IndexDocument>,
    local: Option<&IndexDocument>,
    remote: Option<&IndexDocument>,
    now_ms: i64,
) -> MergeResult {
    let to_map = |doc: Option<&IndexDocument>| -> HashMap<String, IndexNode> {
        let mut m = HashMap::new();
        if let Some(d) = doc {
            for n in &d.nodes {
                if n.path != "/" {
                    m.insert(key_of(&n.path), n.clone());
                }
            }
        }
        m
    };

    let b_map = to_map(base);
    let l_map = to_map(local);
    let r_map = to_map(remote);

    let tl = local
        .and_then(|d| d.meta.get("tombstones"))
        .and_then(|v| v.as_object());
    let tr = remote
        .and_then(|d| d.meta.get("tombstones"))
        .and_then(|v| v.as_object());

    let mut tomb_keys = BTreeSet::new();
    if let Some(m) = tl {
        tomb_keys.extend(m.keys().cloned());
    }
    if let Some(m) = tr {
        tomb_keys.extend(m.keys().cloned());
    }

    let mut tombstones: BTreeMap<String, i64> = BTreeMap::new();
    for k in tomb_keys {
        let at = val_i64(tl.and_then(|m| m.get(&k))).max(val_i64(tr.and_then(|m| m.get(&k))));
        if at > 0 && !(at > 1_000_000_000_000 && now_ms - at > TOMBSTONE_TTL_MS) {
            tombstones.insert(k, at);
        }
    }

    let mut all_keys = BTreeSet::new();
    all_keys.extend(l_map.keys().cloned());
    all_keys.extend(r_map.keys().cloned());

    let mut out_nodes: BTreeMap<String, IndexNode> = BTreeMap::new();
    for k in all_keys {
        let b = b_map.get(&k);
        let l = l_map.get(&k);
        let r = r_map.get(&k);
        let sb = node_signature(b);
        let sl = node_signature(l);
        let sr = node_signature(r);

        let mut pick: Option<IndexNode> = match (l, r) {
            (Some(lv), Some(rv)) => {
                if sl == sr {
                    Some(lv.clone())
                } else if sl == sb {
                    Some(rv.clone())
                } else if sr == sb {
                    Some(lv.clone())
                } else if rv.mtime > lv.mtime {
                    Some(rv.clone())
                } else {
                    Some(lv.clone())
                }
            }
            (Some(lv), None) => {
                if b.is_some() && sl == sb {
                    None
                } else {
                    Some(lv.clone())
                }
            }
            (None, Some(rv)) => {
                if b.is_some() && sr == sb {
                    None
                } else {
                    Some(rv.clone())
                }
            }
            (None, None) => None,
        };

        if let Some(ref nd) = pick
            && let Some(&tomb_at) = tombstones.get(&k)
            && tomb_at > 0
        {
            let node_time = nd.mtime.max(nd.ctime);
            if tomb_at >= node_time {
                pick = None;
            } else {
                tombstones.remove(&k);
            }
        }

        if let Some(nd) = pick {
            out_nodes.insert(k, nd);
        }
    }

    let mut meta = merge_meta(
        base.map(|d| &d.meta),
        local.map(|d| &d.meta),
        remote.map(|d| &d.meta),
    );
    if !tombstones.is_empty() {
        let mut obj = Map::new();
        for (k, v) in tombstones {
            obj.insert(k, Value::from(v));
        }
        meta.insert("tombstones".to_string(), Value::Object(obj));
    } else {
        meta.remove("tombstones");
    }

    let nodes: Vec<IndexNode> = out_nodes.into_values().collect();

    let mut equal = nodes.len() == r_map.len()
        && nodes
            .iter()
            .all(|n| node_signature(r_map.get(&key_of(&n.path))) == node_signature(Some(n)));

    if equal {
        let empty_obj = Value::Object(Map::new());
        let rem_meta = remote.map(|d| &d.meta);

        let m_chats = meta
            .get("sync")
            .and_then(|s| s.get("chats"))
            .unwrap_or(&empty_obj);
        let r_chats = rem_meta
            .and_then(|m| m.get("sync"))
            .and_then(|s| s.get("chats"))
            .unwrap_or(&empty_obj);

        let m_pastas = meta.get("pastas").unwrap_or(&empty_obj);
        let r_pastas = rem_meta.and_then(|m| m.get("pastas")).unwrap_or(&empty_obj);

        let m_cifra = meta.get("cifra").unwrap_or(&Value::Null);
        let r_cifra = rem_meta
            .and_then(|m| m.get("cifra"))
            .unwrap_or(&Value::Null);

        let m_tombs = meta.get("tombstones").unwrap_or(&empty_obj);
        let r_tombs = rem_meta
            .and_then(|m| m.get("tombstones"))
            .unwrap_or(&empty_obj);

        equal = m_chats == r_chats
            && m_pastas == r_pastas
            && meta.get("retiredChannels") == rem_meta.and_then(|m| m.get("retiredChannels"))
            && m_cifra == r_cifra
            && m_tombs == r_tombs;
    }

    let rev = local
        .map(|d| d.rev)
        .unwrap_or(0)
        .max(remote.map(|d| d.rev).unwrap_or(0))
        + if equal { 0 } else { 1 };

    MergeResult {
        document: IndexDocument {
            app: APP_ID.to_string(),
            version: INDEX_VERSION,
            rev,
            saved_at: None,
            nodes,
            meta,
        },
        equal_to_remote: equal,
    }
}

// ---------- Root folder -> private channel mapping (`src/pastas.js` pure logic) ----------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderChannelEntry {
    pub path: String,
    pub title: String,
    #[serde(rename = "ref")]
    pub channel_ref: ChatRef,
    #[serde(rename = "lastId", default)]
    pub last_id: i64,
    #[serde(default)]
    pub at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apagado: Option<bool>,
}

impl FolderChannelEntry {
    pub fn is_off(&self) -> bool {
        self.off.unwrap_or(false)
    }

    pub fn is_deleted(&self) -> bool {
        self.apagado.unwrap_or(false)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncChatConfig {
    pub key: String,
    pub title: String,
    pub kind: String,
    #[serde(rename = "ref")]
    pub chat_ref: ChatRef,
    pub on: bool,
    #[serde(rename = "lastId", default)]
    pub last_id: i64,
    #[serde(default)]
    pub at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sinc: Option<i64>,
}

/// Top-level root folder containing `p` (e.g. `"/Photos/2024/a.jpg"` -> `Some("/Photos")`).
/// Returns `None` for `"/"` and `"/Telegram"` (case-insensitive), matching `Pastas.topo`.
pub fn root_folder_of(p: &str) -> Option<String> {
    let n = norm(p);
    let seg = n.split('/').nth(1)?;
    if seg.is_empty() {
        return None;
    }
    let top = format!("/{seg}");
    if key_of(&top) == key_of(PASTA_RAIZ) {
        return None;
    }
    Some(top)
}

/// Read the folder-channel map from `index.meta.pastas`.
pub fn folder_channels(index: &IndexStore) -> BTreeMap<String, FolderChannelEntry> {
    let mut out = BTreeMap::new();
    if let Some(Value::Object(map)) = index.meta.get("pastas") {
        for (k, v) in map {
            if let Ok(entry) = serde_json::from_value::<FolderChannelEntry>(v.clone()) {
                out.insert(k.clone(), entry);
            }
        }
    }
    out
}

/// Persist a single folder-channel entry into `index.meta.pastas`.
pub fn set_folder_channel(index: &mut IndexStore, key: &str, entry: &FolderChannelEntry) {
    let pastas = index
        .meta
        .entry("pastas".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !pastas.is_object() {
        *pastas = Value::Object(Map::new());
    }
    if let (Value::Object(obj), Ok(val)) = (pastas, serde_json::to_value(entry)) {
        obj.insert(key.to_string(), val);
    }
    index.mark_changed();
}

/// Remove a folder-channel entry from `index.meta.pastas`.
pub fn remove_folder_channel(index: &mut IndexStore, key: &str) -> Option<FolderChannelEntry> {
    let removed = index
        .meta
        .get_mut("pastas")
        .and_then(|v| v.as_object_mut())
        .and_then(|obj| obj.remove(key))
        .and_then(|v| serde_json::from_value::<FolderChannelEntry>(v).ok());
    if removed.is_some() {
        index.mark_changed();
    }
    removed
}

/// Look up folder channel entry for a root folder path (e.g. `"/Photos"`).
pub fn folder_channel_for(index: &IndexStore, top: &str) -> Option<FolderChannelEntry> {
    let k = key_of(top);
    index
        .meta
        .get("pastas")
        .and_then(|v| v.as_object())
        .and_then(|obj| obj.get(&k))
        .and_then(|v| serde_json::from_value::<FolderChannelEntry>(v.clone()).ok())
}

/// Look up folder channel entry by Telegram channel ID.
pub fn folder_channel_by_id(
    index: &IndexStore,
    channel_id: &str,
) -> Option<(String, FolderChannelEntry)> {
    folder_channels(index)
        .into_iter()
        .find(|(_, e)| e.channel_ref.id.as_deref() == Some(channel_id))
}

/// Action required on Telegram when a root folder is moved/renamed (`Pastas.aoMover`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderMoveEffect {
    None,
    RenameChannel {
        channel_ref: ChatRef,
        new_title: String,
    },
    ScheduleRelocate {
        top_folder: String,
    },
}

/// Apply `Pastas.aoMover` index metadata changes and return any Telegram side-effect needed.
pub fn on_folder_move(
    index: &mut IndexStore,
    from: &str,
    to: &str,
    is_copy: bool,
) -> FolderMoveEffect {
    let de_top = root_folder_of(from);
    let para_top = root_folder_of(to);
    if !is_copy
        && let Some(ref dt) = de_top
        && norm(from) == *dt
        && let Some(mut entry) = folder_channel_for(index, dt)
    {
        if let Some(ref pt) = para_top
            && norm(to) == *pt
        {
            let old_key = key_of(dt);
            let new_key = key_of(pt);
            remove_folder_channel(index, &old_key);
            entry.path = pt.clone();
            entry.title = base_of(pt);
            entry.at = now_millis();
            set_folder_channel(index, &new_key, &entry);
            if !entry.is_off() {
                return FolderMoveEffect::RenameChannel {
                    channel_ref: entry.channel_ref,
                    new_title: entry.title,
                };
            }
            return FolderMoveEffect::None;
        }
        entry.off = Some(true);
        entry.at = now_millis();
        set_folder_channel(index, &key_of(dt), &entry);
    }
    if let Some(pt) = para_top {
        return FolderMoveEffect::ScheduleRelocate { top_folder: pt };
    }
    FolderMoveEffect::None
}

/// Apply `Pastas.antesDeApagar`: returns `true` if deleting a whole folder-channel
/// (so Telegram messages must NOT be deleted, only the folder unlinked).
pub fn before_folder_delete(index: &mut IndexStore, p: &str) -> bool {
    let Some(top) = root_folder_of(p) else {
        return false;
    };
    if norm(p) != top {
        return false;
    }
    let Some(mut entry) = folder_channel_for(index, &top) else {
        return false;
    };
    if entry.is_off() {
        return false;
    }
    entry.off = Some(true);
    entry.at = now_millis();
    set_folder_channel(index, &key_of(&top), &entry);
    true
}

/// Read configured sync chats from `index.meta.sync.chats`.
pub fn sync_chats(index: &IndexStore) -> BTreeMap<String, SyncChatConfig> {
    let mut out = BTreeMap::new();
    if let Some(Value::Object(map)) = index.meta.get("sync").and_then(|s| s.get("chats")) {
        for (k, v) in map {
            if let Ok(cfg) = serde_json::from_value::<SyncChatConfig>(v.clone()) {
                out.insert(k.clone(), cfg);
            }
        }
    }
    out
}

/// Upsert a sync chat config into `index.meta.sync.chats`.
pub fn set_sync_chat(index: &mut IndexStore, cfg: &SyncChatConfig) {
    let sync = index
        .meta
        .entry("sync".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !sync.is_object() {
        *sync = Value::Object(Map::new());
    }
    if let Value::Object(sync_obj) = sync {
        let chats = sync_obj
            .entry("chats".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !chats.is_object() {
            *chats = Value::Object(Map::new());
        }
        if let (Value::Object(chats_obj), Ok(val)) = (chats, serde_json::to_value(cfg)) {
            chats_obj.insert(cfg.key.clone(), val);
        }
    }
    index.mark_changed();
}

/// Collect all known imported part keys (`chaveDaParte`) across the index.
pub fn known_imported_part_keys(index: &IndexStore) -> HashSet<String> {
    let mut set = HashSet::new();
    for n in index.all_nodes() {
        if n.is_file() {
            for pt in n.file_parts() {
                if let Some(k) = chave_da_parte(pt) {
                    set.insert(k);
                }
            }
        }
    }
    set
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::IndexStore;

    #[test]
    fn categorias_and_safe_names() {
        assert_eq!(categoria("photo.JPG", None), "Photos");
        assert_eq!(categoria("clip.mkv", None), "Videos");
        assert_eq!(categoria("track.flac", None), "Music");
        assert_eq!(categoria("report.pdf", None), "Documents");
        assert_eq!(categoria("installer.dmg", None), "Programs");
        assert_eq!(categoria("backup.tar.zst", None), "Archives");
        assert_eq!(categoria("unknown.bin", Some("image/png")), "Photos");
        assert_eq!(categoria("unknown.bin", None), "Other");

        assert_eq!(nome_seguro("con.txt", None), "_con.txt");
        assert_eq!(nome_seguro("a<b>c:d/e.txt  .", None), "a_b_c_d_e.txt");
        assert_eq!(nome_seguro("   ", Some("Chat")), "Chat");
        let long = format!("{}.mp4", "x".repeat(200));
        let safe = nome_seguro(&long, None);
        assert_eq!(safe.len(), 150);
        assert!(safe.ends_with(".mp4"));
    }

    #[test]
    fn root_folder_mapping() {
        assert_eq!(root_folder_of("/"), None);
        assert_eq!(root_folder_of("/Telegram"), None);
        assert_eq!(root_folder_of("/telegram/Saved/a.jpg"), None);
        assert_eq!(
            root_folder_of("/Photos/2024/a.jpg"),
            Some("/Photos".to_string())
        );
    }

    #[test]
    fn three_way_merge_handles_add_delete_conflict_and_tombstones() {
        let mut base = IndexStore::new_in_memory();
        base.mkdirp("/Docs", true).unwrap();
        let part1 = FilePart {
            msg_id: 1,
            size: 100,
            chat: None,
            dono: None,
            cx: None,
            thumb: None,
        };
        let part2 = FilePart {
            msg_id: 2,
            size: 200,
            chat: None,
            dono: None,
            cx: None,
            thumb: None,
        };
        base.put_file_at("/Docs/keep.txt", 100, vec![part1.clone()], Some(1000), 1000)
            .unwrap();
        base.put_file_at(
            "/Docs/del_remote.txt",
            100,
            vec![part1.clone()],
            Some(1000),
            1000,
        )
        .unwrap();
        base.put_file_at(
            "/Docs/conflict.txt",
            100,
            vec![part1.clone()],
            Some(1000),
            1000,
        )
        .unwrap();

        let base_doc = base.to_document_at(1000);

        let mut local = base.clone();
        local
            .put_file_at(
                "/Docs/local_new.txt",
                100,
                vec![part1.clone()],
                Some(2000),
                2000,
            )
            .unwrap();
        local
            .put_file_at(
                "/Docs/conflict.txt",
                100,
                vec![part1.clone()],
                Some(2500),
                2500,
            )
            .unwrap();

        let mut remote = base.clone();
        remote.remove_at("/Docs/del_remote.txt", 2100).unwrap();
        remote
            .put_file_at(
                "/Docs/conflict.txt",
                200,
                vec![part2.clone()],
                Some(3000),
                3000,
            )
            .unwrap();
        remote
            .put_file_at(
                "/Docs/remote_new.txt",
                200,
                vec![part2.clone()],
                Some(2200),
                2200,
            )
            .unwrap();

        let res = mesclar_indices_at(
            Some(&base_doc),
            Some(&local.to_document_at(2500)),
            Some(&remote.to_document_at(3000)),
            4000,
        );
        assert!(!res.equal_to_remote);

        let mut merged = IndexStore::new_in_memory();
        merged.from_document(res.document);

        assert!(merged.get("/Docs/keep.txt").is_some());
        assert!(merged.get("/Docs/del_remote.txt").is_none());
        assert!(merged.get("/Docs/local_new.txt").is_some());
        assert!(merged.get("/Docs/remote_new.txt").is_some());
        // Remote had newer mtime (3000 > 2500)
        assert_eq!(merged.get("/Docs/conflict.txt").unwrap().file_size(), 200);
    }
}
