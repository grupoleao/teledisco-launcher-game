//! Histórico de cópias (`transfer_history.json`, ao lado do `config.json`) e estimativas.
//!
//! Só entram cópias concluídas, sem falha e sem cancelamento, com pelo menos 50 MB
//! realmente copiados (sem contar os arquivos pulados). O arquivo guarda as últimas 50.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Nome do arquivo de histórico (ao lado do `config.json`).
pub const HISTORY_FILE: &str = "transfer_history.json";
/// Máximo de entradas guardadas.
pub const HISTORY_LIMIT: usize = 50;
/// Cópia só entra no histórico com pelo menos 50 MB realmente copiados.
pub const MIN_RECORD_BYTES: u64 = 50 * 1024 * 1024;
/// Quantas cópias recentes do mesmo tipo entram na estimativa.
pub const ESTIMATE_SAMPLES: usize = 10;
/// Faixa da estimativa: -30% a +30%.
pub const ESTIMATE_SPREAD: f64 = 0.30;
/// Texto quando ainda não há histórico para estimar.
pub const NO_ESTIMATE_TEXT: &str = "sem estimativa ainda";

/// Tipo de cópia registrada no histórico.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyKind {
    Stage,
    Preload,
    Upload,
}

impl CopyKind {
    /// Nome usado no JSON e nas consultas por tipo: `stage`, `preload` ou `upload`.
    pub fn as_str(&self) -> &'static str {
        match self {
            CopyKind::Stage => "stage",
            CopyKind::Preload => "preload",
            CopyKind::Upload => "upload",
        }
    }
}

/// Uma cópia concluída.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryEntry {
    /// Data da cópia em ms desde a época Unix.
    #[serde(default)]
    pub date_ms: u64,
    /// Data em ISO 8601 UTC (ex.: `2026-12-22T12:00:00Z`).
    #[serde(default)]
    pub date: String,
    /// `stage`, `preload` ou `upload`.
    pub kind: String,
    pub id: String,
    /// Bytes realmente copiados (sem os pulados).
    pub bytes: u64,
    /// Segundos até o primeiro byte gravado (espera inicial).
    pub wait_secs: f64,
    /// Segundos de cópia depois do primeiro byte gravado.
    pub copy_secs: f64,
}

/// Conteúdo do `transfer_history.json`.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct TransferHistory {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub entries: Vec<HistoryEntry>,
}

impl TransferHistory {
    /// Histórico vazio (versão 1).
    pub fn empty() -> Self {
        TransferHistory {
            version: 1,
            entries: Vec::new(),
        }
    }
}

/// Dados de uma cópia que podem entrar no histórico.
#[derive(Debug, Clone)]
pub struct CopyRecord {
    pub kind: CopyKind,
    pub id: String,
    pub bytes: u64,
    pub wait_secs: f64,
    pub copy_secs: f64,
    pub cancelled: bool,
    pub failed: bool,
}

impl CopyRecord {
    /// Só entra: concluída, sem falha, sem cancelamento e com pelo menos 50 MB copiados.
    pub fn is_recordable(&self) -> bool {
        !self.cancelled && !self.failed && self.bytes >= MIN_RECORD_BYTES
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Caminho do histórico: `<base_dir>\transfer_history.json` (ao lado do `config.json`).
pub fn history_path(base_dir: &Path) -> PathBuf {
    base_dir.join(HISTORY_FILE)
}

/// Carrega o histórico. Ausente ou corrompido -> vazio, sem apagar nem alterar nada no disco.
pub fn load_history(path: &Path) -> TransferHistory {
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return TransferHistory::empty(),
    };
    match serde_json::from_str::<TransferHistory>(&content) {
        Ok(mut h) => {
            if h.version == 0 {
                h.version = 1;
            }
            h
        }
        Err(_) => TransferHistory::empty(),
    }
}

/// Salva o histórico de forma atômica (`.tmp` + rename).
pub fn save_history(path: &Path, history: &TransferHistory) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let json = serde_json::to_string_pretty(history)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, json.as_bytes())?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Registra uma cópia concluída (se passar nas regras) e mantém as últimas 50.
/// Devolve `true` quando a entrada foi gravada.
pub fn record_copy(path: &Path, rec: &CopyRecord) -> bool {
    if !rec.is_recordable() {
        return false;
    }
    let mut history = load_history(path);
    let date_ms = now_ms();
    history.entries.push(HistoryEntry {
        date_ms,
        date: iso8601_utc(date_ms),
        kind: rec.kind.as_str().to_string(),
        id: rec.id.clone(),
        bytes: rec.bytes,
        wait_secs: if rec.wait_secs.is_finite() {
            rec.wait_secs.max(0.0)
        } else {
            0.0
        },
        copy_secs: if rec.copy_secs.is_finite() {
            rec.copy_secs.max(0.0)
        } else {
            0.0
        },
    });
    let len = history.entries.len();
    if len > HISTORY_LIMIT {
        let start = len - HISTORY_LIMIT;
        history.entries.drain(0..start);
    }
    history.version = 1;
    save_history(path, &history).is_ok()
}

