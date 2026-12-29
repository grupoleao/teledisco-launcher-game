//! Cliente WebDAV local do TeleDisco e envio direto por HTTP (`send_game`).
//!
//! Nunca grava token em disco, log ou mensagens de erro. Nunca usa `DELETE`.
//! Downloads (`stage_in`/`preload`) continuam usando a unidade montada; envios
//! passam exclusivamente por este cliente HTTP em `127.0.0.1` / `localhost`.

use crate::perf_log::log_phase_ms;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const READ_BLOCK_SIZE: usize = 1024 * 1024;
const STALL_TIMEOUT: Duration = Duration::from_secs(120);
const DEFAULT_RETRY_DELAY: Duration = Duration::from_secs(10);
const MAX_ATTEMPTS_PER_FILE: usize = 3;
const TELE_WAIT_INTERVAL: Duration = Duration::from_secs(15);
const TELE_WAIT_MAX: Duration = Duration::from_secs(10 * 60);

/// Credenciais WebDAV descobertas do `rclone.exe` (mantidas apenas em memória).
#[derive(Clone)]
pub struct WebDavCreds {
    pub base_url: String,
    token: String,
}

impl WebDavCreds {
    pub fn new(base_url: String, token: String) -> Result<Self, String> {
        let valid_url = validate_local_webdav_url(&base_url)?;
        Ok(Self {
            base_url: valid_url,
            token,
        })
    }

    /// Mascara qualquer ocorrência do token em mensagens de texto.
    pub fn redact(&self, text: &str) -> String {
        redact_token(text, &self.token)
    }
}

impl fmt::Debug for WebDavCreds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebDavCreds")
            .field("base_url", &self.base_url)
            .field("token", &"***")
            .finish()
    }
}

/// Mascara qualquer ocorrência de `token` com `***`.
pub fn redact_token(text: &str, token: &str) -> String {
    if token.is_empty() {
        return text.to_string();
    }
    text.replace(token, "***")
}

/// Valida que a URL WebDAV aponta estritamente para `127.0.0.1` ou `localhost` em HTTP.
pub fn validate_local_webdav_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| format!("URL WebDAV inválida (esperado http://): {}", trimmed))?;
    let host_port = rest.split('/').next().unwrap_or("");
    let host = host_port.split(':').next().unwrap_or("");
    if !host.eq_ignore_ascii_case("127.0.0.1") && !host.eq_ignore_ascii_case("localhost") {
        return Err(format!(
            "host WebDAV recusado por segurança (apenas 127.0.0.1 ou localhost): {}",
            host
        ));
    }
    if let Some(port_str) = host_port.split(':').nth(1) {
        if port_str.is_empty() || port_str.parse::<u16>().is_err() {
            return Err(format!("porta WebDAV inválida na URL: {}", trimmed));
        }
    }
    Ok(trimmed.to_string())
}

/// Extrai `--webdav-url` e `--webdav-bearer-token` de uma linha de comando do `rclone.exe`,
/// suportando valores com ou sem aspas e `--flag=valor` ou `--flag valor`.
pub fn parse_rclone_cmdline(cmdline: &str) -> Option<(String, String)> {
    let tokens = split_cmdline_tokens(cmdline);
    let mut url: Option<String> = None;
    let mut token: Option<String> = None;

    let mut i = 0;
    while i < tokens.len() {
        let tok = &tokens[i];
        if let Some(val) = tok.strip_prefix("--webdav-url=") {
            url = Some(val.to_string());
        } else if tok == "--webdav-url" && i + 1 < tokens.len() {
            url = Some(tokens[i + 1].clone());
            i += 1;
        } else if let Some(val) = tok.strip_prefix("--webdav-bearer-token=") {
            token = Some(val.to_string());
        } else if tok == "--webdav-bearer-token" && i + 1 < tokens.len() {
            token = Some(tokens[i + 1].clone());
            i += 1;
        }
        i += 1;
    }

    match (url, token) {
        (Some(u), Some(t)) if !u.trim().is_empty() && !t.trim().is_empty() => Some((u, t)),
        _ => None,
    }
}

fn split_cmdline_tokens(cmdline: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut has_token = false;

    for c in cmdline.chars() {
        match quote {
            Some(q) if c == q => {
                quote = None;
            }
            Some(_) => {
                cur.push(c);
                has_token = true;
            }
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                has_token = true;
            }
            None if c.is_whitespace() => {
                if has_token {
                    out.push(std::mem::take(&mut cur));
                    has_token = false;
                }
            }
            None => {
                cur.push(c);
                has_token = true;
            }
        }
    }
    if has_token {
        out.push(cur);
    }
    out
}

/// Descobre porta e token do `rclone.exe` em execução via PowerShell oculto (`CREATE_NO_WINDOW`).
pub fn discover_teledisco_webdav() -> Result<WebDavCreds, String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let output = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Get-CimInstance Win32_Process -Filter \"Name='rclone.exe'\" | Select-Object -ExpandProperty CommandLine",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("não foi possível consultar rclone.exe: {}", e))?;

        if !output.status.success() {
            return Err("TeleDisco não encontrado em execução (rclone.exe ausente)".to_string());
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            if let Some((url, token)) = parse_rclone_cmdline(line) {
                return WebDavCreds::new(url, token);
            }
        }
        Err("TeleDisco indisponível: servidor WebDAV do rclone.exe não encontrado".to_string())
    }
    #[cfg(not(windows))]
    {
        Err("Descoberta automática do TeleDisco só funciona no Windows".to_string())
    }
}

/// Codifica um segmento de caminho em percent-encoding UTF-8 (RFC 3986 unreserved).
pub fn percent_encode_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for &b in seg.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(hex_upper((b >> 4) & 0x0f));
            out.push(hex_upper(b & 0x0f));
        }
    }
    out
}

fn hex_upper(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        10..=15 => (b'A' + (n - 10)) as char,
        _ => '0',
    }
}

/// Decodifica percent-encoding UTF-8 de um segmento ou href.
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Converte `library_root` (ex.: `T:\Jogos`) + caminho relativo em caminho WebDAV (`/Jogos/...`),
/// removendo letra de unidade, trocando `\` por `/` e aplicando percent-encoding UTF-8 por segmento.
pub fn map_library_path_to_webdav(library_root: &Path, rel: &Path) -> Result<String, String> {
    let mut segments = Vec::new();
    for base in [library_root, rel] {
        for comp in base.components() {
            match comp {
                Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
                Component::ParentDir => {
                    return Err("caminho relativo inválido ('..') para WebDAV".to_string());
                }
                Component::Normal(s) => {
                    let s_str = s.to_string_lossy();
                    if !s_str.is_empty() {
                        segments.push(percent_encode_segment(&s_str));
                    }
                }
            }
        }
    }
    if segments.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(format!("/{}", segments.join("/")))
    }
}

/// Junta `base_url` e `dav_path` garantindo exatamente uma barra entre eles.
pub fn webdav_url_for(base_url: &str, dav_path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let path = if dav_path.starts_with('/') {
        dav_path.to_string()
    } else {
        format!("/{}", dav_path)
    };
    format!("{}{}", base, path)
}

/// Entrada listada via `PROPFIND Depth: 1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub last_modified: Option<SystemTime>,
}

type DiscoverFn = Arc<dyn Fn() -> Result<WebDavCreds, String> + Send + Sync>;

/// Cliente HTTP WebDAV local do TeleDisco, com redescoberta automática em 401/recusa de conexão.
pub struct CloudHttpClient {
    creds: Mutex<Option<WebDavCreds>>,
    agent: ureq::Agent,
    discover: DiscoverFn,
}

impl CloudHttpClient {
    /// Cria cliente usando a descoberta padrão (`powershell` / `rclone.exe`).
    pub fn new() -> Self {
        Self::new_with_discovery(Arc::new(discover_teledisco_webdav))
    }

