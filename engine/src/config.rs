//! Configuração do launcher (`config.json`): locais escolhidos pelo usuário e política de cache.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Versão do formato do `config.json`.
pub const CONFIG_VERSION: u32 = 1;
/// Número padrão de threads.
pub const DEFAULT_THREADS: usize = 8;
/// Buffer padrão por thread, em MB.
pub const DEFAULT_BUFFER_MB: usize = 4;
/// Teto padrão de cache, em GB.
pub const DEFAULT_LIMIT_GB: u64 = 80;
/// Subpasta padrão criada quando o usuário escolhe a raiz de um disco como cache.
pub const DEFAULT_CACHE_SUBDIR: &str = "CloudStageCache";
/// Envio paralelo padrão via WebDAV (1 a 4).
pub const DEFAULT_UPLOAD_PARALLEL: usize = 2;
/// Envio paralelo padrão de arquivos pequenos (até 1 MiB) via WebDAV (1 a 16).
pub const DEFAULT_UPLOAD_PARALLEL_SMALL: usize = 4;

fn default_upload_parallel() -> usize {
    DEFAULT_UPLOAD_PARALLEL
}

fn default_upload_parallel_small() -> usize {
    DEFAULT_UPLOAD_PARALLEL_SMALL
}

fn default_true() -> bool {
    true
}

/// Se `raw` for a raiz de um disco (ex.: `D:\`), acrescenta `CloudStageCache`.
pub fn normalize_cache_root(raw: &str) -> String {
    let trimmed = raw.trim();
    let p = Path::new(trimmed);
    if !trimmed.is_empty() && is_root_path(p) {
        p.join(DEFAULT_CACHE_SUBDIR).to_string_lossy().into_owned()
    } else {
        trimmed.to_string()
    }
}

/// Política de limpeza do cache.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CachePolicy {
    /// Sem cache: o jogo é apagado assim que fechar.
    None,
    /// Guarda só os N jogos usados mais recentemente.
    KeepLast { count: usize },
    /// Teto em GB com evicção LRU.
    LimitGb { gb: u64 },
}

impl Default for CachePolicy {
    fn default() -> Self {
        CachePolicy::LimitGb { gb: DEFAULT_LIMIT_GB }
    }
}

/// Configuração completa do launcher.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Config {
    pub version: u32,
    pub library_root: String,
    pub cache_root: String,
    pub threads: usize,
    pub buffer_mb: usize,
    pub cache_policy: CachePolicy,
    #[serde(default)]
    pub auto_upload_new: bool,
    #[serde(default = "default_upload_parallel")]
    pub upload_parallel: usize,
    /// Envios simultâneos de arquivos pequenos (até 1 MiB), em grupo próprio.
    #[serde(default = "default_upload_parallel_small")]
    pub upload_parallel_small: usize,
    #[serde(default = "default_true")]
    pub prevent_sleep_during_upload: bool,
    /// Apaga a cópia local automaticamente depois de uma conferência completa 100% idêntica.
    #[serde(default)]
    pub auto_delete_after_verify: bool,
}

impl Config {
    /// Configuração nova com os padrões e os dois locais informados.
    pub fn new(library_root: String, cache_root: String) -> Self {
        Config {
            version: CONFIG_VERSION,
            library_root,
            cache_root,
            threads: DEFAULT_THREADS,
            buffer_mb: DEFAULT_BUFFER_MB,
            cache_policy: CachePolicy::default(),
            auto_upload_new: false,
            upload_parallel: DEFAULT_UPLOAD_PARALLEL,
            upload_parallel_small: DEFAULT_UPLOAD_PARALLEL_SMALL,
            prevent_sleep_during_upload: true,
            auto_delete_after_verify: false,
        }
    }
}

/// Erros de leitura, escrita e validação da configuração.
#[derive(Debug)]
pub enum ConfigError {
    Io(io::Error),
    Corrupt(String),
    Invalid(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Io(e) => write!(f, "erro de I/O na configuração: {}", e),
            ConfigError::Corrupt(m) => write!(f, "{}", m),
            ConfigError::Invalid(m) => write!(f, "{}", m),
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<io::Error> for ConfigError {
    fn from(e: io::Error) -> Self {
        ConfigError::Io(e)
    }
}
/// Carrega a configuração. Arquivo ausente é erro com instrução de `config init`.
pub fn load_config(path: &Path) -> Result<Config, ConfigError> {
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(ConfigError::Invalid(format!(
                "arquivo de configuração não encontrado em {}. Rode `copy_engine config init --library <pasta> --cache <pasta>` para criá-lo.",
                path.display()
            )));
        }
        Err(e) => return Err(ConfigError::Io(e)),
    };
    let config: Config = serde_json::from_str(&content).map_err(|e| {
        ConfigError::Corrupt(format!(
            "config.json corrompido em {}: {}",
            path.display(),
            e
        ))
    })?;
    Ok(config)
}

