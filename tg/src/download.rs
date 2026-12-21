//! Motor de download: baixa arquivos (pequenos e grandes, próprios ou do Xerife)
//! a partir das partes registradas no índice, com retomada, integridade e
//! concorrência controlada.

use crate::client::{input_peer_from_chat, TelegramClient};
use crate::error::{classify_invocation, Error, Result};
use crate::index::CloudPart;
use crate::transfer::{Limiter, TransferConfig};
use grammers_client::message::Message;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

/// Resultado de um download.
#[derive(Debug, Default, Clone, Copy)]
pub struct DownloadReport {
    pub bytes: u64,
    pub resumed: u64,
}

/// Tamanho de bloco válido para `iter_download.chunk_size` (múltiplo de 4 KiB,
/// entre 4 KiB e 512 KiB).
fn aligned_chunk(cfg: &TransferConfig) -> i32 {
    const MIN: usize = 4 * 1024;
    const MAX: usize = 512 * 1024;
    let c = cfg.download_chunk_size.clamp(MIN, MAX);
    ((c / MIN) * MIN) as i32
}

/// Plano de retomada para uma parte incompleta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartPlan {
    /// Índice da parte em `parts`.
    pub index: usize,
    /// Offset inicial da parte dentro do arquivo final.
    pub part_start: u64,
    /// Tamanho da parte.
    pub part_len: u64,
    /// Quantos blocos pular dentro desta parte (`skip_chunks` do `iter_download`).
    pub skip_chunks: u64,
    /// Posição no arquivo onde a escrita desta parte recomeça.
    pub resume_pos: u64,
}

/// Calcula, para cada parte que ainda precisa ser baixada, onde retomar.
///
/// O alinhamento é feito **dentro de cada parte** (o `skip_chunks` do
/// `iter_download` é relativo ao início da parte), o que evita corrupção em
/// arquivos multi-parte cujo tamanho de parte não é múltiplo do bloco.
pub fn plan_resume(part_sizes: &[u64], existing: u64, chunk: u64) -> Vec<PartPlan> {
    let chunk = chunk.max(1);
    let mut plans = Vec::new();
    let mut part_start = 0u64;
    let mut written = existing;
    for (index, &part_len) in part_sizes.iter().enumerate() {
        let part_end = part_start + part_len;
        if written >= part_end {
            part_start = part_end;
            continue;
        }
        let within = written.saturating_sub(part_start);
        let skip_chunks = within / chunk;
        let resume_pos = part_start + skip_chunks * chunk;
        plans.push(PartPlan {
            index,
            part_start,
            part_len,
            skip_chunks,
            resume_pos,
        });
        written = part_end;
        part_start = part_end;
    }
    plans
}

/// Busca a mensagem correspondente a uma parte (para obter o `file_reference`
/// atualizado e baixar os bytes).
async fn fetch_message(client: &TelegramClient, part: &CloudPart) -> Result<Message> {
    let chat = part
        .chat
        .as_ref()
        .ok_or_else(|| Error::Invalid("parte sem conversa (chat)".to_string()))?;
    let peer = input_peer_from_chat(chat)
        .ok_or_else(|| Error::Invalid("referência de conversa inválida".to_string()))?;
    let ids = [part.msg_id as i32];
    let msgs = client
        .raw_client()
        .get_messages_by_id(&peer, &ids)
        .await
        .map_err(|e| classify_invocation(&e.to_string()))?;
    msgs.into_iter()
        .next()
        .flatten()
        .ok_or_else(|| {
            Error::Invalid(format!(
                "mensagem {} não encontrada (foi apagada?)",
                part.msg_id
            ))
        })
}

