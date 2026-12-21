//! Motor de upload: envia arquivos (pequenos e grandes) para um canal do CloudStage,
//! dividindo em partes quando necessário e devolvendo os identificadores para o índice.

use crate::client::TelegramClient;
use crate::error::{classify_invocation, Error, Result};
use crate::index::CloudPart;
use crate::media::{document_info, ChatRef};
use crate::transfer::{plan_parts, Limiter, TransferConfig};
use grammers_client::message::InputMessage;
use grammers_client::tl;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

/// Envia um arquivo local para `peer` (canal do CloudStage) como documento.
///
/// - Arquivos até `part_size` viram uma única mensagem.
/// - Arquivos maiores são divididos em partes (`<nome>.parteNNN`).
/// - Devolve a lista de `CloudPart` (uma por mensagem) para gravar no índice.
pub async fn upload_file(
    client: &TelegramClient,
    path: &Path,
    peer: &tl::enums::InputPeer,
    chat: &ChatRef,
    cfg: &TransferConfig,
    limiter: &Limiter,
    cancel: &AtomicBool,
) -> Result<Vec<CloudPart>> {
    let _slot = limiter.upload().await;

    let size = tokio::fs::metadata(path).await.map_err(Error::Io)?.len();
    if size == 0 {
        return Err(Error::Invalid("não envio arquivo vazio".to_string()));
    }
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "arquivo".to_string());

    let ranges = plan_parts(size, cfg.part_size);
    let multi = ranges.len() > 1;
    let mut out = Vec::with_capacity(ranges.len());

    for (i, range) in ranges.iter().enumerate() {
        if cancel.load(Ordering::SeqCst) {
            return Err(Error::Invalid("upload cancelado".to_string()));
        }
        let part_name = if multi {
            format!("{name}.parte{:03}", i + 1)
        } else {
            name.clone()
        };

        let mut f = tokio::fs::File::open(path).await.map_err(Error::Io)?;
        f.seek(std::io::SeekFrom::Start(range.offset))
            .await
            .map_err(Error::Io)?;
        let mut take = f.take(range.len);

        let uploaded = client
            .raw_client()
            .upload_stream(&mut take, range.len as usize, part_name.clone())
            .await
            .map_err(Error::Io)?;

        let msg = client
            .raw_client()
            .send_message(peer, InputMessage::new().file(uploaded))
            .await
            .map_err(|e| classify_invocation(&e.to_string()))?;

        let doc = document_info(&msg, chat)
            .ok_or_else(|| Error::Invalid("documento enviado não retornou mídia".to_string()))?;

        out.push(CloudPart {
            msg_id: doc.msg_id as i64,
            size: range.len as i64,
            chat: Some(doc.chat.clone()),
            thumb: None,
            cx: None,
            doc_id: doc.doc_id,
            access_hash: doc.access_hash,
            file_reference: doc.file_reference,
            dc_id: doc.dc_id,
        });
    }

    Ok(out)
}
