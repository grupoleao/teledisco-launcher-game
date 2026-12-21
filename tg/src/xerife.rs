//! Interpretação do índice do Xerife (`teledisco-indice.json`).
//!
//! O CloudStage lê o formato do Xerife **em modo somente leitura** e o converte para
//! o seu próprio `CloudIndex`, marcando cada arquivo com `Origin::Xerife`. Nada do
//! Xerife é modificado.

use crate::error::Error;
use crate::index::{normalize_path, CloudIndex, CloudPart, Origin};
use crate::media::ChatRef;
use serde::Deserialize;

/// Estrutura bruta do índice do Xerife (apenas os campos que precisamos).
#[derive(Debug, Deserialize)]
struct XerifeIndex {
    #[serde(default)]
    version: Option<u32>,
    #[serde(default)]
    rev: Option<u64>,
    #[serde(rename = "savedAt", default)]
    saved_at: Option<i64>,
    #[serde(default)]
    nodes: Vec<XerifeNode>,
    #[serde(default)]
    meta: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum XerifeNode {
    Dir { path: String },
    File {
        path: String,
        size: i64,
        #[serde(default)]
        mtime: i64,
        #[serde(default)]
        ctime: i64,
        #[serde(default)]
        parts: Vec<XerifePart>,
    },
}

#[derive(Debug, Deserialize)]
struct XerifePart {
    #[serde(rename = "msgId")]
    msg_id: i64,
    size: i64,
    #[serde(default)]
    chat: Option<ChatRef>,
    #[serde(default)]
    thumb: Option<String>,
    #[serde(default)]
    cx: Option<String>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Converte um JSON do índice do Xerife em um `CloudIndex` (origem `Xerife`).
pub fn parse_xerife_index(json: &str) -> Result<CloudIndex, Error> {
    let x: XerifeIndex = serde_json::from_str(json).map_err(Error::Json)?;
    let mut idx = CloudIndex::new();
    idx.version = x.version.unwrap_or(1);
    idx.rev = x.rev.unwrap_or(0);
    idx.saved_at = x.saved_at.unwrap_or_else(now_ms);
    if let Some(meta) = &x.meta {
        if let Some(cifra) = meta.get("cifra") {
            idx.meta.cifra = Some(cifra.clone());
        }
    }

    for node in x.nodes {
        match node {
            XerifeNode::Dir { path, .. } => {
                let p = normalize_path(&path);
                if p != "/" {
                    idx.ensure_dir(&p);
                }
            }
            XerifeNode::File {
                path,
                size,
                mtime,
                ctime,
                parts,
            } => {
                let parts: Vec<CloudPart> = parts
                    .into_iter()
                    .map(|p| CloudPart {
                        msg_id: p.msg_id,
                        size: p.size,
                        chat: p.chat,
                        thumb: p.thumb,
                        cx: p.cx,
                        doc_id: None,
                        access_hash: None,
                        file_reference: None,
                        dc_id: None,
                    })
                    .collect();
                idx.upsert_file(&path, size, parts, mtime.max(ctime), Origin::Xerife);
            }
        }
    }
    Ok(idx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::IndexNode;

    const FIXTURE: &str = r#"{
  "app": "xerife-teledisco",
  "version": 1,
  "rev": 7,
  "savedAt": 1700000000000,
  "nodes": [
    { "path": "/", "type": "dir", "mtime": 1, "ctime": 1 },
    { "path": "/Jogo", "type": "dir", "mtime": 2, "ctime": 2 },
    { "path": "/Jogo/game.exe", "type": "file", "size": 5000, "mtime": 3, "ctime": 3,
      "parts": [ { "msgId": 45, "size": 5000, "chat": { "type": "channel", "id": "111", "hash": "222" } } ] },
    { "path": "/Jogo/save.dat", "type": "file", "size": 128, "mtime": 4, "ctime": 4,
      "parts": [ { "msgId": 46, "size": 128, "chat": { "type": "channel", "id": "111", "hash": "222" }, "cx": "aabbcc" } ] }
  ],
  "meta": { "cifra": { "v": 1, "id": "abc" } }
}"#;

    #[test]
    fn parses_xerife_index_into_cloudindex() {
        let idx = parse_xerife_index(FIXTURE).unwrap();
        let (files, dirs, bytes) = idx.stats();
        assert_eq!(files, 2);
        assert_eq!(dirs, 1);
        assert_eq!(bytes, 5128);

        match idx.get("/Jogo/game.exe").unwrap() {
            IndexNode::File { origin, parts, .. } => {
                assert_eq!(*origin, Origin::Xerife);
                assert_eq!(parts[0].msg_id, 45);
                assert_eq!(parts[0].chat.as_ref().unwrap().kind, "channel");
                assert_eq!(parts[0].cx, None);
            }
            _ => panic!("esperava arquivo"),
        }

        // arquivo cifrado preserva o IV
        match idx.get("/Jogo/save.dat").unwrap() {
            IndexNode::File { parts, .. } => {
                assert_eq!(parts[0].cx.as_deref(), Some("aabbcc"));
            }
            _ => panic!("esperava arquivo"),
        }

        // cofre de criptografia importado
        assert!(idx.meta.cifra.is_some());
    }

    #[test]
    fn empty_or_invalid_errors() {
        assert!(parse_xerife_index("isto não é json").is_err());
    }
}
