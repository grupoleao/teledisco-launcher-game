//! Credenciais do app Telegram (`api_id`/`api_hash`).
//!
//! Nunca são registradas em log. O `api_hash` pode ficar cifrado com DPAPI no disco.
//! Fontes, em ordem: variáveis de ambiente, depois `telegram.json` no diretório de dados.

use crate::error::{Error, Result};
use crate::vault;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Nome do arquivo de credenciais ao lado dos dados do CloudStage.
pub const CREDENTIALS_FILE: &str = "telegram.json";

/// Credenciais do aplicativo no Telegram (my.telegram.org).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credentials {
    pub api_id: i32,
    pub api_hash: String,
}

// `Debug` customizado: nunca imprime o `api_hash` (evita vazamento em log/debug).
impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("api_id", &self.api_id)
            .field("api_hash", &"<oculto>")
            .finish()
    }
}

/// Estrutura persistida em `telegram.json`.
#[derive(Serialize, Deserialize)]
struct CredentialsFile {
    api_id: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_hash_enc: Option<String>,
}

/// Valida o formato de um `api_hash` (32 hex).
pub fn validate_hash(hash: &str) -> Result<()> {
    let h = hash.trim();
    if h.len() != 32 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(Error::Credentials(
            "api_hash deve ter 32 caracteres hexadecimais".to_string(),
        ));
    }
    Ok(())
}

/// Carrega as credenciais. Prioriza o ambiente; depois o arquivo local.
pub fn load_credentials(data_dir: &Path) -> Result<Credentials> {
    if let (Ok(id), Ok(hash)) = (
        std::env::var("CLOUDSTAGE_API_ID"),
        std::env::var("CLOUDSTAGE_API_HASH"),
    ) {
        let api_id = id
            .trim()
            .parse::<i32>()
            .map_err(|_| Error::Credentials("CLOUDSTAGE_API_ID inválido".to_string()))?;
        validate_hash(&hash)?;
        return Ok(Credentials {
            api_id,
            api_hash: hash.trim().to_string(),
        });
    }

    let path = data_dir.join(CREDENTIALS_FILE);
    let content = std::fs::read_to_string(&path).map_err(|_| {
        Error::Credentials(format!(
            "credenciais não encontradas. Defina CLOUDSTAGE_API_ID/CLOUDSTAGE_API_HASH \
             ou crie {} com api_id e api_hash.",
            path.display()
        ))
    })?;
    let file: CredentialsFile = serde_json::from_str(&content)
        .map_err(|e| Error::Credentials(format!("{} inválido: {e}", path.display())))?;

    let api_hash = match (file.api_hash, file.api_hash_enc) {
        (Some(h), _) => h,
        (None, Some(enc)) => {
            let bytes = vault::open_hex(&enc)
                .map_err(|e| Error::Credentials(format!("não consegui decifrar api_hash: {e}")))?;
            String::from_utf8(bytes)
                .map_err(|_| Error::Credentials("api_hash decifrado não é UTF-8".to_string()))?
        }
        (None, None) => {
            return Err(Error::Credentials(
                "telegram.json sem api_hash (nem api_hash_enc)".to_string(),
            ))
        }
    };
    validate_hash(&api_hash)?;
    if file.api_id <= 0 {
        return Err(Error::Credentials("api_id deve ser positivo".to_string()));
    }
    Ok(Credentials {
        api_id: file.api_id,
        api_hash,
    })
}

/// Grava as credenciais. Se `encrypt` e DPAPI disponível, cifra o `api_hash`.
pub fn save_credentials(data_dir: &Path, creds: &Credentials, encrypt: bool) -> Result<()> {
    validate_hash(&creds.api_hash)?;
    std::fs::create_dir_all(data_dir).map_err(Error::Io)?;
    let file = if encrypt && vault::is_available() {
        CredentialsFile {
            api_id: creds.api_id,
            api_hash: None,
            api_hash_enc: Some(
                vault::seal_hex(creds.api_hash.as_bytes()).map_err(Error::Credentials)?,
            ),
        }
    } else {
        CredentialsFile {
            api_id: creds.api_id,
            api_hash: Some(creds.api_hash.clone()),
            api_hash_enc: None,
        }
    };
    let json = serde_json::to_string_pretty(&file).map_err(Error::Json)?;
    let path = data_dir.join(CREDENTIALS_FILE);
    let tmp = data_dir.join(format!("{CREDENTIALS_FILE}.tmp"));
    std::fs::write(&tmp, json.as_bytes()).map_err(Error::Io)?;
    std::fs::rename(&tmp, &path).map_err(Error::Io)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "cloudstage_tg_cred_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn validates_hash_format() {
        assert!(validate_hash("abcdef0123456789abcdef0123456789").is_ok());
        assert!(validate_hash("curto").is_err());
        assert!(validate_hash("gggggggggggggggggggggggggggggggg").is_err());
    }

    #[test]
    fn round_trip_plain() {
        let dir = temp_dir("plain");
        let creds = Credentials {
            api_id: 12345,
            api_hash: "abcdef0123456789abcdef0123456789".to_string(),
        };
        save_credentials(&dir, &creds, false).unwrap();
        let loaded = load_credentials(&dir).unwrap();
        assert_eq!(loaded, creds);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn round_trip_encrypted() {
        let dir = temp_dir("enc");
        let creds = Credentials {
            api_id: 12345,
            api_hash: "abcdef0123456789abcdef0123456789".to_string(),
        };
        save_credentials(&dir, &creds, true).unwrap();
        let loaded = load_credentials(&dir).unwrap();
        assert_eq!(loaded, creds);
        let raw = std::fs::read_to_string(dir.join(CREDENTIALS_FILE)).unwrap();
        assert!(!raw.contains(&creds.api_hash));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn debug_redacts_api_hash() {
        let creds = Credentials {
            api_id: 12345,
            api_hash: "abcdef0123456789abcdef0123456789".to_string(),
        };
        let s = format!("{:?}", creds);
        assert!(s.contains("12345"));
        assert!(!s.contains("abcdef0123456789abcdef0123456789"));
        assert!(s.contains("oculto"));
    }
}