/// Estimativa de tempo para uma cópia.
#[derive(Debug, Clone, PartialEq)]
pub struct CopyEstimate {
    pub samples: usize,
    pub wait_secs: f64,
    pub bytes_per_sec: f64,
    pub total_secs: f64,
    pub low_secs: f64,
    pub high_secs: f64,
}

/// Últimas `n` entradas do tipo informado (na ordem do arquivo).
pub fn recent_of_kind<'a>(
    history: &'a TransferHistory,
    kind: &str,
    n: usize,
) -> Vec<&'a HistoryEntry> {
    let mut out: Vec<&HistoryEntry> = history.entries.iter().filter(|e| e.kind == kind).collect();
    if out.len() > n {
        let start = out.len() - n;
        out.drain(0..start);
    }
    out
}

/// Mediana de uma lista de valores (média dos dois centrais quando a quantidade é par).
pub fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = values.len();
    if n % 2 == 1 {
        Some(values[n / 2])
    } else {
        Some((values[n / 2 - 1] + values[n / 2]) / 2.0)
    }
}

/// Estimativa para uma cópia:
/// espera = mediana das esperas iniciais das últimas 10 cópias do mesmo tipo;
/// velocidade = soma dos bytes ÷ soma dos segundos de cópia dessas 10;
/// tempo = espera + bytes que faltam ÷ velocidade, com faixa de -30% a +30%.
pub fn estimate(history: &TransferHistory, kind: &str, remaining_bytes: u64) -> Option<CopyEstimate> {
    let samples = recent_of_kind(history, kind, ESTIMATE_SAMPLES);
    if samples.is_empty() {
        return None;
    }
    let mut waits: Vec<f64> = samples.iter().map(|e| e.wait_secs.max(0.0)).collect();
    let wait = median(&mut waits)?;
    let total_bytes: u128 = samples.iter().map(|e| e.bytes as u128).sum();
    let total_copy: f64 = samples.iter().map(|e| e.copy_secs.max(0.0)).sum();
    if total_bytes == 0 || !(total_copy > 0.0) {
        return None;
    }
    let speed = total_bytes as f64 / total_copy;
    let total = wait + remaining_bytes as f64 / speed;
    Some(CopyEstimate {
        samples: samples.len(),
        wait_secs: wait,
        bytes_per_sec: speed,
        total_secs: total,
        low_secs: total * (1.0 - ESTIMATE_SPREAD),
        high_secs: total * (1.0 + ESTIMATE_SPREAD),
    })
}

/// Faixa arredondada: "de 40 a 70 min" (ou "de 25s a 45s" quando passa de um minuto).
pub fn format_range(low_secs: f64, high_secs: f64) -> String {
    let low = if low_secs.is_finite() {
        low_secs.max(0.0)
    } else {
        0.0
    };
    let high = if high_secs.is_finite() {
        high_secs.max(low)
    } else {
        low
    };
    if high < 60.0 {
        let l = low.round() as u64;
        let h = (high.round() as u64).max(l);
        return format!("de {}s a {}s", l, h);
    }
    let l = ((low / 60.0).round() as u64).max(1);
    let h = ((high / 60.0).round() as u64).max(l);
    format!("de {} a {} min", l, h)
}

/// Texto da estimativa ("de 40 a 70 min") ou "sem estimativa ainda".
pub fn estimate_text(history: &TransferHistory, kind: &str, remaining_bytes: u64) -> String {
    match estimate(history, kind, remaining_bytes) {
        Some(est) => format_range(est.low_secs, est.high_secs),
        None => NO_ESTIMATE_TEXT.to_string(),
    }
}

