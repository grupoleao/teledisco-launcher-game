//! Login interativo do CloudStage no Telegram.
//!
//! Uso:
//! ```powershell
//! $env:CLOUDSTAGE_API_ID = "<seu api_id>"
//! $env:CLOUDSTAGE_API_HASH = "<seu api_hash>"
//! cargo run --example auth
//! ```
//!
//! Ou crie `telegram.json` no diretório de dados (ou `$env:CLOUDSTAGE_DIR`):
//! ```json
//! { "api_id": 12345, "api_hash": "abcdef0123456789abcdef0123456789" }
//! ```

use cloudstage_tg::auth;
use cloudstage_tg::client::{SessionStatus, SignInOutcome, TelegramClient};
use cloudstage_tg::credentials::load_credentials;
use cloudstage_tg::session::SessionStore;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

fn prompt(msg: &str) -> String {
    let mut stdout = io::stdout();
    let _ = stdout.write_all(msg.as_bytes());
    let _ = stdout.flush();
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line).unwrap();
    line.trim().to_string()
}

fn data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("CLOUDSTAGE_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir.trim());
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

#[tokio::main]
async fn main() {
    let dir = data_dir();
    let credentials = match load_credentials(&dir) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };

    let session = SessionStore::new(&dir).open().await.unwrap();
    let client = TelegramClient::connect(&credentials, session).await.unwrap();

    match auth::recover(&client).await {
        Ok(SessionStatus::Valid) => {
            let me = client.get_me().await.unwrap();
            println!(
                "Sessão recuperada: logado como {} @{}",
                [me.first_name, me.last_name].concat(),
                me.username
            );
        }
        Ok(SessionStatus::Revoked) => {
            println!("Sem sessão válida. Faça login.");
            let phone = prompt("Telefone (formato internacional, ex.: +55...): ");
            let token = client.send_code(&phone).await.unwrap();
            let code = prompt("Código recebido: ");
            match client.sign_in(&token, &code).await.unwrap() {
                SignInOutcome::Done => {}
                SignInOutcome::PasswordRequired(pt) => {
                    let pw = prompt("Senha de duas etapas: ");
                    client.check_password(pt, &pw).await.unwrap();
                }
            }
            let me = client.get_me().await.unwrap();
            println!("Autenticado como {} @{}", me.first_name, me.username);
        }
        Err(e) => eprintln!("Erro de rede ao validar sessão: {e}"),
    }
}
