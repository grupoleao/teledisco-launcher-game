//! Índice próprio do CloudStage: árvore de pastas/arquivos → mensagens do Telegram.
//!
//! Persistido em `cloud_index.json` (formato do CloudStage, `app: "cloudstage"`).
//! Cada arquivo guarda uma lista de `CloudPart` com os identificadores reais
//! (`msg_id`, `chat`, e opcionalmente `doc_id`/`access_hash`/`file_reference`/`dc_id`)
//! necessários para baixar depois, sem reindexar nem reenviar.

use crate::media::{ChatRef, DocumentInfo};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

/// Nome do arquivo de índice local.
pub const CLOUD_INDEX_FILE: &str = "cloud_index.json";
/// Versão do formato do índice do CloudStage.
pub const INDEX_VERSION: u32 = 1;

/// Quem enviou o arquivo: o CloudStage ou o Xerife.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    #[default]
    Cloudstage,
    Xerife,
}

/// Uma parte de um arquivo = uma mensagem do Telegram.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudPart {
    pub msg_id: i64,
    pub size: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<ChatRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
    /// IV da criptografia (presente em arquivos cifrados enviados pelo Xerife).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cx: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_hash: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_reference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dc_id: Option<i32>,
}

/// Um nó da árvore (pasta ou arquivo).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum IndexNode {
    Dir {
        path: String,
        mtime: i64,
        ctime: i64,
    },
    File {
        path: String,
        size: i64,
        mtime: i64,
        ctime: i64,
        #[serde(default)]
        parts: Vec<CloudPart>,
        #[serde(default)]
        origin: Origin,
    },
}

impl IndexNode {
    pub fn path(&self) -> &str {
        match self {
            IndexNode::Dir { path, .. } | IndexNode::File { path, .. } => path,
        }
    }

    pub fn is_file(&self) -> bool {
        matches!(self, IndexNode::File { .. })
    }
}

/// Estado de sincronização por canal (cursor incremental).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChannelState {
    #[serde(default)]
    pub last_id: i64,
    #[serde(default)]
    pub title: String,
}

/// Metadados do índice.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexMeta {
    /// Cursor por canal (chave = `chat_key`).
    #[serde(default)]
    pub channels: std::collections::HashMap<String, ChannelState>,
    /// Cofre de criptografia do Xerife (passthrough, para abrir arquivos cifrados).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cifra: Option<serde_json::Value>,
}

/// O índice completo.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudIndex {
    pub app: String,
    pub version: u32,
    pub rev: u64,
    pub saved_at: i64,
    pub nodes: Vec<IndexNode>,
    #[serde(default)]
    pub meta: IndexMeta,
}

impl CloudIndex {
    pub fn new() -> Self {
        CloudIndex {
            app: "cloudstage".to_string(),
            version: INDEX_VERSION,
            rev: 0,
            saved_at: unix_now_ms(),
            nodes: vec![IndexNode::Dir {
                path: "/".to_string(),
                mtime: 0,
                ctime: 0,
            }],
            meta: IndexMeta::default(),
        }
    }

