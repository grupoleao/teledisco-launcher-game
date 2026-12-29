//! Log de tempos das fases de cópia em `<cache_root>\cloudstage.log`.
//!
//! Cada linha registra o início (ms desde a época Unix) e a duração (ms) de uma fase,
//! com o id do jogo: `<inicio_ms> jogo=<id> fase=<fase> duracao_ms=<ms>`.
//! Falhas de escrita no log nunca mudam o comportamento da operação.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Nome do arquivo de log (dentro do `cache_root`).
pub const LOG_FILE: &str = "cloudstage.log";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Caminho do log: `<cache_root>\cloudstage.log`.
pub fn log_path(cache_root: &Path) -> PathBuf {
    cache_root.join(LOG_FILE)
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_whitespace() { '_' } else { c })
        .collect()
}

/// Acrescenta uma linha de fase: `<inicio_ms> jogo=<id> fase=<fase> duracao_ms=<ms>`.
///
/// Nunca propaga erro: o log não pode mudar o comportamento da operação.
pub fn log_phase_ms(
    cache_root: &Path,
    game_id: &str,
    phase: &str,
    start_ms: u64,
    duration_ms: u128,
) {
    let line = format!(
        "{} jogo={} fase={} duracao_ms={}\n",
        start_ms,
        sanitize(game_id),
        phase,
        duration_ms
    );
    if std::fs::create_dir_all(cache_root).is_err() {
        return;
    }
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path(cache_root))
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Acrescenta uma linha de conferência/exclusão: somente o nome do jogo e as contagens.
///
/// Nunca grava caminho completo da origem nem token. Nunca propaga erro.
pub fn log_verify_counts(
    cache_root: &Path,
    game_name: &str,
    checked: usize,
    deleted: usize,
    kept: usize,
) {
    let line = format!(
        "{} jogo={} conferidos={} apagados={} mantidos={}\n",
        now_ms(),
        sanitize(game_name),
        checked,
        deleted,
        kept
    );
    if std::fs::create_dir_all(cache_root).is_err() {
        return;
    }
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path(cache_root))
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Mede uma fase e grava a linha ao sair do escopo (inclusive em erro/cancelamento).
pub struct PhaseTimer {
    cache_root: PathBuf,
    game_id: String,
    phase: &'static str,
    start_ms: u64,
    started: Instant,
}

impl PhaseTimer {
    /// Começa a medir a fase informada (`"varredura"`, `"espaco_livre"`, `"plano_limpeza"`,
    /// `"copia"`, `"verificacao"` ou `"gravacao_estado"`).
    pub fn start(cache_root: &Path, game_id: &str, phase: &'static str) -> Self {
        PhaseTimer {
            cache_root: cache_root.to_path_buf(),
            game_id: game_id.to_string(),
            phase,
            start_ms: now_ms(),
            started: Instant::now(),
        }
    }
}

impl Drop for PhaseTimer {
    fn drop(&mut self) {
        log_phase_ms(
            &self.cache_root,
            &self.game_id,
            self.phase,
            self.start_ms,
            self.started.elapsed().as_millis(),
        );
    }
}

/// Acumula várias gravações de estado numa única linha de fase (`gravacao_estado`).
pub struct PhaseAccum {
    cache_root: PathBuf,
    game_id: String,
    phase: &'static str,
    start_ms: Option<u64>,
    total_ms: u128,
}

impl PhaseAccum {
    /// Prepara o acumulador; a fase "começa" na primeira chamada de `add`.
    pub fn start(cache_root: &Path, game_id: &str, phase: &'static str) -> Self {
        PhaseAccum {
            cache_root: cache_root.to_path_buf(),
            game_id: game_id.to_string(),
            phase,
            start_ms: None,
            total_ms: 0,
        }
    }

    /// Soma o tempo de uma gravação de estado (ou de uma limpeza do registro).
    pub fn add(&mut self, elapsed: Duration) {
        let ms = elapsed.as_millis();
        if self.start_ms.is_none() {
            self.start_ms = Some(now_ms().saturating_sub(ms as u64));
        }
        self.total_ms = self.total_ms.saturating_add(ms);
    }
}

impl Drop for PhaseAccum {
    fn drop(&mut self) {
        if let Some(start_ms) = self.start_ms {
            log_phase_ms(
                &self.cache_root,
                &self.game_id,
                self.phase,
                start_ms,
                self.total_ms,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "cloudstage_perf_test_{}_{}_{}",
            tag,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn writes_one_line_per_phase_with_game_id() {
        let base = temp_dir("line");
        {
            let _t = PhaseTimer::start(&base, "jogo-a", "copia");
        }
        {
            let mut acc = PhaseAccum::start(&base, "jogo-a", "gravacao_estado");
            acc.add(Duration::from_millis(3));
            acc.add(Duration::from_millis(4));
        }
        let content = std::fs::read_to_string(log_path(&base)).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2, "uma linha por fase: {:?}", lines);
        assert!(lines[0].contains("jogo=jogo-a"));
        assert!(lines[0].contains("fase=copia"));
        assert!(lines[0].contains("duracao_ms="));
        assert!(lines[1].contains("fase=gravacao_estado"));
        assert!(lines[1].ends_with("duracao_ms=7"), "linha: {}", lines[1]);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn log_path_is_inside_cache_root() {
        let base = temp_dir("path");
        assert_eq!(log_path(&base), base.join("cloudstage.log"));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn verify_counts_log_only_has_game_and_counts() {
        let base = temp_dir("verify_log");
        log_verify_counts(&base, "Jogo Legal", 10, 8, 2);
        let content = std::fs::read_to_string(log_path(&base)).unwrap();
        assert!(content.contains("jogo=Jogo_Legal"), "{}", content);
        assert!(content.contains("conferidos=10"), "{}", content);
        assert!(content.contains("apagados=8"), "{}", content);
        assert!(content.contains("mantidos=2"), "{}", content);
        assert!(!content.contains("C:\\"), "não pode conter caminho: {}", content);
        assert!(!content.contains("token"), "{}", content);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
