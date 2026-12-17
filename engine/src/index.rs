//! Índice da biblioteca: estruturas e I/O do `library_index.json`.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Versão do formato do índice.
pub const INDEX_VERSION: u32 = 1;

/// Um jogo descoberto pelo scanner.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Game {
    pub id: String,
    pub folder: String,
    pub title: String,
    pub size_bytes: u64,
    pub file_count: u64,
    pub exe_candidates: Vec<String>,
    pub exe_auto: Option<String>,
    pub exe_override: Option<String>,
    pub save_paths: Vec<String>,
    pub cover: Option<String>,
    pub playtime_secs: u64,
    #[serde(default)]
    pub max_mtime: Option<u64>,
    #[serde(default)]
    pub skip_save_discovery: bool,
}

/// O índice completo da biblioteca, salvo em `library_index.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Index {
    pub version: u32,
    pub library_root: String,
    pub scanned_at: u64,
    pub games: Vec<Game>,
}

impl Index {
    /// Índice vazio (usado quando o arquivo ainda não existe).
    pub fn empty() -> Self {
        Index {
            version: INDEX_VERSION,
            library_root: String::new(),
            scanned_at: 0,
            games: Vec::new(),
        }
    }
}

/// Erros de leitura, escrita ou edição do índice.
#[derive(Debug)]
pub enum IndexError {
    Io(io::Error),
    Corrupt(String),
    NotFound(String),
}

impl fmt::Display for IndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IndexError::Io(e) => write!(f, "erro de I/O no índice: {}", e),
            IndexError::Corrupt(m) => write!(f, "{}", m),
            IndexError::NotFound(m) => write!(f, "{}", m),
        }
    }
}

impl std::error::Error for IndexError {}

impl From<io::Error> for IndexError {
    fn from(e: io::Error) -> Self {
        IndexError::Io(e)
    }
}

/// Carrega o índice. Arquivo inexistente devolve um índice vazio (não é erro);
/// arquivo corrompido é erro.
pub fn load_index(path: &Path) -> Result<Index, IndexError> {
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Index::empty()),
        Err(e) => return Err(IndexError::Io(e)),
    };
    let index: Index = serde_json::from_str(&content).map_err(|e| {
        IndexError::Corrupt(format!(
            "índice corrompido em {}: {}",
            path.display(),
            e
        ))
    })?;
    Ok(index)
}

/// Salva o índice de forma atômica: escreve `<arquivo>.tmp` e renomeia por cima.
pub fn save_index(path: &Path, index: &Index) -> Result<(), IndexError> {
    let json = serde_json::to_string_pretty(index)
        .map_err(|e| IndexError::Corrupt(format!("não consegui serializar o índice: {}", e)))?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(IndexError::Io)?;
        }
    }
    let tmp = tmp_path(path);
    fs::write(&tmp, json.as_bytes()).map_err(IndexError::Io)?;
    fs::rename(&tmp, path).map_err(IndexError::Io)?;
    Ok(())
}

/// Define (ou limpa, com `None`) o `exe_override` de um jogo pelo `id`.
///
/// Aceita qualquer caminho relativo. Se ele não estiver em `exe_candidates`, é
/// tratado como caminho livre do usuário — a responsabilidade de avisar é do
/// chamador. Nada aqui toca a unidade (nenhuma validação de disco).
pub fn set_exe_override(index: &mut Index, id: &str, exe: Option<&str>) -> Result<(), IndexError> {
    let game = index
        .games
        .iter_mut()
        .find(|g| g.id == id)
        .ok_or_else(|| IndexError::NotFound(format!("jogo com id '{}' não encontrado no índice", id)))?;
    match exe {
        Some(e) => {
            let normalized = e.replace('\\', "/");
            let normalized = normalized.trim().to_string();
            game.exe_override = if normalized.is_empty() {
                None
            } else {
                Some(normalized)
            };
        }
        None => game.exe_override = None,
    }
    Ok(())
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".tmp");
    PathBuf::from(s)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "cloudstage_idx_test_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn sample_index() -> Index {
        Index {
            version: INDEX_VERSION,
            library_root: "T:\\Jogos".to_string(),
            scanned_at: 123456,
            games: vec![Game {
                id: "game-a".to_string(),
                folder: "Game A".to_string(),
                title: "Game A".to_string(),
                size_bytes: 100,
                file_count: 3,
                exe_candidates: vec!["game.exe".to_string()],
                exe_auto: Some("game.exe".to_string()),
                exe_override: None,
                save_paths: Vec::new(),
                cover: None,
                playtime_secs: 0,
                max_mtime: None,
                skip_save_discovery: false,
            }],
        }
    }

    #[test]
    fn round_trip() {
        let base = temp_dir("round");
        let p = base.join("index.json");
        let idx = sample_index();
        save_index(&p, &idx).unwrap();
        let loaded = load_index(&p).unwrap();
        assert_eq!(idx, loaded);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn load_nonexistent_is_empty() {
        let base = temp_dir("missing");
        let p = base.join("nope.json");
        let idx = load_index(&p).unwrap();
        assert!(idx.games.is_empty());
        assert_eq!(idx.version, INDEX_VERSION);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn load_corrupt_errors_and_preserves_file() {
        let base = temp_dir("corrupt");
        let p = base.join("index.json");
        let bad = "{ isto não é json";
        fs::write(&p, bad).unwrap();
        let err = load_index(&p).unwrap_err();
        assert!(matches!(err, IndexError::Corrupt(_)));
        assert_eq!(fs::read_to_string(&p).unwrap(), bad);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn set_exe_override_works() {
        let mut idx = sample_index();
        set_exe_override(&mut idx, "game-a", Some("bin\\game.exe")).unwrap();
        assert_eq!(idx.games[0].exe_override.as_deref(), Some("bin/game.exe"));
        set_exe_override(&mut idx, "game-a", None).unwrap();
        assert!(idx.games[0].exe_override.is_none());
        assert!(matches!(
            set_exe_override(&mut idx, "nao-existe", Some("x.exe")),
            Err(IndexError::NotFound(_))
        ));
    }

    #[test]
    fn save_creates_parent_dirs() {
        let base = temp_dir("save_parents");
        let p = base.join("a/b/c/index.json");
        save_index(&p, &sample_index()).unwrap();
        assert!(p.exists());
        let loaded = load_index(&p).unwrap();
        assert_eq!(loaded, sample_index());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn loads_legacy_index_without_max_mtime() {
        let base = temp_dir("legacy_idx");
        let p = base.join("index.json");
        let legacy = r#"{
  "version": 1,
  "library_root": "T:\\Jogos",
  "scanned_at": 100,
  "games": [{
    "id": "g1",
    "folder": "G1",
    "title": "G1",
    "size_bytes": 10,
    "file_count": 1,
    "exe_candidates": [],
    "exe_auto": null,
    "exe_override": null,
    "save_paths": [],
    "cover": null,
    "playtime_secs": 5
  }]
}"#;
        fs::write(&p, legacy).unwrap();
        let loaded = load_index(&p).unwrap();
        assert_eq!(loaded.games.len(), 1);
        assert_eq!(loaded.games[0].max_mtime, None);
        fs::remove_dir_all(&base).unwrap();
    }
}

