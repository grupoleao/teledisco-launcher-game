//! Manifesto da pasta do jogo no cache: permite enviar para a nuvem só o que mudou.
//!
//! O manifesto fica em `<cache_root>\.cloudstage\<id>.json` e guarda, para cada arquivo da
//! pasta do jogo no cache, o caminho relativo, o tamanho e o mtime (segundos Unix).
//! Só lê o lado local: nada é consultado na nuvem para decidir o que mudou.

use crate::cache::{unix_now, CacheError};
use crate::cloud_http::{sync_tree_http, CloudHttpClient};
use crate::config::Config;
use crate::saves::{sync_newer_selected, SyncReport};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::UNIX_EPOCH;

/// Versão do formato do manifesto.
pub const MANIFEST_VERSION: u32 = 1;
/// Subpasta do `cache_root` onde ficam os manifestos.
pub const MANIFEST_DIR: &str = ".cloudstage";
/// Sufixo de arquivo temporário de cópia, ignorado no manifesto.
const PART_SUFFIX: &str = ".cstage.part";

/// Um arquivo da pasta do jogo no cache.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestEntry {
    /// Caminho relativo à pasta do jogo, sempre com `/` como separador.
    pub path: String,
    pub size: u64,
    /// mtime em segundos desde a época Unix (0 quando indisponível).
    pub mtime: u64,
}

/// Manifesto de uma pasta de jogo no cache.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GameManifest {
    pub version: u32,
    pub id: String,
    pub saved_at: u64,
    pub files: Vec<ManifestEntry>,
}

/// Eventos da sincronização da pasta do jogo (enviados ao chamador durante o fechamento).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderSyncEvent {
    /// Começou o envio: total de arquivos alterados e bytes a enviar.
    Started { files: u64, bytes: u64 },
    /// Terminou o envio: quantos arquivos foram copiados.
    Finished { files_done: u64 },
}

/// Resultado da sincronização da pasta do jogo.
#[derive(Debug, Default)]
pub struct FolderSyncOutcome {
    /// Arquivos novos ou alterados detectados pelo manifesto.
    pub changed: u64,
    /// Soma dos bytes dos arquivos novos/alterados.
    pub bytes_total: u64,
    /// `None` quando nada mudou (nada é enviado).
    pub report: Option<SyncReport>,
    /// Erros de leitura/gravação do manifesto.
    pub errors: Vec<String>,
}

impl FolderSyncOutcome {
    /// `true` quando a sincronização ou a gravação do manifesto teve algum erro.
    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
            || self
                .report
                .as_ref()
                .map(|r| r.has_errors())
                .unwrap_or(false)
    }
}

/// Nome de arquivo seguro para o id (ids podem conter `:` e outros caracteres inválidos).
pub fn manifest_file_name(id: &str) -> String {
    let mut name = String::new();
    for c in id.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
            name.push(c);
        } else {
            name.push('_');
        }
    }
    if name.is_empty() {
        name.push('_');
    }
    format!("{}.json", name)
}

/// Caminho do manifesto: `<cache_root>\.cloudstage\<id>.json`.
pub fn manifest_path(cache_root: &Path, id: &str) -> PathBuf {
    cache_root.join(MANIFEST_DIR).join(manifest_file_name(id))
}

