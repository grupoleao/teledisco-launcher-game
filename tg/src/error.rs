//! Tipos de erro do `cloudstage-tg`.
//!
//! Este módulo é puro (sem dependência de grammers) para poder ser testado sem rede.

use std::fmt;

pub type Result<T> = std::result::Result<T, Error>;

/// Erros do cliente Telegram do CloudStage.
#[derive(Debug)]
pub enum Error {
    /// Credenciais (`api_id`/`api_hash`) ausentes ou inválidas.
    Credentials(String),
    /// Falha de autenticação (código/senha incorretos, etc.).
    Auth(String),
    /// Falha ao abrir/gerenciar a sessão.
    Session(String),
    /// Erro de I/O (disco).
    Io(std::io::Error),
    /// Erro de serialização/desserialização de JSON.
    Json(serde_json::Error),
    /// Sessão não autorizada (não logada) ou revogada pelo Telegram.
    NotAuthorized(String),
    /// O Telegram pediu para esperar (`FLOOD_WAIT_<segundos>`).
    FloodWait { seconds: i32 },
    /// Limite de taxa sem duração definida (`PEER_FLOOD`).
    RateLimited(String),
    /// Erro de rede/invocação genérico.
    Network(String),
    /// Funcionalidade ainda não implementada.
    NotSupported(String),
    /// Entrada inválida.
    Invalid(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Credentials(m) => write!(f, "credenciais: {m}"),
            Error::Auth(m) => write!(f, "autenticação: {m}"),
            Error::Session(m) => write!(f, "sessão: {m}"),
            Error::Io(e) => write!(f, "I/O: {e}"),
            Error::Json(e) => write!(f, "JSON: {e}"),
            Error::NotAuthorized(m) => write!(f, "não autorizado: {m}"),
            Error::FloodWait { seconds } => write!(f, "muitas requisições: aguarde {seconds}s"),
            Error::RateLimited(m) => write!(f, "limite de taxa: {m}"),
            Error::Network(m) => write!(f, "rede: {m}"),
            Error::NotSupported(m) => write!(f, "não suportado: {m}"),
            Error::Invalid(m) => write!(f, "inválido: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Json(e)
    }
}

/// Padrões de erro do Telegram que indicam sessão encerrada/revogada.
const AUTH_REVOKED: [&str; 6] = [
    "AUTH_KEY_UNREGISTERED",
    "AUTH_KEY_INVALID",
    "SESSION_REVOKED",
    "SESSION_EXPIRED",
    "USER_DEACTIVATED",
    "AUTH_KEY_DUPLICATED",
];

/// Retorna `true` se a mensagem de erro indica que a sessão foi encerrada pelo Telegram.
pub fn is_auth_revoked(message: &str) -> bool {
    AUTH_REVOKED.iter().any(|p| message.contains(p))
}

/// Extrai os segundos de espera de um erro `FLOOD_WAIT_<segundos>`.
/// Retorna `None` se a mensagem não contiver esse padrão.
pub fn flood_wait_seconds(message: &str) -> Option<i32> {
    let idx = message.find("FLOOD_WAIT_")?;
    let rest = &message[idx + "FLOOD_WAIT_".len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<i32>().ok()
}

/// Classifica a mensagem de um `InvocationError` do grammers em um `Error` nosso.
/// Não expõe credenciais; apenas o código/nome do erro.
pub fn classify_invocation(message: &str) -> Error {
    if let Some(seconds) = flood_wait_seconds(message) {
        Error::FloodWait { seconds }
    } else if is_auth_revoked(message) {
        Error::NotAuthorized(message.to_string())
    } else if message.contains("PEER_FLOOD") {
        Error::RateLimited(message.to_string())
    } else {
        Error::Network(message.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_flood_wait_seconds() {
        assert_eq!(flood_wait_seconds("FLOOD_WAIT_35"), Some(35));
        assert_eq!(flood_wait_seconds("Erro FLOOD_WAIT_7 (código)"), Some(7));
        assert_eq!(flood_wait_seconds("SEM_ESPERA"), None);
    }

    #[test]
    fn detects_revoked_session() {
        assert!(is_auth_revoked("AUTH_KEY_UNREGISTERED"));
        assert!(is_auth_revoked("algum SESSION_REVOKED aqui"));
        assert!(!is_auth_revoked("NETWORK_ERROR"));
    }

    #[test]
    fn classifies_errors() {
        assert!(matches!(
            classify_invocation("FLOOD_WAIT_12"),
            Error::FloodWait { seconds: 12 }
        ));
        assert!(matches!(
            classify_invocation("AUTH_KEY_INVALID"),
            Error::NotAuthorized(_)
        ));
        assert!(matches!(classify_invocation("PEER_FLOOD"), Error::RateLimited(_)));
        assert!(matches!(classify_invocation("CONNECTION_ERROR"), Error::Network(_)));
    }
}