    /// Cria cliente com provedor de credenciais injetável (para testes).
    pub fn new_with_discovery(discover: DiscoverFn) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(15))
            .timeout_read(STALL_TIMEOUT)
            .timeout_write(STALL_TIMEOUT)
            .build();
        Self {
            creds: Mutex::new(None),
            agent,
            discover,
        }
    }

    fn current_creds(&self) -> Result<WebDavCreds, String> {
        let mut guard = self
            .creds
            .lock()
            .map_err(|_| "erro interno de lock nas credenciais WebDAV".to_string())?;
        if let Some(c) = guard.as_ref() {
            return Ok(c.clone());
        }
        let fresh = (self.discover)()?;
        *guard = Some(fresh.clone());
        Ok(fresh)
    }

    fn rediscover(&self) -> Result<WebDavCreds, String> {
        let fresh = (self.discover)()?;
        let mut guard = self
            .creds
            .lock()
            .map_err(|_| "erro interno de lock nas credenciais WebDAV".to_string())?;
        *guard = Some(fresh.clone());
        Ok(fresh)
    }

    fn exec_with_rediscover<T, F>(&self, mut op: F) -> Result<T, WebDavCallError>
    where
        F: FnMut(&WebDavCreds, &ureq::Agent) -> Result<T, WebDavCallError>,
    {
        let creds = self
            .current_creds()
            .map_err(WebDavCallError::Unavailable)?;
        match op(&creds, &self.agent) {
            Ok(v) => Ok(v),
            Err(err) if err.should_rediscover() => {
                let fresh = self
                    .rediscover()
                    .map_err(WebDavCallError::Unavailable)?;
                op(&fresh, &self.agent)
            }
            Err(err) => Err(err),
        }
    }

    /// Verifica se o servidor WebDAV responde e valida o `library_root` com `PROPFIND Depth: 0`.
    pub fn check_library_available(&self, library_root: &Path) -> Result<(), String> {
        let dav_path = map_library_path_to_webdav(library_root, Path::new(""))?;
        match self.propfind_depth0(&dav_path) {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!(
                "pasta da biblioteca não encontrada no TeleDisco WebDAV ({})",
                dav_path
            )),
            Err(e) => Err(e),
        }
    }

    /// `PROPFIND` com `Depth: 0`. Retorna `Ok(true)` em 207/200, `Ok(false)` em 404.
    pub fn propfind_depth0(&self, dav_path: &str) -> Result<bool, String> {
        self.exec_with_rediscover(|creds, agent| {
            let url = webdav_url_for(&creds.base_url, dav_path);
            let resp = agent
                .request("PROPFIND", &url)
                .set("Authorization", &format!("Bearer {}", creds.token))
                .set("Depth", "0")
                .call();
            match resp {
                Ok(r) => {
                    let st = r.status();
                    if st == 207 || st == 200 || st == 204 {
                        Ok(true)
                    } else {
                        Err(WebDavCallError::Other(format!(
                            "PROPFIND {} retornou HTTP {}",
                            dav_path, st
                        )))
                    }
                }
                Err(ureq::Error::Status(404, _)) => Ok(false),
                Err(ureq::Error::Status(401, _)) => Err(WebDavCallError::Unauthorized),
                Err(ureq::Error::Status(code, _)) => Err(WebDavCallError::Other(format!(
                    "PROPFIND {} retornou HTTP {}",
                    dav_path, code
                ))),
                Err(ureq::Error::Transport(t)) => {
                    Err(WebDavCallError::Transport(creds.redact(&t.to_string())))
                }
            }
        })
        .map_err(|e| e.into_message())
    }

    /// `PROPFIND` com `Depth: 1` listando os filhos imediatos de `dav_path`.
    pub fn propfind_depth1(&self, dav_path: &str) -> Result<Vec<RemoteEntry>, String> {
        self.exec_with_rediscover(|creds, agent| {
            let url = webdav_url_for(&creds.base_url, dav_path);
            let resp = agent
                .request("PROPFIND", &url)
                .set("Authorization", &format!("Bearer {}", creds.token))
                .set("Depth", "1")
                .call();
            match resp {
                Ok(r) => {
                    let st = r.status();
                    if st != 207 && st != 200 {
                        return Err(WebDavCallError::Other(format!(
                            "PROPFIND {} retornou HTTP {}",
                            dav_path, st
                        )));
                    }
                    let body = r
                        .into_string()
                        .map_err(|e| WebDavCallError::Other(format!("erro lendo XML: {}", e)))?;
                    Ok(parse_propfind_xml(&body, dav_path))
                }
                Err(ureq::Error::Status(404, _)) => Err(WebDavCallError::Other(format!(
                    "pasta remota não encontrada: {}",
                    dav_path
                ))),
                Err(ureq::Error::Status(401, _)) => Err(WebDavCallError::Unauthorized),
                Err(ureq::Error::Status(code, _)) => Err(WebDavCallError::Other(format!(
                    "PROPFIND {} retornou HTTP {}",
                    dav_path, code
                ))),
                Err(ureq::Error::Transport(t)) => {
                    Err(WebDavCallError::Transport(creds.redact(&t.to_string())))
                }
            }
        })
        .map_err(|e| e.into_message())
    }

    /// `MKCOL` em `dav_path`. Aceita 200/201/204/405 (já existe).
    pub fn mkcol(&self, dav_path: &str) -> Result<(), String> {
        self.exec_with_rediscover(|creds, agent| {
            let url = webdav_url_for(&creds.base_url, dav_path);
            let resp = agent
                .request("MKCOL", &url)
                .set("Authorization", &format!("Bearer {}", creds.token))
                .call();
            match resp {
                Ok(r) => {
                    let st = r.status();
                    if matches!(st, 200 | 201 | 204 | 405) {
                        Ok(())
                    } else {
                        Err(WebDavCallError::Other(format!(
                            "MKCOL {} retornou HTTP {}",
                            dav_path, st
                        )))
                    }
                }
                Err(ureq::Error::Status(405, _)) => Ok(()),
                Err(ureq::Error::Status(401, _)) => Err(WebDavCallError::Unauthorized),
                Err(ureq::Error::Status(code, _)) => Err(WebDavCallError::Other(format!(
                    "MKCOL {} retornou HTTP {}",
                    dav_path, code
                ))),
                Err(ureq::Error::Transport(t)) => {
                    Err(WebDavCallError::Transport(creds.redact(&t.to_string())))
                }
            }
        })
        .map_err(|e| e.into_message())
    }

    /// Garante a criação em ordem das pastas intermediárias de `rel_dir` dentro de `base_dav`.
    pub fn ensure_dirs(&self, base_dav: &str, rel_dir: &Path) -> Result<(), String> {
        let mut cur = base_dav.trim_end_matches('/').to_string();
        if !cur.is_empty() && cur != "/" {
            self.mkcol(&cur)?;
        }
        for comp in rel_dir.components() {
            if let Component::Normal(seg) = comp {
                let encoded = percent_encode_segment(&seg.to_string_lossy());
                cur = if cur.is_empty() || cur == "/" {
                    format!("/{}", encoded)
                } else {
                    format!("{}/{}", cur, encoded)
                };
                self.mkcol(&cur)?;
            }
        }
        Ok(())
    }

    /// `HEAD` em `dav_path`. Retorna `Ok(None)` em 404, `Ok(Some((size, last_modified)))` em 200.
    pub fn head(&self, dav_path: &str) -> Result<Option<(u64, Option<SystemTime>)>, String> {
        self.exec_with_rediscover(|creds, agent| {
            let url = webdav_url_for(&creds.base_url, dav_path);
            let resp = agent
                .request("HEAD", &url)
                .set("Authorization", &format!("Bearer {}", creds.token))
                .call();
            match resp {
                Ok(r) => {
                    let size = r
                        .header("Content-Length")
                        .and_then(|v| v.trim().parse::<u64>().ok())
                        .unwrap_or(0);
                    let mtime = r.header("Last-Modified").and_then(parse_http_date);
                    Ok(Some((size, mtime)))
                }
                Err(ureq::Error::Status(404, _)) => Ok(None),
                Err(ureq::Error::Status(401, _)) => Err(WebDavCallError::Unauthorized),
                Err(ureq::Error::Status(code, _)) => Err(WebDavCallError::Other(format!(
                    "HEAD {} retornou HTTP {}",
                    dav_path, code
                ))),
                Err(ureq::Error::Transport(t)) => {
                    Err(WebDavCallError::Transport(creds.redact(&t.to_string())))
                }
            }
        })
        .map_err(|e| e.into_message())
    }

    /// `GET` com `Range: bytes=start-end`. Aceita `206` (ou `200`, fatiando o corpo localmente).
    /// Usado pela conferência local x nuvem em blocos de 4 MiB.
    pub fn get_range(&self, dav_path: &str, start: u64, len: u64) -> Result<Vec<u8>, String> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = start.saturating_add(len - 1);
        self.exec_with_rediscover(|creds, agent| {
            let url = webdav_url_for(&creds.base_url, dav_path);
            let resp = agent
                .request("GET", &url)
                .set("Authorization", &format!("Bearer {}", creds.token))
                .set("Range", &format!("bytes={}-{}", start, end))
                .call();
            match resp {
                Ok(r) => {
                    let st = r.status();
                    if st != 206 && st != 200 {
                        return Err(WebDavCallError::Other(format!(
                            "GET {} retornou HTTP {}",
                            dav_path, st
                        )));
                    }
                    let mut buf = Vec::new();
                    let mut reader = r.into_reader();
                    reader.read_to_end(&mut buf).map_err(|e| {
                        WebDavCallError::Other(format!(
                            "erro lendo bloco de {}: {}",
                            dav_path, e
                        ))
                    })?;
                    if st == 200 && start > 0 {
                        let skip = start as usize;
                        if skip >= buf.len() {
                            return Ok(Vec::new());
                        }
                        let take = (len as usize).min(buf.len() - skip);
                        return Ok(buf[skip..skip + take].to_vec());
                    }
                    Ok(buf)
                }
                Err(ureq::Error::Status(404, _)) => Err(WebDavCallError::Other(format!(
                    "arquivo remoto não encontrado: {}",
                    dav_path
                ))),
                Err(ureq::Error::Status(401, _)) => Err(WebDavCallError::Unauthorized),
                Err(ureq::Error::Status(code, _)) => Err(WebDavCallError::Other(format!(
                    "GET {} retornou HTTP {}",
                    dav_path, code
                ))),
                Err(ureq::Error::Transport(t)) => {
                    Err(WebDavCallError::Transport(creds.redact(&t.to_string())))
                }
            }
        })
        .map_err(|e| e.into_message())
    }

    /// Envia `local_path` para `dav_path` via `PUT` com `Content-Length` exato (sem `set_len`,
    /// sem `seek`, sem `.part`), lendo sequencialmente em blocos de 1 MiB, e valida por `HEAD` após o envio.
    pub fn put_file(
        &self,
        dav_path: &str,
        local_path: &Path,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<u64, String> {
        self.put_file_with_stall(dav_path, local_path, cancel, STALL_TIMEOUT, on_bytes)
    }

    fn put_file_with_stall(
        &self,
        dav_path: &str,
        local_path: &Path,
        cancel: &AtomicBool,
        stall_timeout: Duration,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<u64, String> {
        let meta = fs::metadata(local_path).map_err(|e| {
            format!("não consegui ler metadados de {}: {}", local_path.display(), e)
        })?;
        let expected_size = meta.len();

        let call_res = self.exec_with_rediscover(|creds, agent| {
            let file = File::open(local_path).map_err(|e| {
                WebDavCallError::Other(format!("não consegui abrir {}: {}", local_path.display(), e))
            })?;
            let mut reader = ProgressReader {
                inner: file,
                cancel,
                stall_timeout,
                last_progress: Instant::now(),
                sent: 0,
                expected: expected_size,
                on_bytes: &mut *on_bytes,
            };
            let url = webdav_url_for(&creds.base_url, dav_path);
            let resp = agent
                .request("PUT", &url)
                .set("Authorization", &format!("Bearer {}", creds.token))
                .set("Content-Length", &expected_size.to_string())
                .send(&mut reader);

            match resp {
                Ok(r) => {
                    let st = r.status();
                    if matches!(st, 200 | 201 | 204) {
                        if reader.sent != expected_size {
                            return Err(WebDavCallError::Other(format!(
                                "tamanho local mudou durante o envio (esperado {}, lido {})",
                                expected_size, reader.sent
                            )));
                        }
                        Ok(())
                    } else {
                        Err(WebDavCallError::Other(format!(
                            "PUT {} retornou HTTP {}",
                            dav_path, st
                        )))
                    }
                }
                Err(ureq::Error::Status(401, _)) => Err(WebDavCallError::Unauthorized),
                Err(ureq::Error::Status(code, _)) => Err(WebDavCallError::Other(format!(
                    "PUT {} retornou HTTP {}",
                    dav_path, code
                ))),
                Err(ureq::Error::Transport(t)) => {
                    Err(WebDavCallError::Transport(creds.redact(&t.to_string())))
                }
            }
        });

        call_res.map_err(|e| e.into_message())?;

        // Confirma o tamanho remoto via HEAD imediatamente após o PUT.
        match self.head(dav_path)? {
            Some((remote_size, _)) if remote_size == expected_size => Ok(expected_size),
            Some((remote_size, _)) => Err(format!(
                "HEAD pós-PUT divergiu em {}: esperado {} B, remoto {} B",
                dav_path, expected_size, remote_size
            )),
            None => Err(format!(
                "HEAD pós-PUT não encontrou {} na nuvem após HTTP 201",
                dav_path
            )),
        }
    }
}

impl Default for CloudHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
enum WebDavCallError {
    Unauthorized,
    Transport(String),
    Unavailable(String),
    Other(String),
}

impl WebDavCallError {
    fn should_rediscover(&self) -> bool {
        matches!(self, WebDavCallError::Unauthorized | WebDavCallError::Transport(_))
    }

    fn is_connection_issue(&self) -> bool {
        matches!(
            self,
            WebDavCallError::Unauthorized
                | WebDavCallError::Transport(_)
                | WebDavCallError::Unavailable(_)
        )
    }

    fn into_message(self) -> String {
        match self {
            WebDavCallError::Unauthorized => {
                "WebDAV retornou 401 (token recusado após redescoberta)".to_string()
            }
            WebDavCallError::Transport(m) | WebDavCallError::Unavailable(m) => {
                format!("TeleDisco indisponível: {}", m)
            }
            WebDavCallError::Other(m) => m,
        }
    }
}

struct ProgressReader<'a> {
    inner: File,
    cancel: &'a AtomicBool,
    stall_timeout: Duration,
    last_progress: Instant,
    sent: u64,
    expected: u64,
    on_bytes: &'a mut dyn FnMut(u64),
}

