//! Controle de concorrência global e parâmetros de desempenho configuráveis.
//!
//! Os valores padrão são heurísticas (espelhando o que o Xerife usa), NÃO são
//! limites oficiais do Telegram. Os limites oficiais relevantes (512 KB por
//! `SaveFilePart`, 2 GB por arquivo) estão refletidos e comentados abaixo.

use std::sync::Arc;
use tokio::sync::Semaphore;

/// Tamanho máximo de bloco aceito pelo Telegram em `upload.SaveFilePart`/
/// `upload.SaveBigFilePart` (limite oficial da API).
pub const MAX_UPLOAD_CHUNK: usize = 512 * 1024;

/// Limite oficial do Telegram por documento/mensagem: 2 GB. Usamos uma margem.
pub const MAX_FILE_SIZE: u64 = 2 * 1024 * 1024 * 1024;

/// Configuração de transferência (upload/download).
#[derive(Debug, Clone)]
pub struct TransferConfig {
    /// Tamanho máximo de cada parte (mensagem) enviada. Deve ficar abaixo de 2 GB.
    pub part_size: u64,
    /// Tamanho do bloco de upload (máximo oficial: 512 KB).
    pub upload_chunk_size: usize,
    /// Tamanho do bloco de download (`GetFile.limit`).
    pub download_chunk_size: usize,
    /// Máximo de arquivos enviados simultaneamente.
    pub max_uploads: usize,
    /// Máximo de arquivos baixados simultaneamente.
    pub max_downloads: usize,
    /// Teto global de requisições MTProto simultâneas.
    pub max_concurrent_requests: usize,
    /// Tentativas por bloco antes de desistir.
    pub retries: usize,
    /// Teto de espera (segundos) ao receber `FLOOD_WAIT`.
    pub flood_wait_cap_secs: u64,
}

impl Default for TransferConfig {
    fn default() -> Self {
        TransferConfig {
            part_size: 1900 * 1024 * 1024, // 1900 MiB (< 2 GB oficial)
            upload_chunk_size: MAX_UPLOAD_CHUNK,
            download_chunk_size: 512 * 1024,
            max_uploads: 2,
            max_downloads: 3,
            max_concurrent_requests: 8,
            retries: 5,
            flood_wait_cap_secs: 60,
        }
    }
}

impl TransferConfig {
    /// Valida os parâmetros para faixas seguras.
    pub fn validate(&self) -> Result<(), String> {
        if self.part_size == 0 || self.part_size >= MAX_FILE_SIZE {
            return Err(format!(
                "part_size deve ficar entre 1 e {} bytes",
                MAX_FILE_SIZE - 1
            ));
        }
        if self.upload_chunk_size == 0 || self.upload_chunk_size > MAX_UPLOAD_CHUNK {
            return Err(format!(
                "upload_chunk_size deve ficar entre 1 e {}",
                MAX_UPLOAD_CHUNK
            ));
        }
        if self.download_chunk_size == 0 {
            return Err("download_chunk_size deve ser maior que 0".to_string());
        }
        if self.max_uploads == 0
            || self.max_downloads == 0
            || self.max_concurrent_requests == 0
            || self.retries == 0
        {
            return Err("limites de concorrência e retries devem ser maiores que 0".to_string());
        }
        Ok(())
    }

    /// Ajusta para valores válidos (sem falhar).
    pub fn sanitized(mut self) -> Self {
        self.part_size = self.part_size.clamp(1, MAX_FILE_SIZE - 1);
        self.upload_chunk_size = self.upload_chunk_size.clamp(1, MAX_UPLOAD_CHUNK);
        if self.download_chunk_size == 0 {
            self.download_chunk_size = 512 * 1024;
        }
        self.max_uploads = self.max_uploads.max(1);
        self.max_downloads = self.max_downloads.max(1);
        self.max_concurrent_requests = self.max_concurrent_requests.max(1);
        self.retries = self.retries.max(1);
        self
    }
}