    pub fn load(path: &Path) -> Result<CloudIndex, crate::error::Error> {
        let content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(CloudIndex::new()),
            Err(e) => return Err(crate::error::Error::Io(e)),
        };
        let index: CloudIndex = serde_json::from_str(&content).map_err(crate::error::Error::Json)?;
        Ok(index)
    }

    /// Salva de forma atômica (escreve `.tmp` e renomeia).
    pub fn save(&mut self, path: &Path) -> Result<(), crate::error::Error> {
        self.saved_at = unix_now_ms();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(crate::error::Error::Io)?;
            }
        }
        let json = serde_json::to_string_pretty(self).map_err(crate::error::Error::Json)?;
        let tmp = tmp_path(path);
        std::fs::write(&tmp, json.as_bytes()).map_err(crate::error::Error::Io)?;
        std::fs::rename(&tmp, path).map_err(crate::error::Error::Io)?;
        Ok(())
    }

    /// Garante que a pasta (e ancestrais) existem como `Dir`.
    pub fn ensure_dir(&mut self, path: &str) {
        let n = normalize_path(path);
        if n == "/" {
            return;
        }
        let mut acc = String::from("/");
        for seg in n.trim_start_matches('/').split('/').filter(|s| !s.is_empty()) {
            if acc == "/" {
                acc.push_str(seg);
            } else {
                acc.push('/');
                acc.push_str(seg);
            }
            let key = key_of(&acc);
            if self.nodes.iter().any(|nd| key_of(nd.path()) == key) {
                continue;
            }
            self.nodes.push(IndexNode::Dir {
                path: acc.clone(),
                mtime: unix_now_ms(),
                ctime: unix_now_ms(),
            });
        }
    }

    /// Insere ou substitui um arquivo com suas partes.
    pub fn upsert_file(
        &mut self,
        path: &str,
        size: i64,
        parts: Vec<CloudPart>,
        mtime: i64,
        origin: Origin,
    ) {
        let n = normalize_path(path);
        let parent = parent_of(&n);
        self.ensure_dir(&parent);
        let node = IndexNode::File {
            path: n.clone(),
            size,
            mtime,
            ctime: mtime,
            parts,
            origin,
        };
        let key = key_of(&n);
        match self.nodes.iter().position(|nd| key_of(nd.path()) == key) {
            Some(i) => self.nodes[i] = node,
            None => self.nodes.push(node),
        }
        self.rev = self.rev.saturating_add(1);
    }

    /// Remove um arquivo ou pasta (recursivo). Devolve as partes removidas.
    pub fn remove(&mut self, path: &str) -> Vec<CloudPart> {
        let k = key_of(&normalize_path(path));
        if k == "/" {
            return Vec::new();
        }
        let mut removed = Vec::new();
        let to_remove: Vec<String> = self
            .nodes
            .iter()
            .filter(|nd| {
                let nk = key_of(nd.path());
                nk == k || nk.starts_with(&format!("{k}/"))
            })
            .map(|nd| key_of(nd.path()))
            .collect();
        if to_remove.is_empty() {
            return Vec::new();
        }
        self.nodes.retain(|nd| {
            let nk = key_of(nd.path());
            if to_remove.contains(&nk) {
                if let IndexNode::File { parts, .. } = nd {
                    removed.extend(parts.iter().cloned());
                }
                false
            } else {
                true
            }
        });
        self.rev = self.rev.saturating_add(1);
        removed
    }

    pub fn get(&self, path: &str) -> Option<&IndexNode> {
        let k = key_of(&normalize_path(path));
        self.nodes.iter().find(|nd| key_of(nd.path()) == k)
    }

    pub fn stats(&self) -> (usize, usize, i64) {
        let mut files = 0usize;
        let mut dirs = 0usize;
        let mut bytes = 0i64;
        for nd in &self.nodes {
            match nd {
                IndexNode::File { size, .. } => {
                    files += 1;
                    bytes += size;
                }
                IndexNode::Dir { .. } => dirs += 1,
            }
        }
        (files, dirs.saturating_sub(1), bytes)
    }

    pub fn last_id(&self, chat_key: &str) -> i64 {
        self.meta
            .channels
            .get(chat_key)
            .map(|c| c.last_id)
            .unwrap_or(0)
    }

    pub fn set_last_id(&mut self, chat_key: &str, id: i64, title: &str) {
        let entry = self
            .meta
            .channels
            .entry(chat_key.to_string())
            .or_insert_with(ChannelState::default);
        entry.last_id = id.max(entry.last_id);
        if !title.is_empty() {
            entry.title = title.to_string();
        }
        self.rev = self.rev.saturating_add(1);
    }

    /// Conjunto de `(chat_key, msg_id)` já indexados (para pular sem reindexar).
    pub fn known_message_ids(&self) -> HashSet<(String, i64)> {
        let mut out = HashSet::new();
        for nd in &self.nodes {
            if let IndexNode::File { parts, .. } = nd {
                for p in parts {
                    if let Some(chat) = &p.chat {
                        out.insert((chat_key(chat), p.msg_id));
                    } else {
                        out.insert(("tdc".to_string(), p.msg_id));
                    }
                }
            }
        }
        out
    }

    /// Retorna `true` se algum arquivo já tem esta mensagem indexada.
    /// Varredura linear sem alocar um conjunto (evita alocação por documento).
    fn has_message(&self, chat: &ChatRef, msg_id: i64) -> bool {
        let key = chat_key(chat);
        for nd in &self.nodes {
            if let IndexNode::File { parts, .. } = nd {
                for p in parts {
                    let k = match &p.chat {
                        Some(c) => chat_key(c),
                        None => "tdc".to_string(),
                    };
                    if k == key && p.msg_id == msg_id {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Aplica um documento vindo da varredura de um canal: cria o arquivo em
    /// `root/<nome>` com a parte correspondente. Devolve `true` se era novo.
    pub fn apply_document(&mut self, root: &str, doc: &DocumentInfo, origin: Origin) -> bool {
        let name = sanitize_name(&doc.name);
        let path = format!("{}/{}", normalize_path(root).trim_end_matches('/'), name);
        let already = self.has_message(&doc.chat, doc.msg_id as i64);
        let part = CloudPart {
            msg_id: doc.msg_id as i64,
            size: doc.size,
            chat: Some(doc.chat.clone()),
            thumb: doc.thumb.clone(),
            cx: None,
            doc_id: doc.doc_id,
            access_hash: doc.access_hash,
            file_reference: doc.file_reference.clone(),
            dc_id: doc.dc_id,
        };
        self.upsert_file(&path, doc.size, vec![part], doc.date as i64 * 1000, origin);
        !already
    }
}

impl Default for CloudIndex {
    fn default() -> Self {
        Self::new()
    }
}


/// Normaliza um caminho: `/`-separado, sem `.`/`..`, sem barra dupla.
pub fn normalize_path(p: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let replaced = p.replace('\\', "/");
    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            parts.pop();
            continue;
        }
        parts.push(seg);
    }
    format!("/{}", parts.join("/"))
}

/// Chave de comparação (Windows: nomes sem diferenciar maiúsculas/minúsculas).
pub fn key_of(p: &str) -> String {
    normalize_path(p).to_lowercase()
}

pub fn parent_of(p: &str) -> String {
    let n = normalize_path(p);
    match n.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(i) => n[..i].to_string(),
    }
}

pub fn base_of(p: &str) -> String {
    let n = normalize_path(p);
    n.rsplit('/').next().unwrap_or("").to_string()
}

/// Chave estável de uma conversa (mesmo esquema do Xerife: `self`, `c<id>`, `g<id>`, `u<id>`).
pub fn chat_key(chat: &ChatRef) -> String {
    match chat.kind.as_str() {
        "self" => "self".to_string(),
        "channel" => format!("c{}", chat.id),
        "chat" => format!("g{}", chat.id),
        "user" => format!("u{}", chat.id),
        _ => format!("{}:{}", chat.kind, chat.id),
    }
}

/// Nome seguro para Windows (remove caracteres inválidos e reservados).
pub fn sanitize_name(s: &str) -> String {
    let mut n: String = s
        .replace(['<', '>', ':', '"', '/', '\\', '|', '?', '*'], "_")
        .replace(|c: char| (c as u32) < 0x20, "_");
    n = n.split_whitespace().collect::<Vec<_>>().join(" ");
    n = n.trim().trim_end_matches(['.', ' ']).to_string();
    if n.is_empty() {
        return "sem_nome".to_string();
    }
    if is_reserved_windows_name(&n) {
        return format!("_{n}");
    }
    if n.len() > 150 {
        let ext = n.rsplit('.').next().unwrap_or("");
        let ext = if ext.len() <= 12 { ext.to_string() } else { String::new() };
        let keep = 150usize.saturating_sub(ext.len() + 1);
        let base = n[..keep.min(n.len())].to_string();
        n = if ext.is_empty() {
            base
        } else {
            format!("{base}.{ext}")
        };
    }
    n
}

fn is_reserved_windows_name(s: &str) -> bool {
    let base = s.split('.').next().unwrap_or(s).to_ascii_lowercase();
    if matches!(base.as_str(), "con" | "prn" | "aux" | "nul") {
        return true;
    }
    base.len() == 4
        && (base.starts_with("com") || base.starts_with("lpt"))
        && base[3..].parse::<u8>().is_ok()
}

fn unix_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn tmp_path(path: &Path) -> std::path::PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".tmp");
    std::path::PathBuf::from(s)
}