impl<'a> Read for ProgressReader<'a> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "envio cancelado"));
        }
        if self.last_progress.elapsed() >= self.stall_timeout {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "sem progresso de rede por 120 s",
            ));
        }
        let max_chunk = buf.len().min(READ_BLOCK_SIZE);
        let n = self.inner.read(&mut buf[..max_chunk])?;
        if n > 0 {
            self.sent = self.sent.saturating_add(n as u64);
            if self.sent > self.expected {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "arquivo cresceu durante o envio",
                ));
            }
            self.last_progress = Instant::now();
            (self.on_bytes)(n as u64);
        }
        Ok(n)
    }
}

/// Faz parsing simples do XML `207 Multi-Status` retornado por `PROPFIND Depth: 1`.
fn parse_propfind_xml(xml: &str, base_dav_path: &str) -> Vec<RemoteEntry> {
    let mut entries = Vec::new();
    let base_norm = normalize_dav_compare(base_dav_path);
    let mut rest = xml;

    while let Some(resp_start) = find_tag_start(rest, "response") {
        let after_start = &rest[resp_start..];
        let Some(resp_end_rel) = find_tag_end(after_start, "response") else {
            break;
        };
        let block = &after_start[..resp_end_rel];
        rest = &after_start[resp_end_rel..];

        let Some(href_raw) = extract_tag_text(block, "href") else {
            continue;
        };
        let href_path = strip_scheme_host(href_raw.trim());
        let href_norm = normalize_dav_compare(href_path);
        if href_norm == base_norm {
            continue;
        }
        let last_seg = href_norm.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        if last_seg.is_empty() {
            continue;
        }
        let name = percent_decode(last_seg);
        let is_dir = has_collection_tag(block) || href_path.ends_with('/');
        let size = extract_tag_text(block, "getcontentlength")
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let last_modified = extract_tag_text(block, "getlastmodified")
            .and_then(|s| parse_http_date(s.trim()));

        entries.push(RemoteEntry {
            name,
            is_dir,
            size,
            last_modified,
        });
    }
    entries
}

fn strip_scheme_host(href: &str) -> &str {
    if let Some(after_scheme) = href.strip_prefix("http://").or_else(|| href.strip_prefix("https://")) {
        if let Some(idx) = after_scheme.find('/') {
            return &after_scheme[idx..];
        }
        return "/";
    }
    href
}

fn normalize_dav_compare(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{}", trimmed)
    }
}

