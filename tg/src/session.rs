//! Gerenciamento de sessão independente.
//!
//! A sessão do CloudStage é uma sessão própria (nunca a do Xerife), guardada num
//! arquivo SQLite (`telegram.session`) dentro do diretório de dados privado do usuário.
//! A recuperação é simples: ao abrir, reabrimos o mesmo arquivo — nada é re-logado
//! enquanto a chave de autorização estiver válida.

use crate::error::{Error, Result};
use grammers_client::session::storages::SqliteSession;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Nome do arquivo de sessão (SQLite) no diretório de dados.
pub const SESSION_FILE: &str = "telegram.session";

/// Guarda o caminho da sessão e a abre sob demanda.
#[derive(Debug, Clone)]
pub struct SessionStore {
    path: PathBuf,
}

impl SessionStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(SESSION_FILE),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Retorna `true` se já existe um arquivo de sessão no disco.
    pub fn exists(&self) -> bool {
        self.path.is_file()
    }

    /// Abre (ou cria) a sessão SQLite. Não faz chamada de rede.
    pub async fn open(&self) -> Result<Arc<SqliteSession>> {
        let p = self
            .path
            .to_str()
            .ok_or_else(|| Error::Session("caminho da sessão não é UTF-8".to_string()))?;
        let session = SqliteSession::open(p)
            .await
            .map_err(|e| Error::Session(format!("não consegui abrir a sessão: {e:?}")))?;
        Ok(Arc::new(session))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "cloudstage_tg_session_{}_{}_{}",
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

    #[tokio::test]
    async fn opens_and_persists_file() {
        let dir = temp_dir("open");
        let store = SessionStore::new(&dir);
        assert!(!store.exists());
        let session = store.open().await.unwrap();
        // sessão aberta: o arquivo SQLite foi criado no disco
        assert!(store.exists());
        drop(session);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