#[cfg(test)]
mod tests {
    use super::*;

    fn doc(name: &str, msg_id: i32) -> DocumentInfo {
        DocumentInfo {
            name: name.to_string(),
            size: 100,
            mime: "application/octet-stream".to_string(),
            msg_id,
            chat: ChatRef::channel("123", Some("456")),
            date: 1_700_000_000,
            doc_id: Some(999),
            access_hash: Some(888),
            file_reference: Some("aabb".to_string()),
            dc_id: Some(2),
            thumb: None,
        }
    }

    #[test]
    fn normalize_path_collapses_and_resolves() {
        assert_eq!(normalize_path("a/b/c"), "/a/b/c");
        assert_eq!(normalize_path("\\a\\b"), "/a/b");
        assert_eq!(normalize_path("/a//b/./c/../d"), "/a/b/d");
        assert_eq!(normalize_path(""), "/");
    }

    #[test]
    fn parent_and_base() {
        assert_eq!(parent_of("/a/b/c"), "/a/b");
        assert_eq!(parent_of("/a"), "/");
        assert_eq!(base_of("/a/b/c.txt"), "c.txt");
    }

    #[test]
    fn upsert_and_persist_round_trip() {
        let mut idx = CloudIndex::new();
        idx.upsert_file(
            "/Jogo/data.bin",
            100,
            vec![CloudPart {
                msg_id: 12,
                size: 100,
                chat: Some(ChatRef::channel("123", Some("456"))),
                thumb: None,
                cx: None,
                doc_id: Some(999),
                access_hash: Some(888),
                file_reference: Some("aabb".to_string()),
                dc_id: Some(2),
            }],
            1_700_000_000_000,
            Origin::Cloudstage,
        );

        let dir = std::env::temp_dir().join(format!(
            "cloudstage_idx_roundtrip_{}_{}",
            std::process::id(),
            unix_now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(CLOUD_INDEX_FILE);
        idx.save(&path).unwrap();
        let loaded = CloudIndex::load(&path).unwrap();
        assert_eq!(loaded.stats(), idx.stats());
        assert!(loaded.get("/Jogo/data.bin").unwrap().is_file());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn apply_document_tags_origin_and_skips_known() {
        let mut idx = CloudIndex::new();
        assert!(idx.apply_document("/Canal", &doc("game.exe", 5), Origin::Cloudstage));
        assert!(!idx.apply_document("/Canal", &doc("game.exe", 5), Origin::Cloudstage));
        match idx.get("/Canal/game.exe").unwrap() {
            IndexNode::File { origin, parts, .. } => {
                assert_eq!(*origin, Origin::Cloudstage);
                assert_eq!(parts.len(), 1);
                assert_eq!(parts[0].msg_id, 5);
            }
            _ => panic!("esperava arquivo"),
        }
    }

    #[test]
    fn incremental_cursor_and_known_ids() {
        let mut idx = CloudIndex::new();
        idx.set_last_id("c123", 42, "Canal");
        assert_eq!(idx.last_id("c123"), 42);
        idx.apply_document("/C", &doc("a.bin", 7), Origin::Xerife);
        let known = idx.known_message_ids();
        assert!(known.contains(&("c123".to_string(), 7)));
        assert!(!known.contains(&("c123".to_string(), 8)));
    }

    #[test]
    fn sanitize_name_handles_windows() {
        assert_eq!(sanitize_name("a<b>c:d?e*f"), "a_b_c_d_e_f");
        assert_eq!(sanitize_name("con"), "_con");
        assert_eq!(sanitize_name("  "), "sem_nome");
        assert_eq!(sanitize_name("Nome Comum.exe"), "Nome Comum.exe");
    }

    #[test]
    fn remove_deletes_subtree_and_returns_parts() {
        let mut idx = CloudIndex::new();
        idx.apply_document("/R", &doc("a.bin", 1), Origin::Cloudstage);
        idx.apply_document("/R/sub", &doc("b.bin", 2), Origin::Cloudstage);
        let removed = idx.remove("/R");
        assert_eq!(removed.len(), 2);
        assert!(idx.get("/R").is_none());
        assert!(idx.get("/R/sub/b.bin").is_none());
    }
}