fn find_tag_start(haystack: &str, local_name: &str) -> Option<usize> {
    let lower = haystack.to_ascii_lowercase();
    let pat1 = format!("<{}", local_name);
    let pat2 = format!(":{}", local_name);
    let mut pos = 0;
    while let Some(lt) = lower[pos..].find('<') {
        let abs = pos + lt;
        let slice = &lower[abs..];
        if slice.starts_with(&pat1) {
            let after = slice.as_bytes().get(pat1.len()).copied();
            if matches!(after, Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n')) {
                return Some(abs);
            }
        } else if let Some(gt) = slice.find('>') {
            let tag_head = &slice[..gt];
            if !tag_head.starts_with("</") && tag_head.contains(&pat2) {
                if let Some(idx) = tag_head.find(&pat2) {
                    let after = tag_head.as_bytes().get(idx + pat2.len()).copied();
                    if after.is_none() || matches!(after, Some(b' ') | Some(b'\t')) {
                        return Some(abs);
                    }
                }
            }
        }
        pos = abs + 1;
    }
    None
}

fn find_tag_end(haystack: &str, local_name: &str) -> Option<usize> {
    let lower = haystack.to_ascii_lowercase();
    let pat_plain = format!("</{}>", local_name);
    let pat_ns = format!(":{}>", local_name);
    let mut pos = 0;
    while let Some(lt) = lower[pos..].find("</") {
        let abs = pos + lt;
        let slice = &lower[abs..];
        if slice.starts_with(&pat_plain) {
            return Some(abs + pat_plain.len());
        }
        if let Some(gt) = slice.find('>') {
            let tag_close = &slice[..=gt];
            if tag_close.ends_with(&pat_ns) {
                return Some(abs + gt + 1);
            }
        }
        pos = abs + 2;
    }
    None
}

fn extract_tag_text<'a>(block: &'a str, local_name: &str) -> Option<&'a str> {
    let start = find_tag_start(block, local_name)?;
    let gt = block[start..].find('>')?;
    let content_start = start + gt + 1;
    let end_rel = find_tag_end(&block[content_start..], local_name)?;
    let close_lt = block[content_start..content_start + end_rel].rfind("</")?;
    Some(&block[content_start..content_start + close_lt])
}

fn has_collection_tag(block: &str) -> bool {
    let lower = block.to_ascii_lowercase();
    lower.contains("<collection") || lower.contains(":collection")
}

/// Parser de data HTTP (IMF-fixdate / RFC 1123, ex: `Wed, 21 Oct 2015 07:28:00 GMT`).
pub fn parse_http_date(raw: &str) -> Option<SystemTime> {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() < 5 {
        return None;
    }
    let idx = if parts[0].ends_with(',') { 1 } else { 0 };
    if parts.len() < idx + 4 {
        return None;
    }
    let day: u64 = parts[idx].parse().ok()?;
    let month: u64 = match parts[idx + 1].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[idx + 2].parse().ok()?;
    let hms: Vec<&str> = parts[idx + 3].split(':').collect();
    if hms.len() != 3 {
        return None;
    }
    let hour: u64 = hms[0].parse().ok()?;
    let min: u64 = hms[1].parse().ok()?;
    let sec: u64 = hms[2].parse().ok()?;

    let days = days_from_civil(year, month as i64, day as i64);
    if days < 0 {
        return None;
    }
    let total_secs = (days as u64) * 86_400 + hour * 3_600 + min * 60 + sec;
    Some(UNIX_EPOCH + Duration::from_secs(total_secs))
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// ---------------------------------------------------------------------------
// send_game: plano, retomada, reparo e controle de suspensão do Windows
// ---------------------------------------------------------------------------

/// Classificação de um arquivo local em relação à pasta na nuvem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilePlanKind {
    Ok,
    Missing,
    Different,
}

/// Item do plano de envio.
#[derive(Debug, Clone)]
pub struct PlannedFile {
    pub rel: PathBuf,
    pub local_size: u64,
    pub remote_size: Option<u64>,
    pub kind: FilePlanKind,
}

/// Plano completo de envio de uma pasta para a nuvem.
#[derive(Debug, Clone)]
pub struct SendPlan {
    pub cloud_exists: bool,
    pub ok_count: usize,
    pub missing_count: usize,
    pub different_count: usize,
    pub bytes_to_send: u64,
    pub items: Vec<PlannedFile>,
}

/// Opções para `send_game`.
#[derive(Debug, Clone)]
pub struct SendOptions {
    pub upload_parallel: usize,
    pub confirm_replace: bool,
    pub prevent_sleep: bool,
    pub retry_delay: Duration,
    pub wait_teledisco_interval: Duration,
    pub wait_teledisco_max: Duration,
    pub cache_root_for_log: Option<PathBuf>,
    pub game_id_for_log: String,
    pub only_rels: Option<Vec<PathBuf>>,
}

impl Default for SendOptions {
    fn default() -> Self {
        Self {
            upload_parallel: 2,
            confirm_replace: false,
            prevent_sleep: true,
            retry_delay: DEFAULT_RETRY_DELAY,
            wait_teledisco_interval: TELE_WAIT_INTERVAL,
            wait_teledisco_max: TELE_WAIT_MAX,
            cache_root_for_log: None,
            game_id_for_log: String::from("upload"),
            only_rels: None,
        }
    }
}

/// Progresso emitido durante `send_game`.
#[derive(Debug, Clone)]
pub struct SendProgress {
    pub percent: f64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub files_done: u64,
    pub files_total: u64,
    pub current_file: Option<String>,
    pub waiting_teledisco: bool,
}

/// Falha de um arquivo individual no `send_game`.
#[derive(Debug, Clone)]
pub struct SendFailure {
    pub path: PathBuf,
    pub message: String,
}

/// Resultado final do `send_game`.
#[derive(Debug, Clone)]
pub struct SendReport {
    pub sent: usize,
    pub skipped: usize,
    pub failed: Vec<SendFailure>,
    pub cancelled: bool,
    pub paused_waiting_teledisco: bool,
    pub verified: bool,
    pub mismatched: Vec<String>,
}

/// Impede que o Windows suspenda o sistema durante envios longos; restaura no `Drop`.
struct SleepGuard {
    active: bool,
}

impl SleepGuard {
    fn acquire(enabled: bool) -> Self {
        if !enabled {
            return Self { active: false };
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Power::{
                SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
            };
            unsafe {
                SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
            }
            Self { active: true }
        }
        #[cfg(not(windows))]
        {
            Self { active: false }
        }
    }
}

impl Drop for SleepGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS};
            unsafe {
                SetThreadExecutionState(ES_CONTINUOUS);
            }
        }
    }
}

fn collect_local_files(root: &Path) -> Result<Vec<(PathBuf, u64)>, String> {
    if !fs::metadata(root).map(|m| m.is_dir()).unwrap_or(false) {
        return Err(format!("pasta de origem não existe: {}", root.display()));
    }
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|e| format!("erro lendo {}: {}", dir.display(), e))?;
        for entry in entries.flatten() {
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
                if let Ok(rel) = path.strip_prefix(root) {
                    out.push((rel.to_path_buf(), meta.len()));
                }
            }
        }
    }
    Ok(out)
}

fn rel_to_key(rel: &Path) -> String {
    rel.to_string_lossy().replace('\\', "/")
}

/// Lista recursivamente os arquivos existentes na pasta remota WebDAV via `PROPFIND Depth: 1`.
pub fn list_remote_tree(
    client: &CloudHttpClient,
    base_dav: &str,
) -> Result<HashMap<String, RemoteEntry>, String> {
    let mut map = HashMap::new();
    let mut queue = VecDeque::new();
    queue.push_back((base_dav.trim_end_matches('/').to_string(), String::new()));

    while let Some((dav_dir, rel_prefix)) = queue.pop_front() {
        let entries = client.propfind_depth1(&dav_dir)?;
        for entry in entries {
            let rel_key = if rel_prefix.is_empty() {
                entry.name.clone()
            } else {
                format!("{}/{}", rel_prefix, entry.name)
            };
            let child_dav = format!("{}/{}", dav_dir, percent_encode_segment(&entry.name));
            if entry.is_dir {
                queue.push_back((child_dav, rel_key));
            } else {
                map.insert(rel_key, entry);
            }
        }
    }
    Ok(map)
}

