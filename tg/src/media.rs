//! Tipos de identificação de conversas e documentos, e extração de mídia de mensagens.
//!
//! Usa os identificadores reais da API (MTProto), nunca valores inventados:
//! `msg_id`, `id`/`access_hash`/`file_reference`/`dc_id` do documento/foto.

use grammers_client::message::Message;
use grammers_client::tl;
use serde::{Deserialize, Serialize};

/// Referência a uma conversa (canal, grupo, usuário ou "mensagens salvas").
/// Espelha o formato usado pelo Xerife (`type`, `id`, `hash`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRef {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

impl ChatRef {
    pub fn channel(id: impl ToString, hash: Option<impl ToString>) -> Self {
        ChatRef {
            kind: "channel".to_string(),
            id: id.to_string(),
            hash: hash.map(|h| h.to_string()),
        }
    }

    pub fn self_chat() -> Self {
        ChatRef {
            kind: "self".to_string(),
            id: String::new(),
            hash: None,
        }
    }
}

/// Documento/foto extraído de uma mensagem, com os identificadores necessários para
/// baixar depois (sem precisar refazer a varredura).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentInfo {
    pub name: String,
    pub size: i64,
    pub mime: String,
    pub msg_id: i32,
    pub chat: ChatRef,
    pub date: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_hash: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_reference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dc_id: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
}

/// Nome de arquivo a partir dos atributos de um documento.
fn filename(attrs: &[tl::enums::DocumentAttribute]) -> Option<String> {
    attrs.iter().find_map(|a| match a {
        tl::enums::DocumentAttribute::Filename(f) => Some(f.file_name.clone()),
        _ => None,
    })
}

/// Figurinhas, GIFs animados e notas de voz não são arquivos "normais".
fn is_ignored_document(attrs: &[tl::enums::DocumentAttribute]) -> bool {
    attrs.iter().any(|a| match a {
        tl::enums::DocumentAttribute::Sticker(_) => true,
        tl::enums::DocumentAttribute::Animated => true,
        tl::enums::DocumentAttribute::Audio(a) => a.voice,
        tl::enums::DocumentAttribute::Video(v) => v.round_message,
        _ => false,
    })
}

/// Extrai as informações de documento/foto de uma mensagem. Retorna `None` se a
/// mensagem não tiver um arquivo relevante (texto, figurinha, GIF, voz, vídeo redondo).
pub fn document_info(msg: &Message, chat: &ChatRef) -> Option<DocumentInfo> {
    let m = match &msg.raw {
        tl::enums::Message::Message(m) => m,
        _ => return None,
    };
    let media = m.media.as_ref()?;
    match media {
        tl::enums::MessageMedia::Document(md) => {
            let doc = match md.document.as_ref()? {
                tl::enums::Document::Document(d) => d,
                _ => return None,
            };
            if is_ignored_document(&doc.attributes) {
                return None;
            }
            let name = filename(&doc.attributes)
                .unwrap_or_else(|| format!("arquivo_{}_{}", m.date, m.id));
            Some(DocumentInfo {
                name,
                size: doc.size,
                mime: doc.mime_type.clone(),
                msg_id: m.id,
                chat: chat.clone(),
                date: m.date,
                doc_id: Some(doc.id),
                access_hash: Some(doc.access_hash),
                file_reference: Some(crate::vault::hex_encode(&doc.file_reference)),
                dc_id: Some(doc.dc_id),
                thumb: None,
            })
        }
        tl::enums::MessageMedia::Photo(mp) => {
            let photo = match mp.photo.as_ref()? {
                tl::enums::Photo::Photo(p) => p,
                _ => return None,
            };
            Some(DocumentInfo {
                name: format!("foto_{}_{}.jpg", m.date, m.id),
                size: 0,
                mime: "image/jpeg".to_string(),
                msg_id: m.id,
                chat: chat.clone(),
                date: m.date,
                doc_id: Some(photo.id),
                access_hash: Some(photo.access_hash),
                file_reference: Some(crate::vault::hex_encode(&photo.file_reference)),
                dc_id: Some(photo.dc_id),
                thumb: None,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_ref_serde_uses_type_field() {
        let c = ChatRef::channel("123", Some("456"));
        let json = serde_json::to_string(&c).unwrap();
        assert!(json.contains("\"type\":\"channel\""));
        let back: ChatRef = serde_json::from_str(&json).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn self_chat_has_empty_id() {
        let c = ChatRef::self_chat();
        assert_eq!(c.kind, "self");
        assert_eq!(c.id, "");
        assert_eq!(c.hash, None);
    }
}