/// "4m51s" (também "45s", "4min" e "1h 5min").
pub fn format_span(secs: f64) -> String {
    let s = if secs.is_finite() && secs > 0.0 {
        secs.round() as u64
    } else {
        0
    };
    if s < 60 {
        return format!("{}s", s);
    }
    if s < 3600 {
        let m = s / 60;
        let r = s % 60;
        return if r == 0 {
            format!("{}min", m)
        } else {
            format!("{}m{}s", m, r)
        };
    }
    let h = s / 3600;
    let m = (s % 3600) / 60;
    format!("{}h {}min", h, m)
}

/// "4,5 MB/s" (vírgula decimal).
pub fn format_mb_per_s(bytes_per_sec: f64) -> String {
    let mb = if bytes_per_sec.is_finite() && bytes_per_sec > 0.0 {
        bytes_per_sec / (1024.0 * 1024.0)
    } else {
        0.0
    };
    format!("{:.1} MB/s", mb).replace('.', ",")
}

/// "Última cópia: 4m51s, 4,5 MB/s" para o jogo; `None` quando não há cópia no histórico.
pub fn last_copy_text(history: &TransferHistory, id: &str) -> Option<String> {
    let entry = history.entries.iter().rev().find(|e| e.id == id)?;
    let total = entry.wait_secs.max(0.0) + entry.copy_secs.max(0.0);
    let speed = if entry.copy_secs > 0.0 {
        entry.bytes as f64 / entry.copy_secs
    } else {
        0.0
    };
    Some(format!(
        "Última cópia: {}, {}",
        format_span(total),
        format_mb_per_s(speed)
    ))
}