/// Monta o plano de envio comparando arquivos locais de `origem` com `library_root/<nome_na_nuvem>` no WebDAV.
pub fn plan_send_game(
    client: &CloudHttpClient,
    origem: &Path,
    library_root: &Path,
    nome_na_nuvem: &str,
) -> Result<SendPlan, String> {
    let local_files = collect_local_files(origem)?;
    let game_dav = map_library_path_to_webdav(library_root, Path::new(nome_na_nuvem))?;
    let cloud_exists = client.propfind_depth0(&game_dav)?;

    let remote_map = if cloud_exists {
        list_remote_tree(client, &game_dav)?
    } else {
        HashMap::new()
    };

    let mut items = Vec::with_capacity(local_files.len());
    let mut ok_count = 0usize;
    let mut missing_count = 0usize;
    let mut different_count = 0usize;
    let mut bytes_to_send = 0u64;

    for (rel, local_size) in local_files {
        let key = rel_to_key(&rel);
        match remote_map.get(&key) {
            Some(rem) if !rem.is_dir && rem.size == local_size => {
                ok_count += 1;
                items.push(PlannedFile {
                    rel,
                    local_size,
                    remote_size: Some(rem.size),
                    kind: FilePlanKind::Ok,
                });
            }
            Some(rem) => {
                different_count += 1;
                bytes_to_send = bytes_to_send.saturating_add(local_size);
                items.push(PlannedFile {
                    rel,
                    local_size,
                    remote_size: Some(rem.size),
                    kind: FilePlanKind::Different,
                });
            }
            None => {
                missing_count += 1;
                bytes_to_send = bytes_to_send.saturating_add(local_size);
                items.push(PlannedFile {
                    rel,
                    local_size,
                    remote_size: None,
                    kind: FilePlanKind::Missing,
                });
            }
        }
    }

    Ok(SendPlan {
        cloud_exists,
        ok_count,
        missing_count,
        different_count,
        bytes_to_send,
        items,
    })
}

fn log_upload_event(opts: &SendOptions, phase: &str, start_ms: u64, duration_ms: u128) {
    if let Some(cache_root) = &opts.cache_root_for_log {
        log_phase_ms(cache_root, &opts.game_id_for_log, phase, start_ms, duration_ms);
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Envia uma pasta de jogo para `library_root/<nome_na_nuvem>` via WebDAV HTTP, com retomada,
/// verificação pós-PUT e verificação final por `PROPFIND`. Nunca apaga arquivos extras na nuvem.
pub fn send_game(
    client: &CloudHttpClient,
    origem: &Path,
    library_root: &Path,
    nome_na_nuvem: &str,
    opts: &SendOptions,
    cancel: Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(&SendProgress),
) -> Result<SendReport, String> {
    let _sleep_guard = SleepGuard::acquire(opts.prevent_sleep);
    let started = Instant::now();
    let start_ms = unix_ms();
    log_upload_event(opts, "webdav_http_inicio", start_ms, 0);

    let plan = plan_send_game(client, origem, library_root, nome_na_nuvem)?;
    if plan.cloud_exists && plan.different_count > 0 && !opts.confirm_replace {
        return Err(format!(
            "pasta '{}' já existe na nuvem ({} ok, {} faltando, {} diferentes); confirme para substituir os diferentes",
            nome_na_nuvem, plan.ok_count, plan.missing_count, plan.different_count
        ));
    }

    let only_set: Option<HashMap<String, ()>> = opts.only_rels.as_ref().map(|rels| {
        rels.iter()
            .map(|r| (rel_to_key(r), ()))
            .collect::<HashMap<_, _>>()
    });

    let mut skipped = 0usize;
    let mut jobs: Vec<PlannedFile> = Vec::new();
    for item in plan.items {
        if let Some(filter) = &only_set {
            if !filter.contains_key(&rel_to_key(&item.rel)) {
                skipped += 1;
                continue;
            }
            // Reenvio explícito (ex.: "Reenviar os diferentes"): força o envio mesmo quando o
            // plano por tamanho classificou como `Ok` (conteúdo diferente com mesmo tamanho).
        } else if item.kind == FilePlanKind::Ok {
            skipped += 1;
            continue;
        }
        jobs.push(item);
    }

    // Maiores arquivos primeiro.
    jobs.sort_by(|a, b| b.local_size.cmp(&a.local_size));

    let game_dav = map_library_path_to_webdav(library_root, Path::new(nome_na_nuvem))?;
    client.mkcol(&game_dav)?;

    // Garante todas as pastas intermediárias antes das threads começarem.
    let mut created_dirs = HashMap::new();
    for j in &jobs {
        if let Some(parent) = j.rel.parent() {
            if !parent.as_os_str().is_empty() {
                let pkey = rel_to_key(parent);
                if !created_dirs.contains_key(&pkey) {
                    client.ensure_dirs(&game_dav, parent)?;
                    created_dirs.insert(pkey, ());
                }
            }
        }
    }

    let total_bytes: u64 = jobs.iter().map(|j| j.local_size).sum();
    let total_files = jobs.len() as u64;
    let n_threads = opts.upload_parallel.clamp(1, 4).min(jobs.len().max(1));

    struct SendShared {
        queue: Mutex<VecDeque<PlannedFile>>,
        bytes_done: AtomicU64,
        files_done: AtomicU64,
        sent: AtomicUsize,
        skipped: AtomicUsize,
        active_workers: AtomicUsize,
        waiting_teledisco: AtomicBool,
        paused_timeout: AtomicBool,
        failures: Mutex<Vec<SendFailure>>,
        current_file: Mutex<Option<String>>,
    }

    let shared = Arc::new(SendShared {
        queue: Mutex::new(jobs.into_iter().collect()),
        bytes_done: AtomicU64::new(0),
        files_done: AtomicU64::new(0),
        sent: AtomicUsize::new(0),
        skipped: AtomicUsize::new(skipped),
        active_workers: AtomicUsize::new(if total_files == 0 { 0 } else { n_threads }),
        waiting_teledisco: AtomicBool::new(false),
        paused_timeout: AtomicBool::new(false),
        failures: Mutex::new(Vec::new()),
        current_file: Mutex::new(None),
    });

    if total_files > 0 {
        // `thread::scope` permite usar `client: &CloudHttpClient` nas threads de envio.
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..n_threads {
                let shared = Arc::clone(&shared);
                let cancel = Arc::clone(&cancel);
                let origem = origem.to_path_buf();
                let lib_root = library_root.to_path_buf();
                let game_name = nome_na_nuvem.to_string();
                let retry_delay = opts.retry_delay;
                let wait_interval = opts.wait_teledisco_interval;
                let wait_max = opts.wait_teledisco_max;
                let cache_root_log = opts.cache_root_for_log.clone();
                let game_id_log = opts.game_id_for_log.clone();

                handles.push(scope.spawn(move || {
                loop {
                    if cancel.load(Ordering::SeqCst) {
                        break;
                    }
                    let job = {
                        let mut q = shared.queue.lock().unwrap();
                        q.pop_front()
                    };
                    let Some(job) = job else { break };

                    let rel_str = rel_to_key(&job.rel);
                    *shared.current_file.lock().unwrap() = Some(rel_str.clone());

                    let local_path = origem.join(&job.rel);
                    let dav_path = match map_library_path_to_webdav(
                        &lib_root,
                        &Path::new(&game_name).join(&job.rel),
                    ) {
                        Ok(p) => p,
                        Err(e) => {
                            shared.failures.lock().unwrap().push(SendFailure {
                                path: job.rel,
                                message: e,
                            });
                            continue;
                        }
                    };

                    let mut done_file = false;
                    let mut last_err = String::new();
                    let mut attempt = 0usize;

                    while attempt < MAX_ATTEMPTS_PER_FILE {
                        if cancel.load(Ordering::SeqCst) {
                            break;
                        }

                        // Antes de tentar (e antes de cada nova tentativa), confere por HEAD se já está igual.
                        let cur_size = match fs::metadata(&local_path) {
                            Ok(m) => m.len(),
                            Err(e) => {
                                last_err = format!("erro lendo arquivo local: {}", e);
                                attempt += 1;
                                if attempt < MAX_ATTEMPTS_PER_FILE && !retry_delay.is_zero() {
                                    std::thread::sleep(retry_delay);
                                }
                                continue;
                            }
                        };

                        if attempt > 0 {
                            if let Ok(Some((remote_size, _))) = client.head(&dav_path) {
                                if remote_size == cur_size {
                                    shared.skipped.fetch_add(1, Ordering::SeqCst);
                                    shared.files_done.fetch_add(1, Ordering::SeqCst);
                                    done_file = true;
                                    break;
                                }
                            }
                        }

                        let mut sent_this_attempt = 0u64;
                        let mut cb = |delta: u64| {
                            sent_this_attempt = sent_this_attempt.saturating_add(delta);
                            shared.bytes_done.fetch_add(delta, Ordering::SeqCst);
                        };

                        match client.put_file(&dav_path, &local_path, &cancel, &mut cb) {
                            Ok(_) => {
                                shared.sent.fetch_add(1, Ordering::SeqCst);
                                shared.files_done.fetch_add(1, Ordering::SeqCst);
                                done_file = true;
                                break;
                            }
                            Err(e) => {
                                if sent_this_attempt > 0 {
                                    // Desconta bytes parciais desta tentativa que falhou.
                                    let prev = shared.bytes_done.load(Ordering::SeqCst);
                                    shared
                                        .bytes_done
                                        .store(prev.saturating_sub(sent_this_attempt), Ordering::SeqCst);
                                }
                                last_err = e.clone();

                                if cancel.load(Ordering::SeqCst) {
                                    break;
                                }

                                // Se TeleDisco caiu no meio, pausa e espera voltar por até 10 min.
                                if e.contains("TeleDisco indisponível") || e.contains("401") {
                                    shared.waiting_teledisco.store(true, Ordering::SeqCst);
                                    let wait_start = Instant::now();
                                    let mut back = false;
                                    while wait_start.elapsed() < wait_max && !cancel.load(Ordering::SeqCst) {
                                        if !wait_interval.is_zero() {
                                            std::thread::sleep(wait_interval);
                                        }
                                        if client.check_library_available(&lib_root).is_ok() {
                                            back = true;
                                            break;
                                        }
                                        if wait_interval.is_zero() {
                                            break;
                                        }
                                    }
                                    shared.waiting_teledisco.store(false, Ordering::SeqCst);
                                    if back {
                                        continue;
                                    } else {
                                        shared.paused_timeout.store(true, Ordering::SeqCst);
                                        break;
                                    }
                                }

                                attempt += 1;
                                if let Some(cr) = &cache_root_log {
                                    log_phase_ms(
                                        cr,
                                        &game_id_log,
                                        &format!("webdav_tentativa_{}_falha", attempt),
                                        unix_ms(),
                                        0,
                                    );
                                }
                                if attempt < MAX_ATTEMPTS_PER_FILE && !retry_delay.is_zero() {
                                    std::thread::sleep(retry_delay);
                                }
                            }
                        }
                    }

                    if !done_file && !cancel.load(Ordering::SeqCst) {
                        shared.failures.lock().unwrap().push(SendFailure {
                            path: job.rel,
                            message: last_err,
                        });
                    }
                    if shared.paused_timeout.load(Ordering::SeqCst) {
                        break;
                    }
                }
                shared.active_workers.fetch_sub(1, Ordering::SeqCst);
            }));
        }

        loop {
            let active = shared.active_workers.load(Ordering::SeqCst);
            let done = shared.bytes_done.load(Ordering::SeqCst);
            let fdone = shared.files_done.load(Ordering::SeqCst);
            let pct = if total_bytes == 0 {
                100.0
            } else {
                ((done as f64 / total_bytes as f64) * 100.0).min(100.0)
            };
            on_progress(&SendProgress {
                percent: pct,
                bytes_done: done,
                bytes_total: total_bytes,
                files_done: fdone,
                files_total: total_files,
                current_file: shared.current_file.lock().unwrap().clone(),
                waiting_teledisco: shared.waiting_teledisco.load(Ordering::SeqCst),
            });
            if active == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }

            for h in handles {
                let _ = h.join();
            }
        });
    }

    let cancelled = cancel.load(Ordering::SeqCst);
    let paused = shared.paused_timeout.load(Ordering::SeqCst);
    let failures = shared.failures.lock().unwrap().clone();

    // Verificação rápida final: PROPFIND de tudo e tamanhos iguais aos locais.
    let mut verified = false;
    let mut mismatched = Vec::new();
    if !cancelled && !paused && failures.is_empty() {
        let local_all = collect_local_files(origem)?;
        let remote_all = list_remote_tree(client, &game_dav)?;
        for (rel, lsize) in local_all {
            let key = rel_to_key(&rel);
            match remote_all.get(&key) {
                Some(r) if !r.is_dir && r.size == lsize => {}
                Some(r) => mismatched.push(format!("{} (local {} B, nuvem {} B)", key, lsize, r.size)),
                None => mismatched.push(format!("{} (faltando na nuvem)", key)),
            }
        }
        verified = mismatched.is_empty();
    }

    log_upload_event(
        opts,
        if verified {
            "webdav_http_ok"
        } else {
            "webdav_http_incompleto"
        },
        start_ms,
        started.elapsed().as_millis(),
    );

    Ok(SendReport {
        sent: shared.sent.load(Ordering::SeqCst),
        skipped: shared.skipped.load(Ordering::SeqCst),
        failed: failures,
        cancelled,
        paused_waiting_teledisco: paused,
        verified,
        mismatched,
    })
}