/// Semáforos globais para limitar a concorrência entre todas as transferências.
#[derive(Clone)]
pub struct Limiter {
    requests: Arc<Semaphore>,
    uploads: Arc<Semaphore>,
    downloads: Arc<Semaphore>,
}

impl Limiter {
    pub fn new(cfg: &TransferConfig) -> Self {
        Limiter {
            requests: Arc::new(Semaphore::new(cfg.max_concurrent_requests)),
            uploads: Arc::new(Semaphore::new(cfg.max_uploads)),
            downloads: Arc::new(Semaphore::new(cfg.max_downloads)),
        }
    }

    /// Uma vaga de requisição MTProto (por bloco).
    pub async fn request(&self) -> tokio::sync::OwnedSemaphorePermit {
        self.requests
            .clone()
            .acquire_owned()
            .await
            .expect("semáforo de requisições fechado")
    }

    /// Uma vaga de upload (um arquivo por vez).
    pub async fn upload(&self) -> tokio::sync::OwnedSemaphorePermit {
        self.uploads
            .clone()
            .acquire_owned()
            .await
            .expect("semáforo de upload fechado")
    }

    /// Uma vaga de download (um arquivo por vez).
    pub async fn download(&self) -> tokio::sync::OwnedSemaphorePermit {
        self.downloads
            .clone()
            .acquire_owned()
            .await
            .expect("semáforo de download fechado")
    }
}

/// Uma faixa de bytes `[offset, offset+len)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub offset: u64,
    pub len: u64,
}

/// Divide `size` bytes em partes de no máximo `part_size` (para arquivos > 2 GB).
pub fn plan_parts(size: u64, part_size: u64) -> Vec<ByteRange> {
    if size == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut offset = 0u64;
    while offset < size {
        let len = (size - offset).min(part_size);
        out.push(ByteRange { offset, len });
        offset += len;
    }
    out
}

/// Número de blocos de `chunk_size` para cobrir `len` bytes.
pub fn chunk_count(len: u64, chunk_size: u64) -> u64 {
    if len == 0 || chunk_size == 0 {
        0
    } else {
        len.div_ceil(chunk_size)
    }
}

/// Offset alinhado ao bloco para retomar um download a partir de `downloaded` bytes.
pub fn resume_offset(downloaded: u64, chunk_size: u64) -> u64 {
    if chunk_size == 0 {
        return 0;
    }
    (downloaded / chunk_size) * chunk_size
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_parts_splits_correctly() {
        assert_eq!(plan_parts(0, 100), vec![]);
        assert_eq!(plan_parts(10, 100), vec![ByteRange { offset: 0, len: 10 }]);
        assert_eq!(
            plan_parts(250, 100),
            vec![
                ByteRange { offset: 0, len: 100 },
                ByteRange { offset: 100, len: 100 },
                ByteRange { offset: 200, len: 50 },
            ]
        );
    }

    #[test]
    fn chunk_count_rounds_up() {
        assert_eq!(chunk_count(0, 512), 0);
        assert_eq!(chunk_count(1, 512), 1);
        assert_eq!(chunk_count(512, 512), 1);
        assert_eq!(chunk_count(513, 512), 2);
    }

    #[test]
    fn resume_offset_aligns_down() {
        assert_eq!(resume_offset(0, 512), 0);
        assert_eq!(resume_offset(100, 512), 0);
        assert_eq!(resume_offset(512, 512), 512);
        assert_eq!(resume_offset(600, 512), 512);
    }

    #[test]
    fn config_validation_and_sanitize() {
        assert!(TransferConfig::default().validate().is_ok());
        let bad = TransferConfig {
            part_size: MAX_FILE_SIZE,
            ..Default::default()
        };
        assert!(bad.validate().is_err());
        let s = bad.sanitized();
        assert!(s.part_size < MAX_FILE_SIZE);
    }
}