/// Data em ISO 8601 UTC a partir de milissegundos desde a época Unix.
pub fn iso8601_utc(ms: u64) -> String {
    let secs = ms / 1000;
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Converte dias desde 1970-01-01 em (ano, mês, dia) do calendário gregoriano.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719468;
    let era = (if z >= 0 { z } else { z - 146096 }) / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Rótulo da unidade do `library_root` (ex.: `T:`), usado no texto das Configurações.
pub fn drive_label(library_root: &str) -> String {
    let trimmed = library_root.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() >= 2 && chars[1] == ':' && chars[0].is_ascii_alphabetic() {
        return format!("{}:", chars[0].to_ascii_uppercase());
    }
    trimmed.to_string()
}

/// Resumo do histórico (usado em Configurações).
#[derive(Debug, Clone, PartialEq)]
pub struct HistorySummary {
    pub copies: usize,
    pub avg_mb_per_s: f64,
}

/// Velocidade média do histórico todo e quantidade de cópias registradas.
pub fn summary(history: &TransferHistory) -> HistorySummary {
    let copies = history.entries.len();
    let total_bytes: u128 = history.entries.iter().map(|e| e.bytes as u128).sum();
    let total_copy: f64 = history.entries.iter().map(|e| e.copy_secs.max(0.0)).sum();
    let avg = if total_copy > 0.0 {
        total_bytes as f64 / total_copy / (1024.0 * 1024.0)
    } else {
        0.0
    };
    HistorySummary {
        copies,
        avg_mb_per_s: avg,
    }
}

/// "Velocidade média do T:: 4,5 MB/s (12 cópias)".
pub fn settings_text(history: &TransferHistory, drive: &str) -> String {
    let s = summary(history);
    if s.copies == 0 {
        return format!("Velocidade média do {}: sem cópias ainda", drive);
    }
    let speed = format!("{:.1}", s.avg_mb_per_s).replace('.', ",");
    format!(
        "Velocidade média do {}: {} MB/s ({} cópias)",
        drive, speed, s.copies
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1024 * 1024;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "cloudstage_history_test_{}_{}_{}",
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

    fn hist_entry(id: &str, kind: &str, bytes: u64, wait_secs: f64, copy_secs: f64) -> HistoryEntry {
        HistoryEntry {
            date_ms: 1_700_000_000_000,
            date: iso8601_utc(1_700_000_000_000),
            kind: kind.to_string(),
            id: id.to_string(),
            bytes,
            wait_secs,
            copy_secs,
        }
    }

    fn record(kind: CopyKind, id: &str, bytes: u64) -> CopyRecord {
        CopyRecord {
            kind,
            id: id.to_string(),
            bytes,
            wait_secs: 2.0,
            copy_secs: 8.0,
            cancelled: false,
            failed: false,
        }
    }

    #[test]
    fn record_ignores_failed_cancelled_and_small_copies() {
        let base = temp_dir("ignore");
        let path = history_path(&base);

        // falha
        let mut failed = record(CopyKind::Stage, "jogo-a", 200 * MB);
        failed.failed = true;
        assert!(!record_copy(&path, &failed));

        // cancelada
        let mut cancelled = record(CopyKind::Stage, "jogo-a", 200 * MB);
        cancelled.cancelled = true;
        assert!(!record_copy(&path, &cancelled));

        // menos de 50 MB
        assert!(!record_copy(&path, &record(CopyKind::Stage, "jogo-a", MIN_RECORD_BYTES - 1)));
        assert!(!path.exists(), "cópia ignorada não pode criar/gravar o arquivo");
        assert!(load_history(&path).entries.is_empty());

        // completa com exatamente 50 MB entra
        assert!(record_copy(&path, &record(CopyKind::Preload, "jogo-b", MIN_RECORD_BYTES)));
        let h = load_history(&path);
        assert_eq!(h.entries.len(), 1);
        assert_eq!(h.entries[0].kind, "preload");
        assert_eq!(h.entries[0].id, "jogo-b");
        assert_eq!(h.entries[0].bytes, MIN_RECORD_BYTES);
        assert!(h.entries[0].date_ms > 0);
        assert!(h.entries[0].date.ends_with('Z'));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn estimate_uses_median_wait_and_summed_speed() {
        // Duas cópias do tipo preload: esperas 30 e 50 (mediana 40); 500 MB em 50 s cada
        // (total 1000 MB em 100 s = 10 MB/s).
        let h = TransferHistory {
            version: 1,
            entries: vec![
                hist_entry("a", "preload", 500 * MB, 30.0, 50.0),
                hist_entry("b", "preload", 500 * MB, 50.0, 50.0),
            ],
        };
        let remaining = 29_600 * MB; // 2960 s a 10 MB/s
        let est = estimate(&h, "preload", remaining).expect("deve estimar");
        assert_eq!(est.samples, 2);
        assert!((est.wait_secs - 40.0).abs() < 1e-9, "espera={}", est.wait_secs);
        assert!(
            (est.bytes_per_sec - 10.0 * MB as f64).abs() < 1.0,
            "velocidade={}",
            est.bytes_per_sec
        );
        // tempo = 40 + 2960 = 3000 s; faixa 2100 s (35 min) a 3900 s (65 min)
        assert!((est.total_secs - 3000.0).abs() < 1e-6, "total={}", est.total_secs);
        assert!((est.low_secs - 2100.0).abs() < 1e-6, "low={}", est.low_secs);
        assert!((est.high_secs - 3900.0).abs() < 1e-6, "high={}", est.high_secs);
        assert_eq!(estimate_text(&h, "preload", remaining), "de 35 a 65 min");
    }

    #[test]
    fn estimate_uses_only_last_10_of_same_kind() {
        let mut entries = Vec::new();
        // Uma cópia antiga e lenta que deve ficar fora das últimas 10.
        entries.push(hist_entry("old", "stage", 100 * MB, 500.0, 1000.0));
        for _ in 0..10 {
            entries.push(hist_entry("x", "stage", 100 * MB, 10.0, 10.0));
        }
        // Cópia de outro tipo não entra na conta do stage.
        entries.push(hist_entry("y", "upload", 999 * MB, 999.0, 1.0));
        let h = TransferHistory {
            version: 1,
            entries,
        };
        let est = estimate(&h, "stage", 100 * MB).expect("deve estimar");
        assert_eq!(est.samples, ESTIMATE_SAMPLES);
        assert!((est.wait_secs - 10.0).abs() < 1e-9, "espera={}", est.wait_secs);
        // 10 MB/s → 100 MB em 10 s; tempo = 10 + 10 = 20 s
        assert!((est.total_secs - 20.0).abs() < 1e-6, "total={}", est.total_secs);
    }

    #[test]
    fn no_history_means_no_estimate() {
        let empty = TransferHistory::empty();
        assert!(estimate(&empty, "stage", 1000 * MB).is_none());
        assert_eq!(estimate_text(&empty, "stage", 1000 * MB), "sem estimativa ainda");
        assert_eq!(last_copy_text(&empty, "jogo-a"), None);

        // Só upload no histórico não gera estimativa para o stage.
        let only_upload = TransferHistory {
            version: 1,
            entries: vec![hist_entry("a", "upload", 200 * MB, 5.0, 20.0)],
        };
        assert!(estimate(&only_upload, "stage", 1000 * MB).is_none());
        assert_eq!(estimate_text(&only_upload, "stage", 1000 * MB), "sem estimativa ainda");
    }

    #[test]
    fn history_keeps_only_the_last_50() {
        let base = temp_dir("limit");
        let path = history_path(&base);
        for i in 0..55u32 {
            let rec = record(CopyKind::Stage, &format!("jogo-{}", i), MIN_RECORD_BYTES);
            assert!(record_copy(&path, &rec));
        }
        let h = load_history(&path);
        assert_eq!(h.entries.len(), HISTORY_LIMIT);
        assert_eq!(h.entries.first().unwrap().id, "jogo-5");
        assert_eq!(h.entries.last().unwrap().id, "jogo-54");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn corrupted_history_restarts_empty_without_deleting_anything() {
        let base = temp_dir("corrupt");
        let path = history_path(&base);
        fs::write(&path, b"{ isto nao e json").unwrap();
        // Arquivos vizinhos não podem ser tocados.
        let neighbor = base.join("config.json");
        fs::write(&neighbor, b"{\"version\":1}").unwrap();

        let h = load_history(&path);
        assert!(h.entries.is_empty(), "corrompido deve recomeçar vazio");
        assert!(path.exists(), "o arquivo corrompido não pode ser apagado ao carregar");
        assert_eq!(fs::read(&path).unwrap(), b"{ isto nao e json");
        assert!(neighbor.exists());
        // Nada gravado ao apenas carregar.
        assert_eq!(estimate_text(&h, "stage", 100 * MB), NO_ESTIMATE_TEXT);

        // Uma cópia nova regrava o histórico a partir do vazio (e mantém os vizinhos).
        assert!(record_copy(&path, &record(CopyKind::Upload, "jogo-a", MIN_RECORD_BYTES)));
        let h2 = load_history(&path);
        assert_eq!(h2.entries.len(), 1);
        assert_eq!(h2.entries[0].id, "jogo-a");
        assert!(neighbor.exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn formatting_examples_and_range_rounding() {
        assert_eq!(format_span(291.0), "4m51s");
        assert_eq!(format_span(45.0), "45s");
        assert_eq!(format_span(120.0), "2min");
        assert_eq!(format_span(3900.0), "1h 5min");
        assert_eq!(format_mb_per_s(4.5 * MB as f64), "4,5 MB/s");
        // faixa: 2128 s = 35,47 min -> 35; 3952 s = 65,87 min -> 66
        assert_eq!(format_range(2128.0, 3952.0), "de 35 a 66 min");
        assert_eq!(format_range(2100.0, 3900.0), "de 35 a 65 min");
        assert_eq!(format_range(25.0, 45.0), "de 25s a 45s");
        assert_eq!(median(&mut []), None);
        assert_eq!(median(&mut [3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&mut [4.0, 1.0]), Some(2.5));
    }

    #[test]
    fn iso8601_dates() {
        assert_eq!(iso8601_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601_utc(951_868_800_000), "2000-03-01T00:00:00Z");
    }

    #[test]
    fn last_copy_and_settings_text() {
        let h = TransferHistory {
            version: 1,
            entries: vec![hist_entry("jogo-a", "stage", 1_373_110_272, 0.0, 291.0)],
        };
        // 291 s = "4m51s"; 1373110272 B / 291 s = 4718592 B/s = 4,5 MB/s
        let text = last_copy_text(&h, "jogo-a").expect("deve ter última cópia");
        assert!(text.starts_with("Última cópia: 4m51s, 4,5 MB/s"), "texto={}", text);
        assert_eq!(last_copy_text(&h, "outro"), None);

        let h2 = TransferHistory {
            version: 1,
            entries: vec![
                hist_entry("a", "stage", 100 * MB, 1.0, 10.0),
                hist_entry("b", "preload", 100 * MB, 1.0, 10.0),
            ],
        };
        assert_eq!(
            settings_text(&h2, "T:"),
            "Velocidade média do T:: 10,0 MB/s (2 cópias)"
        );
        assert_eq!(
            settings_text(&TransferHistory::empty(), "T:"),
            "Velocidade média do T:: sem cópias ainda"
        );
        assert_eq!(drive_label("T:\\Jogos"), "T:");
        assert_eq!(drive_label("t:\\"), "T:");
    }
}