/// Resultado de sincronização incremental de arquivos/saves via HTTP WebDAV.
#[derive(Debug, Default, Clone)]
pub struct HttpSyncReport {
    pub copied: u64,
    pub bytes: u64,
    pub skipped: u64,
    pub conflicts: Vec<String>,
    pub errors: Vec<String>,
}

/// Sincroniza arquivos de `src_root` para `library_root/<remote_rel_base>` via WebDAV HTTP:
/// - Pula por tamanho igual;
/// - Usa `Last-Modified` do `HEAD` apenas para não sobrescrever arquivo mais novo na nuvem;
/// - Até 3 tentativas por arquivo; sem `set_len` e sem `.part`.
pub fn sync_tree_http(
    client: &CloudHttpClient,
    src_root: &Path,
    library_root: &Path,
    remote_rel_base: &Path,
    only_rels: Option<&[PathBuf]>,
    retry_delay: Duration,
    cancel: &AtomicBool,
) -> HttpSyncReport {
    let mut report = HttpSyncReport::default();
    if !fs::metadata(src_root).map(|m| m.is_dir()).unwrap_or(false) {
        return report;
    }

    let rels: Vec<PathBuf> = match only_rels {
        Some(list) => list.to_vec(),
        None => match collect_local_files(src_root) {
            Ok(v) => v.into_iter().map(|(r, _)| r).collect(),
            Err(e) => {
                report.errors.push(e);
                return report;
            }
        },
    };

    if rels.is_empty() {
        return report;
    }

    let base_dav = match map_library_path_to_webdav(library_root, remote_rel_base) {
        Ok(d) => d,
        Err(e) => {
            report.errors.push(e);
            return report;
        }
    };
    if let Err(e) = client.ensure_dirs(&base_dav, Path::new("")) {
        report.errors.push(e);
        return report;
    }

    let mut ensured_dirs = HashMap::new();
    for rel in rels {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        let local_path = src_root.join(&rel);
        let meta = match fs::metadata(&local_path) {
            Ok(m) if m.is_file() => m,
            Ok(_) => continue,
            Err(e) => {
                report
                    .errors
                    .push(format!("erro lendo {}: {}", local_path.display(), e));
                continue;
            }
        };
        let local_size = meta.len();
        let local_mtime = meta.modified().ok();

        let dav_path = match map_library_path_to_webdav(library_root, &remote_rel_base.join(&rel)) {
            Ok(p) => p,
            Err(e) => {
                report.errors.push(e);
                continue;
            }
        };

        // Confere HEAD antes de enviar: conflito por Last-Modified ou skip por tamanho igual.
        match client.head(&dav_path) {
            Ok(Some((remote_size, remote_mtime))) => {
                if let (Some(rm), Some(lm)) = (remote_mtime, local_mtime) {
                    if let Ok(diff) = rm.duration_since(lm) {
                        if diff > Duration::from_secs(2) {
                            report.conflicts.push(rel_to_key(&rel));
                            continue;
                        }
                    }
                }
                if remote_size == local_size {
                    report.skipped += 1;
                    continue;
                }
            }
            Ok(None) => {}
            Err(e) => {
                report.errors.push(e);
                continue;
            }
        }

        if let Some(parent) = rel.parent() {
            if !parent.as_os_str().is_empty() {
                let pkey = rel_to_key(parent);
                if !ensured_dirs.contains_key(&pkey) {
                    if let Err(e) = client.ensure_dirs(&base_dav, parent) {
                        report.errors.push(e);
                        continue;
                    }
                    ensured_dirs.insert(pkey, ());
                }
            }
        }

        let mut ok = false;
        let mut last_err = String::new();
        for attempt in 0..MAX_ATTEMPTS_PER_FILE {
            if cancel.load(Ordering::SeqCst) {
                break;
            }
            if attempt > 0 {
                if let Ok(Some((remote_size, _))) = client.head(&dav_path) {
                    if remote_size == local_size {
                        report.skipped += 1;
                        ok = true;
                        break;
                    }
                }
            }
            match client.put_file(&dav_path, &local_path, cancel, &mut |_| {}) {
                Ok(n) => {
                    report.copied += 1;
                    report.bytes = report.bytes.saturating_add(n);
                    ok = true;
                    break;
                }
                Err(e) => {
                    last_err = e;
                    if attempt + 1 < MAX_ATTEMPTS_PER_FILE && !retry_delay.is_zero() {
                        std::thread::sleep(retry_delay);
                    }
                }
            }
        }
        if !ok && !cancel.load(Ordering::SeqCst) {
            report.errors.push(last_err);
        }
    }

    report
}