/// Salva a configuração de forma atômica, criando as pastas-pai.
pub fn save_config(path: &Path, config: &Config) -> Result<(), ConfigError> {
    let json = serde_json::to_string_pretty(config)
        .map_err(|e| ConfigError::Corrupt(format!("não consegui serializar a configuração: {}", e)))?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(ConfigError::Io)?;
        }
    }
    let tmp = tmp_path(path);
    fs::write(&tmp, json.as_bytes()).map_err(ConfigError::Io)?;
    fs::rename(&tmp, path).map_err(ConfigError::Io)?;
    Ok(())
}
/// Valida a configuração. Pode criar o `cache_root` se ele não existir (e o pai existir).
pub fn validate_config(config: &Config) -> Result<(), ConfigError> {
    if config.threads < 1 || config.threads > 16 {
        return Err(ConfigError::Invalid("threads deve estar entre 1 e 16".to_string()));
    }
    if config.upload_parallel < 1 || config.upload_parallel > 4 {
        return Err(ConfigError::Invalid(
            "upload_parallel deve estar entre 1 e 4".to_string(),
        ));
    }
    if config.upload_parallel_small < 1 || config.upload_parallel_small > 16 {
        return Err(ConfigError::Invalid(
            "upload_parallel_small deve estar entre 1 e 16".to_string(),
        ));
    }
    if config.buffer_mb < 1 {
        return Err(ConfigError::Invalid("buffer_mb deve ser pelo menos 1".to_string()));
    }
    match &config.cache_policy {
        CachePolicy::KeepLast { count } if *count < 1 => {
            return Err(ConfigError::Invalid("keep_last: count deve ser pelo menos 1".to_string()));
        }
        CachePolicy::LimitGb { gb } if *gb == 0 => {
            return Err(ConfigError::Invalid("limit_gb: gb deve ser maior que 0".to_string()));
        }
        _ => {}
    }

    let lib = Path::new(&config.library_root);
    let lib_is_dir = fs::metadata(lib).map(|m| m.is_dir()).unwrap_or(false);
    if !lib_is_dir {
        return Err(ConfigError::Invalid(format!(
            "library_root não existe: {}",
            lib.display()
        )));
    }

    let cache = Path::new(&config.cache_root);
    if is_root_path(cache) {
        return Err(ConfigError::Invalid(
            "cache_root não pode ser a raiz de um disco; escolha uma subpasta".to_string(),
        ));
    }
    if !cache.exists() {
        let parent = cache
            .parent()
            .ok_or_else(|| ConfigError::Invalid("cache_root precisa de uma pasta pai".to_string()))?;
        if parent.as_os_str().is_empty() {
            return Err(ConfigError::Invalid(
                "cache_root precisa de uma pasta pai".to_string(),
            ));
        }
        if !parent.is_dir() {
            return Err(ConfigError::Invalid(format!(
                "a pasta pai do cache_root não existe: {}",
                parent.display()
            )));
        }
        fs::create_dir(cache).map_err(|e| {
            ConfigError::Invalid(format!(
                "não consegui criar cache_root {}: {}",
                cache.display(),
                e
            ))
        })?;
    }
    if !cache.is_dir() {
        return Err(ConfigError::Invalid(format!(
            "cache_root não é um diretório: {}",
            cache.display()
        )));
    }

    let lib_abs = std::path::absolute(lib)
        .map_err(|e| ConfigError::Invalid(format!("não consegui resolver library_root: {}", e)))?;
    let cache_abs = std::path::absolute(cache)
        .map_err(|e| ConfigError::Invalid(format!("não consegui resolver cache_root: {}", e)))?;
    let cache_canon = cache
        .canonicalize()
        .or_else(|_| std::path::absolute(cache))
        .map_err(|e| ConfigError::Invalid(format!("não consegui resolver cache_root: {}", e)))?;
    if is_root_path(&cache_canon) {
        return Err(ConfigError::Invalid(
            "cache_root não pode ser a raiz de um disco; escolha uma subpasta".to_string(),
        ));
    }

    let lib_parts = path_components_ci(&lib_abs);
    for cache_ref in [&cache_abs, &cache_canon] {
        let cache_parts = path_components_ci(cache_ref);
        if lib_parts == cache_parts {
            return Err(ConfigError::Invalid(
                "library_root e cache_root não podem ser o mesmo caminho".to_string(),
            ));
        }
        if lib_parts.len() > cache_parts.len() && lib_parts.starts_with(&cache_parts) {
            return Err(ConfigError::Invalid(
                "library_root não pode estar dentro do cache_root".to_string(),
            ));
        }
        if cache_parts.len() > lib_parts.len() && cache_parts.starts_with(&lib_parts) {
            return Err(ConfigError::Invalid(
                "cache_root não pode estar dentro do library_root".to_string(),
            ));
        }
    }
    Ok(())
}

