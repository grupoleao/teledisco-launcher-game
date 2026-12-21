//! Fluxo de autenticação de alto nível.
//!
//! A autenticação real exige interação (código recebido no app/SMS e, se houver,
//! senha de duas etapas). O exemplo `examples/auth.rs` usa estas funções para
//! conduzir o login interativo.

use crate::client::{SessionStatus, SignInOutcome, TelegramClient, UserInfo};
use crate::error::{Error, Result};

/// Recupera o estado da sessão após (re)abrir o aplicativo.
///
/// - `Valid`: logado e pronto.
/// - `Revoked`: o Telegram encerrou a sessão (pedir novo login).
pub async fn recover(client: &TelegramClient) -> Result<SessionStatus> {
    if !client.is_authorized().await? {
        return Ok(SessionStatus::Revoked);
    }
    client.validate_session().await
}

/// Login completo com telefone + código (+ senha 2FA, se necessária).
pub async fn login_with_code(
    client: &TelegramClient,
    phone: &str,
    code: &str,
    password: Option<&str>,
) -> Result<UserInfo> {
    let token = client.send_code(phone).await?;
    match client.sign_in(&token, code).await? {
        SignInOutcome::Done => {}
        SignInOutcome::PasswordRequired(pt) => {
            let pw = password.ok_or_else(|| Error::Auth("senha de duas etapas necessária".to_string()))?;
            client.check_password(pt, pw).await?;
        }
    }
    client.get_me().await
}