// ---------------------------------------------------------------------------
// Testes com servidor WebDAV falso em 127.0.0.1 (sem rede real)
// ---------------------------------------------------------------------------
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    pub(crate) struct FakeDavState {
        pub(crate) files: HashMap<String, Vec<u8>>,
        pub(crate) dirs: HashMap<String, ()>,
        pub(crate) token: String,
        fail_first_put_for: Option<(String, usize)>,
        put_attempts: HashMap<String, usize>,
        corrupt_head_for: Option<(String, u64)>,
        delete_seen: bool,
        pub(crate) range_requests: Vec<(String, String)>,
    }

    pub(crate) struct FakeDavServer {
        addr: String,
        pub(crate) state: Arc<Mutex<FakeDavState>>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeDavServer {
        pub(crate) fn start(token: &str) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = format!("http://{}", listener.local_addr().unwrap());
            let state = Arc::new(Mutex::new(FakeDavState {
                files: HashMap::new(),
                dirs: HashMap::from([("/".to_string(), ()), ("/Jogos".to_string(), ())]),
                token: token.to_string(),
                fail_first_put_for: None,
                put_attempts: HashMap::new(),
                corrupt_head_for: None,
                delete_seen: false,
                range_requests: Vec::new(),
            }));
            let stop = Arc::new(AtomicBool::new(false));
            let st2 = Arc::clone(&state);
            let stop2 = Arc::clone(&stop);

            let handle = std::thread::spawn(move || {
                while !stop2.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            handle_client(stream, &st2);
                        }
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                addr,
                state,
                stop,
                handle: Some(handle),
            }
        }

        pub(crate) fn client(&self, token: &str) -> CloudHttpClient {
            let creds = WebDavCreds::new(self.addr.clone(), token.to_string()).unwrap();
            CloudHttpClient::new_with_discovery(Arc::new(move || Ok(creds.clone())))
        }
    }

    impl Drop for FakeDavServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn handle_client(mut stream: std::net::TcpStream, state: &Arc<Mutex<FakeDavState>>) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut req_line = String::new();
        if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
            return;
        }
        let parts: Vec<&str> = req_line.trim_end().split_whitespace().collect();
        if parts.len() < 2 {
            return;
        }
        let method = parts[0];
        let raw_path = parts[1].to_string();

        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }

        let content_len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; content_len];
        if content_len > 0 && reader.read_exact(&mut body).is_err() {
            return;
        }

        let mut st = state.lock().unwrap();
        let expected_auth = format!("Bearer {}", st.token);
        if headers.get("authorization").map(String::as_str) != Some(expected_auth.as_str()) {
            let _ = stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n");
            return;
        }

        let decoded_path = percent_decode(&raw_path);
        let norm = normalize_dav_compare(&decoded_path);

        match method {
            "GET" => {
                let range = headers.get("range").cloned();
                let exists = st.files.contains_key(&norm);
                if !exists {
                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                    return;
                }
                if let Some(rh) = &range {
                    st.range_requests.push((norm.clone(), rh.clone()));
                }
                if let Some(data) = st.files.get(&norm) {
                    if let Some(rh) = range {
                        let spec = rh.strip_prefix("bytes=").unwrap_or("");
                        let mut parts = spec.split('-');
                        let start: u64 = parts
                            .next()
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(0);
                        let end_req: u64 = parts
                            .next()
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(data.len().saturating_sub(1) as u64);
                        let len = data.len() as u64;
                        if start >= len {
                            let _ = stream.write_all(
                                b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n",
                            );
                        } else {
                            let end = end_req.min(len - 1);
                            let slice = &data[start as usize..=end as usize];
                            let head = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\n\r\n",
                                start,
                                end,
                                len,
                                slice.len()
                            );
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(slice);
                        }
                    } else {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                            data.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(data);
                    }
                }
            }
            "DELETE" => {
                st.delete_seen = true;
                let _ = stream.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n");
            }
            "MKCOL" => {
                if st.dirs.contains_key(&norm) {
                    let _ = stream.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n");
                } else {
                    st.dirs.insert(norm, ());
                    let _ = stream.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n");
                }
            }
            "HEAD" => {
                if let Some((ref target, fake_sz)) = st.corrupt_head_for {
                    if *target == norm {
                        let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", fake_sz);
                        let _ = stream.write_all(resp.as_bytes());
                        return;
                    }
                }
                if let Some(data) = st.files.get(&norm) {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nLast-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\n\r\n",
                        data.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                }
            }
            "PUT" => {
                let count = st.put_attempts.entry(norm.clone()).or_insert(0);
                *count += 1;
                let attempt_num = *count;
                if let Some((ref fail_path, fail_until)) = st.fail_first_put_for {
                    if *fail_path == norm && attempt_num <= fail_until {
                        let _ = stream.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n");
                        return;
                    }
                }
                st.files.insert(norm, body);
                let _ = stream.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n");
            }
            "PROPFIND" => {
                let depth = headers.get("depth").map(String::as_str).unwrap_or("0");
                let exists = st.dirs.contains_key(&norm) || st.files.contains_key(&norm);
                if !exists {
                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                    return;
                }
                let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\">");
                xml.push_str(&format!(
                    "<D:response><D:href>{}</D:href><D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
                    raw_path
                ));
                if depth == "1" {
                    let prefix = if norm == "/" { "/".to_string() } else { format!("{}/", norm) };
                    for d in st.dirs.keys() {
                        if let Some(rest) = d.strip_prefix(&prefix) {
                            if !rest.is_empty() && !rest.contains('/') {
                                let href = format!("{}{}/", if raw_path.ends_with('/') { raw_path.clone() } else { format!("{}/", raw_path) }, percent_encode_segment(rest));
                                xml.push_str(&format!(
                                    "<D:response><D:href>{}</D:href><D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
                                    href
                                ));
                            }
                        }
                    }
                    for (f, data) in &st.files {
                        if let Some(rest) = f.strip_prefix(&prefix) {
                            if !rest.is_empty() && !rest.contains('/') {
                                let href = format!("{}{}", if raw_path.ends_with('/') { raw_path.clone() } else { format!("{}/", raw_path) }, percent_encode_segment(rest));
                                xml.push_str(&format!(
                                    "<D:response><D:href>{}</D:href><D:propstat><D:prop><D:resourcetype/><D:getcontentlength>{}</D:getcontentlength><D:getlastmodified>Wed, 21 Oct 2015 07:28:00 GMT</D:getlastmodified></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
                                    href, data.len()
                                ));
                            }
                        }
                    }
                }
                xml.push_str("</D:multistatus>");
                let resp = format!(
                    "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{}",
                    xml.len(),
                    xml
                );
                let _ = stream.write_all(resp.as_bytes());
            }
            _ => {
                let _ = stream.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n");
            }
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "cloudstage_http_test_{}_{}_{}",
            tag,
            std::process::id(),
            unix_ms()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn parse_cmdline_with_and_without_quotes() {
        let c1 = r#"C:\rclone\rclone.exe serve webdav --webdav-url http://127.0.0.1:5572 --webdav-bearer-token abc123"#;
        assert_eq!(
            parse_rclone_cmdline(c1),
            Some(("http://127.0.0.1:5572".to_string(), "abc123".to_string()))
        );
        let c2 = r#"rclone.exe --webdav-url="http://localhost:9001" --webdav-bearer-token='tok with space'"#;
        assert_eq!(
            parse_rclone_cmdline(c2),
            Some(("http://localhost:9001".to_string(), "tok with space".to_string()))
        );
    }

    #[test]
    fn rejects_non_local_host_and_redacts_token() {
        assert!(validate_local_webdav_url("http://192.168.1.10:8080").is_err());
        assert!(validate_local_webdav_url("http://evil.com:8080").is_err());
        assert!(validate_local_webdav_url("http://127.0.0.1:5572").is_ok());
        assert!(validate_local_webdav_url("http://localhost:5572").is_ok());

        let creds = WebDavCreds::new("http://127.0.0.1:5572".into(), "SEGREDO_123".into()).unwrap();
        let dbg = format!("{:?}", creds);
        assert!(!dbg.contains("SEGREDO_123"));
        assert!(dbg.contains("***"));
        assert_eq!(creds.redact("erro com SEGREDO_123 aqui"), "erro com *** aqui");
    }

    #[test]
    fn maps_accents_and_spaces_utf8() {
        let lib = Path::new(r"T:\Meus Jogos");
        let rel = Path::new(r"São Paulo\ação 1.bin");
        let mapped = map_library_path_to_webdav(lib, rel).unwrap();
        assert_eq!(mapped, "/Meus%20Jogos/S%C3%A3o%20Paulo/a%C3%A7%C3%A3o%201.bin");
    }

    #[test]
    fn put_streams_full_body_and_verifies_head() {
        let srv = FakeDavServer::start("tok1");
        let client = srv.client("tok1");
        let base = temp_dir("put_ok");
        let local = base.join("data.bin");
        let payload = vec![b'X'; 2 * 1024 * 1024 + 123];
        fs::write(&local, &payload).unwrap();

        let cancel = AtomicBool::new(false);
        client.mkcol("/Jogos/GameA").unwrap();
        let mut bytes_cb = 0u64;
        let sent = client
            .put_file("/Jogos/GameA/data.bin", &local, &cancel, &mut |n| bytes_cb += n)
            .unwrap();
        assert_eq!(sent, payload.len() as u64);
        assert_eq!(bytes_cb, payload.len() as u64);
        let st = srv.state.lock().unwrap();
        assert_eq!(st.files.get("/Jogos/GameA/data.bin").unwrap(), &payload);
        assert!(!st.delete_seen);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn head_mismatch_after_put_returns_error() {
        let srv = FakeDavServer::start("tok2");
        {
            let mut st = srv.state.lock().unwrap();
            st.corrupt_head_for = Some(("/Jogos/GameA/a.bin".to_string(), 999));
        }
        let client = srv.client("tok2");
        let base = temp_dir("head_bad");
        let local = base.join("a.bin");
        fs::write(&local, b"12345").unwrap();
        client.mkcol("/Jogos/GameA").unwrap();
        let err = client
            .put_file("/Jogos/GameA/a.bin", &local, &AtomicBool::new(false), &mut |_| {})
            .unwrap_err();
        assert!(err.contains("HEAD pós-PUT divergiu"));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn plan_classifies_and_replaces_only_different_preserving_cloud_extras() {
        let srv = FakeDavServer::start("tok3");
        {
            let mut st = srv.state.lock().unwrap();
            st.dirs.insert("/Jogos/GameA".to_string(), ());
            st.files.insert("/Jogos/GameA/ok.bin".to_string(), b"same".to_vec());
            st.files.insert("/Jogos/GameA/diff.bin".to_string(), b"old".to_vec());
            st.files.insert("/Jogos/GameA/extra_cloud.bin".to_string(), b"keep_me".to_vec());
        }
        let client = srv.client("tok3");
        let base = temp_dir("plan");
        let src = base.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("ok.bin"), b"same").unwrap();
        fs::write(src.join("diff.bin"), b"new_longer").unwrap();
        fs::write(src.join("missing.bin"), b"miss").unwrap();

        let lib = Path::new(r"T:\Jogos");
        let plan = plan_send_game(&client, &src, lib, "GameA").unwrap();
        assert_eq!(plan.ok_count, 1);
        assert_eq!(plan.missing_count, 1);
        assert_eq!(plan.different_count, 1);

        let opts = SendOptions {
            confirm_replace: true,
            retry_delay: Duration::ZERO,
            ..Default::default()
        };
        let rep = send_game(
            &client,
            &src,
            lib,
            "GameA",
            &opts,
            Arc::new(AtomicBool::new(false)),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(rep.skipped, 1);
        assert_eq!(rep.sent, 2);
        assert!(rep.verified);

        let st = srv.state.lock().unwrap();
        assert_eq!(st.files.get("/Jogos/GameA/extra_cloud.bin").unwrap(), b"keep_me");
        assert_eq!(st.files.get("/Jogos/GameA/diff.bin").unwrap(), b"new_longer");
        assert_eq!(*st.put_attempts.get("/Jogos/GameA/ok.bin").unwrap_or(&0), 0);
        assert!(!st.delete_seen);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn retries_after_failure_and_resumes_interrupted_upload() {
        let srv = FakeDavServer::start("tok4");
        {
            let mut st = srv.state.lock().unwrap();
            st.fail_first_put_for = Some(("/Jogos/GameB/f1.bin".to_string(), 1));
        }
        let client = srv.client("tok4");
        let base = temp_dir("retry");
        let src = base.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("f1.bin"), b"hello").unwrap();

        let opts = SendOptions {
            retry_delay: Duration::ZERO,
            ..Default::default()
        };
        let rep = send_game(
            &client,
            &src,
            Path::new(r"T:\Jogos"),
            "GameB",
            &opts,
            Arc::new(AtomicBool::new(false)),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(rep.sent, 1);
        assert!(rep.verified);

        // Retomada após envio interrompido: f1 já está ok, f2 é enviado.
        fs::write(src.join("f2.bin"), b"world").unwrap();
        let rep2 = send_game(
            &client,
            &src,
            Path::new(r"T:\Jogos"),
            "GameB",
            &opts,
            Arc::new(AtomicBool::new(false)),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(rep2.skipped, 1);
        assert_eq!(rep2.sent, 1);
        assert!(rep2.verified);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn cancel_stops_send_game() {
        let srv = FakeDavServer::start("tok5");
        let client = srv.client("tok5");
        let base = temp_dir("cancel");
        let src = base.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.bin"), b"123").unwrap();

        let cancel = Arc::new(AtomicBool::new(true));
        let opts = SendOptions {
            retry_delay: Duration::ZERO,
            ..Default::default()
        };
        let rep = send_game(
            &client,
            &src,
            Path::new(r"T:\Jogos"),
            "GameC",
            &opts,
            cancel,
            &mut |_| {},
        )
        .unwrap();
        assert!(rep.cancelled);
        assert!(!rep.verified);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn sync_tree_http_skips_equal_and_respects_newer_cloud_conflict() {
        let srv = FakeDavServer::start("tok6");
        {
            let mut st = srv.state.lock().unwrap();
            st.dirs.insert("/Jogos/GameD".to_string(), ());
            st.dirs.insert("/Jogos/GameD/saves".to_string(), ());
            // FakeDavServer responde Last-Modified: Wed, 21 Oct 2015 07:28:00 GMT.
            st.files.insert("/Jogos/GameD/saves/ok.sav".to_string(), b"1234".to_vec());
        }
        let client = srv.client("tok6");
        let base = temp_dir("sync_http");
        let src = base.join("saves");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("ok.sav"), b"1234").unwrap();
        fs::write(src.join("new.sav"), b"56789").unwrap();

        let rep = sync_tree_http(
            &client,
            &src,
            Path::new(r"T:\Jogos"),
            Path::new("GameD/saves"),
            None,
            Duration::ZERO,
            &AtomicBool::new(false),
        );
        assert_eq!(rep.skipped, 1);
        assert_eq!(rep.copied, 1);
        assert!(rep.errors.is_empty());
        let st = srv.state.lock().unwrap();
        assert_eq!(st.files.get("/Jogos/GameD/saves/new.sav").unwrap(), b"56789");
        fs::remove_dir_all(&base).unwrap();
    }
}