/// Normaliza componentes de um caminho para comparação sem diferenciar maiúsculas/minúsculas
/// e removendo o prefixo `\\?\` gerado por `canonicalize()` no Windows.
fn path_components_ci(p: &Path) -> Vec<String> {
    let mut parts = Vec::new();
    for comp in p.components() {
        match comp {
            Component::Prefix(pref) => {
                let raw = pref.as_os_str().to_string_lossy();
                let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
                    format!(r"\\{}", rest)
                } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
                    rest.to_string()
                } else {
                    raw.into_owned()
                };
                parts.push(stripped.to_lowercase());
            }
            Component::RootDir => parts.push("/".to_string()),
            Component::CurDir => {}
            Component::ParentDir => parts.push("..".to_string()),
            Component::Normal(s) => parts.push(s.to_string_lossy().to_lowercase()),
        }
    }
    parts
}

/// Raiz de disco é um caminho sem componente "normal" (ex.: `D:\`, `/`).
fn is_root_path(p: &Path) -> bool {
    !p.components().any(|c| matches!(c, Component::Normal(_)))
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
            "cloudstage_cfg_test_{}_{}_{}",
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

    #[test]
    fn round_trip() {
        let base = temp_dir("round");
        let p = base.join("config.json");
        let cfg = Config::new(
            base.join("lib").display().to_string(),
            base.join("cache").display().to_string(),
        );
        save_config(&p, &cfg).unwrap();
        let loaded = load_config(&p).unwrap();
        assert_eq!(cfg, loaded);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn missing_file_errors_with_instruction() {
        let base = temp_dir("missing");
        let p = base.join("nope.json");
        let err = load_config(&p).unwrap_err();
        assert!(err.to_string().contains("config init"));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn validates_equal_roots() {
        let base = temp_dir("eq");
        let lib = base.join("lib");
        fs::create_dir_all(&lib).unwrap();
        let cfg = Config::new(lib.display().to_string(), lib.display().to_string());
        assert!(validate_config(&cfg).is_err());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn validates_cache_inside_library() {
        let base = temp_dir("inside");
        let lib = base.join("lib");
        let cache = lib.join("cache");
        fs::create_dir_all(&lib).unwrap();
        let cfg = Config::new(lib.display().to_string(), cache.display().to_string());
        assert!(validate_config(&cfg).is_err());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn validates_cache_drive_root() {
        let base = temp_dir("root");
        let lib = base.join("lib");
        fs::create_dir_all(&lib).unwrap();
        let cfg = Config::new(lib.display().to_string(), "C:\\".to_string());
        assert!(validate_config(&cfg).is_err());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn validates_invalid_policy() {
        let base = temp_dir("policy");
        let lib = base.join("lib");
        let cache = base.join("cache");
        fs::create_dir_all(&lib).unwrap();
        fs::create_dir_all(&cache).unwrap();
        let mut cfg = Config::new(lib.display().to_string(), cache.display().to_string());
        cfg.cache_policy = CachePolicy::LimitGb { gb: 0 };
        assert!(validate_config(&cfg).is_err());
        cfg.cache_policy = CachePolicy::KeepLast { count: 0 };
        assert!(validate_config(&cfg).is_err());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn creates_cache_root_if_parent_exists() {
        let base = temp_dir("create");
        let lib = base.join("lib");
        let cache = base.join("cache");
        fs::create_dir_all(&lib).unwrap();
        let cfg = Config::new(lib.display().to_string(), cache.display().to_string());
        validate_config(&cfg).unwrap();
        assert!(cache.is_dir());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn validates_case_insensitive_nested_and_equal() {
        let base = temp_dir("ci");
        let lib = base.join("LibDir");
        let cache_inside = lib.join("CacheSub");
        fs::create_dir_all(&cache_inside).unwrap();

        let lib_upper = lib.display().to_string().to_uppercase();
        let cache_lower = cache_inside.display().to_string().to_lowercase();
        let cfg_nested = Config::new(lib_upper.clone(), cache_lower);
        assert!(validate_config(&cfg_nested).is_err());

        let cfg_equal = Config::new(lib_upper, lib.display().to_string().to_lowercase());
        assert!(validate_config(&cfg_equal).is_err());

        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn normalize_cache_root_appends_subdir_on_drive_root() {
        assert_eq!(normalize_cache_root(r"D:\"), r"D:\CloudStageCache");
        assert_eq!(normalize_cache_root(r"  C:\Cache  "), r"C:\Cache");
    }

    #[test]
    fn small_upload_parallel_defaults_to_4_and_accepts_1_to_16() {
        let base = temp_dir("small_parallel");
        let lib = base.join("lib");
        let cache = base.join("cache");
        fs::create_dir_all(&lib).unwrap();
        fs::create_dir_all(&cache).unwrap();

        let mut cfg = Config::new(lib.display().to_string(), cache.display().to_string());
        assert_eq!(cfg.upload_parallel_small, 4);
        validate_config(&cfg).unwrap();

        cfg.upload_parallel_small = 1;
        validate_config(&cfg).unwrap();
        cfg.upload_parallel_small = 16;
        validate_config(&cfg).unwrap();

        cfg.upload_parallel_small = 0;
        assert!(validate_config(&cfg).is_err());
        cfg.upload_parallel_small = 17;
        assert!(validate_config(&cfg).is_err());
        fs::remove_dir_all(&base).unwrap();
    }
}