/// Lista os arquivos de `folder` (ignora `.cstage.part` e links simbólicos).
pub fn snapshot_folder(folder: &Path) -> io::Result<Vec<ManifestEntry>> {
    let mut out = Vec::new();
    if !folder.is_dir() {
        return Ok(out);
    }
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                if path.to_string_lossy().ends_with(PART_SUFFIX) {
                    continue;
                }
                let rel = match path.strip_prefix(folder) {
                    Ok(r) => r,
                    Err(_) => continue,
                };
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                out.push(ManifestEntry {
                    path: rel_to_string(rel),
                    size: meta.len(),
                    mtime,
                });
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn rel_to_string(rel: &Path) -> String {
    rel.to_string_lossy().replace('\\', "/")
}

fn string_to_rel(rel: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for part in rel.split('/') {
        if !part.is_empty() {
            out.push(part);
        }
    }
    out
}

/// Grava o manifesto de `folder` em `<cache_root>\.cloudstage\<id>.json` (escrita atômica).
pub fn write_manifest(
    cache_root: &Path,
    id: &str,
    folder: &Path,
) -> Result<GameManifest, CacheError> {
    let files = snapshot_folder(folder)?;
    let manifest = GameManifest {
        version: MANIFEST_VERSION,
        id: id.to_string(),
        saved_at: unix_now(),
        files,
    };
    save_manifest(cache_root, &manifest)?;
    Ok(manifest)
}

/// Salva um manifesto já montado (escrita atômica via `.tmp` + rename).
pub fn save_manifest(cache_root: &Path, manifest: &GameManifest) -> Result<(), CacheError> {
    let path = manifest_path(cache_root, &manifest.id);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(manifest).map_err(|e| {
        CacheError::Corrupt(format!(
            "não consegui serializar o manifesto de '{}': {}",
            manifest.id, e
        ))
    })?;
    let tmp = path.with_file_name(format!("{}.tmp", manifest_file_name(&manifest.id)));
    fs::write(&tmp, json.as_bytes())?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

/// Lê o manifesto de `id`; `None` quando não existe ou está corrompido.
pub fn load_manifest(cache_root: &Path, id: &str) -> Option<GameManifest> {
    let path = manifest_path(cache_root, id);
    let content = fs::read_to_string(&path).ok()?;
    serde_json::from_str(&content).ok()
}

/// Arquivos novos ou alterados (tamanho ou mtime diferentes) em relação ao manifesto.
///
/// Sem manifesto, todos os arquivos da pasta contam como novos.
pub fn changed_files(manifest: Option<&GameManifest>, folder: &Path) -> Vec<ManifestEntry> {
    let current = match snapshot_folder(folder) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let Some(manifest) = manifest else {
        return current;
    };
    let mut prev: HashMap<&str, &ManifestEntry> = HashMap::new();
    for e in &manifest.files {
        prev.insert(e.path.as_str(), e);
    }
    current
        .into_iter()
        .filter(|e| match prev.get(e.path.as_str()) {
            Some(p) => p.size != e.size || p.mtime != e.mtime,
            None => true,
        })
        .collect()
}

/// Envia para `library_root\<pasta>` apenas os arquivos novos ou alterados em relação ao
/// manifesto, com as regras do `sync_newer` (nunca sobrescreve arquivo mais novo na nuvem,
/// nunca apaga na nuvem, escrita atômica). Depois atualiza o manifesto.
///
/// Se nada mudou, nada é enviado e `report` volta `None`.
pub fn sync_game_folder(
    config: &Config,
    id: &str,
    folder: &str,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(FolderSyncEvent),
) -> FolderSyncOutcome {
    let cache_root = Path::new(&config.cache_root);
    let cache_game = cache_root.join(folder);
    let lib_game = Path::new(&config.library_root).join(folder);

    let manifest = load_manifest(cache_root, id);
    let changed = changed_files(manifest.as_ref(), &cache_game);
    if changed.is_empty() {
        return FolderSyncOutcome::default();
    }

    let bytes_total: u64 = changed.iter().map(|e| e.size).sum();
    let rels: Vec<PathBuf> = changed.iter().map(|e| string_to_rel(&e.path)).collect();

    on_event(FolderSyncEvent::Started {
        files: changed.len() as u64,
        bytes: bytes_total,
    });
    let report = sync_newer_selected(&cache_game, &lib_game, &rels, cancel);
    on_event(FolderSyncEvent::Finished {
        files_done: report.copied,
    });

    let mut outcome = FolderSyncOutcome {
        changed: changed.len() as u64,
        bytes_total,
        report: Some(report),
        errors: Vec::new(),
    };
    if let Err(e) = write_manifest(cache_root, id, &cache_game) {
        outcome.errors.push(e.to_string());
    }
    outcome
}

/// Versão HTTP WebDAV de `sync_game_folder`: envia alterações do cache direto para o TeleDisco
/// local WebDAV sem escrever na unidade T:.
pub fn sync_game_folder_http(
    client: &CloudHttpClient,
    config: &Config,
    id: &str,
    folder: &str,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(FolderSyncEvent),
) -> FolderSyncOutcome {
    let cache_root = Path::new(&config.cache_root);
    let cache_game = cache_root.join(folder);
    let library_root = Path::new(&config.library_root);

    let manifest = load_manifest(cache_root, id);
    let changed = changed_files(manifest.as_ref(), &cache_game);
    if changed.is_empty() {
        return FolderSyncOutcome::default();
    }

    let bytes_total: u64 = changed.iter().map(|e| e.size).sum();
    let rels: Vec<PathBuf> = changed.iter().map(|e| string_to_rel(&e.path)).collect();

    on_event(FolderSyncEvent::Started {
        files: changed.len() as u64,
        bytes: bytes_total,
    });
    let http_rep = sync_tree_http(
        client,
        &cache_game,
        library_root,
        Path::new(folder),
        Some(&rels),
        std::time::Duration::from_secs(10),
        cancel,
    );
    let report = SyncReport {
        copied: http_rep.copied,
        bytes: http_rep.bytes,
        skipped: http_rep.skipped,
        conflicts: http_rep.conflicts,
        errors: http_rep.errors,
    };
    on_event(FolderSyncEvent::Finished {
        files_done: report.copied,
    });

    let mut outcome = FolderSyncOutcome {
        changed: changed.len() as u64,
        bytes_total,
        report: Some(report),
        errors: Vec::new(),
    };
    if !outcome.has_errors() {
        if let Err(e) = write_manifest(cache_root, id, &cache_game) {
            outcome.errors.push(e.to_string());
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "cloudstage_manifest_test_{}_{}_{}",
            tag,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn write_file(root: &Path, rel: &str, bytes: &[u8]) {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, bytes).unwrap();
    }

    fn set_mtime(path: &Path, when: SystemTime) {
        let f = fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(when).unwrap();
    }

    fn make_config(lib: &Path, cache: &Path) -> Config {
        Config::new(lib.display().to_string(), cache.display().to_string())
    }

    fn noop() -> impl FnMut(FolderSyncEvent) {
        |_ev: FolderSyncEvent| {}
    }

    #[test]
    fn manifest_is_written_under_cloudstage_dir() {
        let base = temp_dir("path");
        let cache = base.join("cache");
        let game = cache.join("GameA");
        write_file(&game, "data.bin", b"1234");
        let manifest = write_manifest(&cache, "game-a", &game).unwrap();
        assert_eq!(manifest.files.len(), 1);
        assert_eq!(manifest.files[0].path, "data.bin");
        assert_eq!(manifest.files[0].size, 4);
        let expected = cache.join(".cloudstage").join("game-a.json");
        assert!(
            expected.is_file(),
            "manifesto deveria estar em {}",
            expected.display()
        );
        let loaded = load_manifest(&cache, "game-a").unwrap();
        assert_eq!(loaded, manifest);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn nothing_changed_sends_nothing() {
        let base = temp_dir("nothing");
        let lib = base.join("lib");
        let cache = base.join("cache");
        let game = cache.join("GameA");
        write_file(&lib, "GameA/data.bin", b"igual");
        write_file(&game, "data.bin", b"igual");
        write_manifest(&cache, "game-a", &game).unwrap();

        let config = make_config(&lib, &cache);
        let cancel = AtomicBool::new(false);
        let mut called = false;
        let outcome = sync_game_folder(&config, "game-a", "GameA", &cancel, &mut |_ev| {
            called = true;
        });
        assert_eq!(outcome.changed, 0);
        assert!(outcome.report.is_none(), "nada mudou: nada deve ser enviado");
        assert!(!called, "sem mudanças, nenhum evento deve ser emitido");
        assert!(outcome.errors.is_empty());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn conflict_does_not_overwrite_newer_cloud_file() {
        let base = temp_dir("conflict");
        let lib = base.join("lib");
        let cache = base.join("cache");
        let game = cache.join("GameA");
        write_file(&lib, "GameA/save.bin", b"nuvem");
        write_file(&game, "save.bin", b"local");
        write_manifest(&cache, "game-a", &game).unwrap();

        // O arquivo local muda agora; o da nuvem já está com mtime no futuro (mais novo).
        write_file(&game, "save.bin", b"local alterado");
        let future = SystemTime::now() + Duration::from_secs(3600);
        set_mtime(&lib.join("GameA").join("save.bin"), future);

        let config = make_config(&lib, &cache);
        let cancel = AtomicBool::new(false);
        let outcome = sync_game_folder(&config, "game-a", "GameA", &cancel, &mut noop());
        let report = outcome.report.expect("deve haver relatório de envio");
        assert_eq!(report.copied, 0, "conflito não pode copiar");
        assert_eq!(report.conflicts, vec!["save.bin".to_string()]);
        assert_eq!(
            fs::read(lib.join("GameA").join("save.bin")).unwrap(),
            b"nuvem",
            "arquivo mais novo na nuvem não pode ser sobrescrito"
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn sync_only_changed_files_with_manifest() {
        let base = temp_dir("only_changed");
        let lib = base.join("lib");
        let cache = base.join("cache");
        let game = cache.join("GameA");
        write_file(&lib, "GameA/keep.bin", b"original");
        write_file(&game, "keep.bin", b"original");
        write_file(&lib, "GameA/changed.bin", b"v1");
        write_file(&game, "changed.bin", b"v1");
        write_file(&lib, "GameA/sub/unchanged.txt", b"same");
        write_file(&game, "sub/unchanged.txt", b"same");
        // Nuvem com mtime bem antigo: se um arquivo intocado fosse reenviado, seria copiado.
        let old = SystemTime::now() - Duration::from_secs(7200);
        set_mtime(&lib.join("GameA").join("keep.bin"), old);
        set_mtime(&lib.join("GameA").join("sub").join("unchanged.txt"), old);
        set_mtime(&game.join("sub").join("unchanged.txt"), old);

        write_manifest(&cache, "game-a", &game).unwrap();

        // O jogo altera um arquivo e cria outro.
        write_file(&game, "changed.bin", b"versao dois");
        write_file(&game, "new.bin", b"novo");

        let config = make_config(&lib, &cache);
        let cancel = AtomicBool::new(false);
        let mut events: Vec<FolderSyncEvent> = Vec::new();
        let outcome =
            sync_game_folder(&config, "game-a", "GameA", &cancel, &mut |ev| events.push(ev));

        assert_eq!(outcome.changed, 2);
        let expected_bytes = "versao dois".len() as u64 + 4;
        assert_eq!(outcome.bytes_total, expected_bytes);
        let report = outcome.report.expect("mudou: deve enviar");
        assert_eq!(
            report.copied, 2,
            "só os dois arquivos alterados devem ser enviados"
        );
        assert_eq!(report.bytes, expected_bytes);
        assert!(report.conflicts.is_empty());
        assert!(report.errors.is_empty());
        assert_eq!(
            fs::read(lib.join("GameA").join("changed.bin")).unwrap(),
            b"versao dois"
        );
        assert_eq!(fs::read(lib.join("GameA").join("new.bin")).unwrap(), b"novo");
        assert_eq!(
            fs::read(lib.join("GameA").join("keep.bin")).unwrap(),
            b"original"
        );
        assert!(events.contains(&FolderSyncEvent::Started {
            files: 2,
            bytes: expected_bytes
        }));
        assert!(events.contains(&FolderSyncEvent::Finished { files_done: 2 }));

        // Manifesto atualizado: nada mais mudou desde o envio.
        let manifest = load_manifest(&cache, "game-a").unwrap();
        assert!(manifest.files.iter().any(|e| e.path == "new.bin"));
        assert!(changed_files(Some(&manifest), &game).is_empty());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn sync_never_deletes_cloud_files() {
        let base = temp_dir("no_delete");
        let lib = base.join("lib");
        let cache = base.join("cache");
        let game = cache.join("GameA");
        write_file(&lib, "GameA/sumiu.bin", b"x");
        write_file(&game, "sumiu.bin", b"x");
        write_manifest(&cache, "game-a", &game).unwrap();

        // O jogo apaga o arquivo no cache: apagar não é mudança a enviar e a nuvem fica intacta.
        fs::remove_file(game.join("sumiu.bin")).unwrap();
        let config = make_config(&lib, &cache);
        let cancel = AtomicBool::new(false);
        let outcome = sync_game_folder(&config, "game-a", "GameA", &cancel, &mut noop());
        assert!(outcome.report.is_none());
        assert!(lib.join("GameA").join("sumiu.bin").is_file());
        fs::remove_dir_all(&base).unwrap();
    }
}