/// Baixa um arquivo (uma lista ordenada de partes) para `dest`.
///
/// - Retoma de onde parou se `dest` já existir (alinhado ao bloco).
/// - Verifica a integridade comparando o total de bytes.
/// - Respeita o limite global de downloads e requisições simultâneas.
pub async fn download_file(
    client: &TelegramClient,
    parts: &[CloudPart],
    dest: &Path,
    cfg: &TransferConfig,
    limiter: &Limiter,
    cancel: &AtomicBool,
) -> Result<DownloadReport> {
    let _slot = limiter.download().await;
    if parts.is_empty() {
        return Err(Error::Invalid("arquivo sem partes".to_string()));
    }
    let chunk = aligned_chunk(cfg);
    let part_sizes: Vec<u64> = parts.iter().map(|p| p.size.max(0) as u64).collect();
    let total: u64 = part_sizes.iter().sum();

    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(dest)
        .await
        .map_err(Error::Io)?;
    let raw_existing = file.metadata().await.map_err(Error::Io)?.len();
    let existing = raw_existing.min(total);
    if raw_existing > existing {
        file.set_len(existing).await.map_err(Error::Io)?;
    }
    let resumed = existing;

    let plans = plan_resume(&part_sizes, existing, chunk as u64);

    for plan in &plans {
        let part = &parts[plan.index];
        let part_end = plan.part_start + plan.part_len;

        // Descarta qualquer bloco parcial além do ponto de retomada desta parte.
        if file.metadata().await.map_err(Error::Io)?.len() > plan.resume_pos {
            file.set_len(plan.resume_pos).await.map_err(Error::Io)?;
        }
        let mut written = plan.resume_pos;

        let msg = fetch_message(client, part).await?;
        let media = msg
            .media()
            .ok_or_else(|| Error::Invalid("mensagem sem mídia".to_string()))?;
        let mut it = client.raw_client().iter_download(&media).chunk_size(chunk);
        if plan.skip_chunks > 0 {
            it = it.skip_chunks(plan.skip_chunks as i32);
        }
        file.seek(std::io::SeekFrom::Start(written))
            .await
            .map_err(Error::Io)?;

        loop {
            if cancel.load(Ordering::SeqCst) {
                return Err(Error::Invalid("download cancelado".to_string()));
            }
            let _permit = limiter.request().await;
            let chunk_bytes = match it.next().await {
                Ok(Some(c)) => c,
                Ok(None) => break,
                Err(e) => return Err(classify_invocation(&e.to_string())),
            };
            file.write_all(&chunk_bytes).await.map_err(Error::Io)?;
            written += chunk_bytes.len() as u64;
            if written >= part_end {
                break;
            }
        }

        // Nunca deixa passar do fim da parte.
        if written > part_end {
            file.set_len(part_end).await.map_err(Error::Io)?;
        }
    }

    file.flush().await.map_err(Error::Io)?;

    // Integridade: o arquivo final precisa ter exatamente o total esperado.
    let final_len = file.metadata().await.map_err(Error::Io)?.len();
    if final_len != total {
        return Err(Error::Invalid(format!(
            "integridade falhou: esperado {total} bytes, arquivo tem {final_len}"
        )));
    }
    Ok(DownloadReport {
        bytes: final_len,
        resumed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::TransferConfig;

    #[test]
    fn aligned_chunk_is_multiple_of_4k_and_in_range() {
        let cfg = TransferConfig::default();
        let c = aligned_chunk(&cfg);
        assert_eq!(c, 512 * 1024);
        assert!(c % 4096 == 0);

        let mut weird = TransferConfig::default();
        weird.download_chunk_size = 1000; // não múltiplo de 4k
        assert_eq!(aligned_chunk(&weird), 4096); // sobe para o mínimo
        weird.download_chunk_size = 3 * 1024 * 1024; // acima do máximo
        assert_eq!(aligned_chunk(&weird), 512 * 1024); // desce para o máximo
    }

    #[test]
    fn plan_resume_single_part() {
        let p = plan_resume(&[100], 0, 16);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].skip_chunks, 0);
        assert_eq!(p[0].resume_pos, 0);
    }

    #[test]
    fn plan_resume_multipart_from_scratch() {
        let p = plan_resume(&[100, 50], 0, 16);
        assert_eq!(p.len(), 2);
        assert_eq!((p[0].index, p[0].part_start, p[0].resume_pos, p[0].skip_chunks), (0, 0, 0, 0));
        assert_eq!((p[1].index, p[1].part_start, p[1].resume_pos, p[1].skip_chunks), (1, 100, 100, 0));
    }

    #[test]
    fn plan_resume_skips_completed_part() {
        // existing = 100 (parte 0 completa) -> só a parte 1
        let p = plan_resume(&[100, 50], 100, 16);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].index, 1);
        assert_eq!(p[0].resume_pos, 100);
        assert_eq!(p[0].skip_chunks, 0);
    }

    #[test]
    fn plan_resume_aligns_within_part_not_file() {
        // parte 0 = 100 (NÃO múltiplo de 16), parte 1 = 50; existing = 120
        // dentro da parte 1: within = 20, skip = 20/16 = 1, resume_pos = 100 + 16 = 116
        let p = plan_resume(&[100, 50], 120, 16);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].index, 1);
        assert_eq!(p[0].skip_chunks, 1);
        assert_eq!(p[0].resume_pos, 116);
        // garante o invariante: resume_pos - part_start == skip_chunks * chunk
        assert_eq!(p[0].resume_pos - p[0].part_start, p[0].skip_chunks * 16);
    }

    #[test]
    fn plan_resume_already_complete() {
        let p = plan_resume(&[100, 50], 150, 16);
        assert!(p.is_empty());
    }

    #[test]
    fn simulated_multipart_reconstruction_full_and_resumed() {
        // Arquivo sintético: parte 0 = bytes 0..100, parte 1 = bytes 100..150.
        let part0: Vec<u8> = (0..100u8).collect();
        let part1: Vec<u8> = (100..150u8).map(|i| i as u8).collect();
        let sizes = [part0.len() as u64, part1.len() as u64];
        let chunk = 16u64;
        let parts_bytes = [&part0, &part1];
        let expected: Vec<u8> = (0..150u8).collect();

        // Simula a escrita seguindo o plano, como o motor real faz.
        let simulate = |existing: u64| -> Vec<u8> {
            let mut out = vec![0u8; 150];
            for i in 0..(existing as usize).min(150) {
                out[i] = expected[i];
            }
            let plans = plan_resume(&sizes, existing, chunk);
            for plan in &plans {
                let src = parts_bytes[plan.index];
                let start = (plan.skip_chunks * chunk) as usize;
                let mut pos = plan.resume_pos as usize;
                for c in src[start..].chunks(chunk as usize) {
                    out[pos..pos + c.len()].copy_from_slice(c);
                    pos += c.len();
                }
            }
            out
        };

        assert_eq!(simulate(0), expected); // do zero
        assert_eq!(simulate(100), expected); // retomada no início da parte 1
        assert_eq!(simulate(120), expected); // retomada no meio da parte 1 (parte 0 não múltipla de 16)
        assert_eq!(simulate(150), expected); // já completo
    }
}
