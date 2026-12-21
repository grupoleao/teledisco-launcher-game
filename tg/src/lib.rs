//! `cloudstage-tg` — cliente Telegram (MTProto) do CloudStage Launcher.
//!
//! Responsável por autenticação própria, gerenciamento de sessão, acesso a canais
//! e indexação de documentos. Não depende do Xerife nem da unidade `T:`.
//!
//! Módulos:
//! - [`auth`](crate::auth): fluxo de login em alto nível (código + senha 2FA).
//! - [`client`](crate::client): conexão MTProto e fachadas (async e bloqueante).
//! - [`session`](crate::session): sessão própria persistida.
//! - [`credentials`](crate::credentials): `api_id`/`api_hash` (nunca em log).
//! - [`vault`](crate::vault): DPAPI para segredos.
//! - [`index`](crate::index): índice próprio (arquivos → mensagens).
//! - [`xerife`](crate::xerife): interpretação do índice do Xerife.
//! - [`media`](crate::media): identificação de documentos/mensagens.

pub mod auth;
pub mod client;
pub mod credentials;
pub mod download;
pub mod error;
pub mod index;
pub mod media;
pub mod session;
pub mod transfer;
pub mod upload;
pub mod vault;
pub mod xerife;

pub use client::{
    input_peer_from_chat, BlockingTelegramClient, ChannelInfo, ScanStats, SessionStatus,
    SignInOutcome, TelegramClient, UserInfo,
};
pub use credentials::{load_credentials, save_credentials, Credentials, CREDENTIALS_FILE};
pub use download::{download_file, plan_resume, DownloadReport, PartPlan};
pub use error::{Error, Result};
pub use index::{
    chat_key, normalize_path, sanitize_name, CloudIndex, CloudPart, IndexNode, Origin,
    CLOUD_INDEX_FILE,
};
pub use media::{ChatRef, DocumentInfo};
pub use session::SessionStore;
pub use transfer::{plan_parts, ByteRange, Limiter, TransferConfig, MAX_UPLOAD_CHUNK};
pub use upload::upload_file;
pub use xerife::parse_xerife_index;
