//! Cliente Telegram (MTProto via grammers): conexão, autenticação, sessão e canais.

use crate::credentials::Credentials;
use crate::error::{classify_invocation, Error, Result};
use crate::index::CloudPart;
use crate::media::{document_info, ChatRef, DocumentInfo};
use crate::session::SessionStore;
use crate::transfer::{Limiter, TransferConfig};
use grammers_client::client::{LoginToken, PasswordToken};
use grammers_client::peer::Peer;
use grammers_client::session::storages::SqliteSession;
use grammers_client::sender::SenderPool;
use grammers_client::tl;
use grammers_client::{Client, SignInError};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// Resultado do passo de código de login.
#[derive(Debug)]
pub enum SignInOutcome {
    Done,
    PasswordRequired(PasswordToken),
}

/// Estado da sessão após validação.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatus {
    Valid,
    Revoked,
}

/// Usuário autenticado.
#[derive(Debug, Clone)]
pub struct UserInfo {
    pub id: i64,
    pub first_name: String,
    pub last_name: String,
    pub username: String,
    pub phone: String,
}

/// Um canal/grupo acessível à conta autenticada.
#[derive(Debug, Clone)]
pub struct ChannelInfo {
    pub chat: ChatRef,
    pub title: String,
    pub username: Option<String>,
    pub is_creator: bool,
    pub is_admin: bool,
    /// Peer transiente (para iterar mensagens); não é serializado.
    pub input_peer: tl::enums::InputPeer,
}

/// Contadores de uma varredura de canal.
#[derive(Debug, Default, Clone, Copy)]
pub struct ScanStats {
    pub seen: i64,
    pub docs: i64,
}

pub struct TelegramClient {
    client: Client,
    runner: tokio::task::JoinHandle<()>,
    credentials: Credentials,
}

impl TelegramClient {
    pub async fn connect(
        credentials: &Credentials,
        session: Arc<SqliteSession>,
    ) -> Result<Self> {
        let SenderPool { runner, handle, .. } = SenderPool::new(session, credentials.api_id);
        let client = Client::new(handle);
        let runner_task = tokio::spawn(runner.run());
        Ok(Self {
            client,
            runner: runner_task,
            credentials: credentials.clone(),
        })
    }

    pub fn credentials(&self) -> &Credentials {
        &self.credentials
    }

    /// Acesso ao cliente grammers de baixo nível (para upload/download).
    pub(crate) fn raw_client(&self) -> &Client {
        &self.client
    }

    /// `true` se a chave de autorização está vinculada a uma conta (logado).
    pub async fn is_authorized(&self) -> Result<bool> {
        self.client
            .is_authorized()
            .await
            .map_err(|e| classify_invocation(&e.to_string()))
    }

    /// Valida a sessão com uma chamada barata (`updates.GetState`). Distingue
    /// sessão revogada de erro de rede.
    pub async fn validate_session(&self) -> Result<SessionStatus> {
        match self.client.invoke(&tl::functions::updates::GetState {}).await {
            Ok(_) => Ok(SessionStatus::Valid),
            Err(e) => {
                let msg = e.to_string();
                if crate::error::is_auth_revoked(&msg) {
                    Ok(SessionStatus::Revoked)
                } else {
                    Err(classify_invocation(&msg))
                }
            }
        }
    }

    /// Envia o código de login para o telefone.
    pub async fn send_code(&self, phone: &str) -> Result<LoginToken> {
        self.client
            .request_login_code(phone, &self.credentials.api_hash)
            .await
            .map_err(|e| classify_invocation(&e.to_string()))
    }

    /// Conclui o login com o código recebido.
    pub async fn sign_in(&self, token: &LoginToken, code: &str) -> Result<SignInOutcome> {
        match self.client.sign_in(token, code).await {
            Ok(_) => Ok(SignInOutcome::Done),
            Err(SignInError::PasswordRequired(pt)) => Ok(SignInOutcome::PasswordRequired(pt)),
            Err(e) => Err(Error::Auth(format!("código inválido: {e:?}"))),
        }
    }

    /// Conclui o login com a senha de duas etapas.
    pub async fn check_password(&self, token: PasswordToken, password: &str) -> Result<()> {
        self.client
            .check_password(token, password)
            .await
            .map_err(|e| Error::Auth(format!("senha inválida: {e:?}")))?;
        Ok(())
    }

    pub async fn get_me(&self) -> Result<UserInfo> {
        let user = self
            .client
            .get_me()
            .await
            .map_err(|e| classify_invocation(&e.to_string()))?;
        let id = match &user.raw {
            tl::enums::User::User(u) => u.id,
            _ => 0,
        };
        Ok(UserInfo {
            id,
            first_name: user.first_name().map(|s| s.to_string()).unwrap_or_default(),
            last_name: user.last_name().map(|s| s.to_string()).unwrap_or_default(),
            username: user.username().map(|s| s.to_string()).unwrap_or_default(),
            phone: user.phone().map(|s| s.to_string()).unwrap_or_default(),
        })
    }

    pub async fn sign_out(&self) -> Result<()> {
        self.client
            .sign_out()
            .await
            .map_err(|e| classify_invocation(&e.to_string()))?;
        Ok(())
    }

    /// Lista canais e grupos da conta (sem "Mensagens Salvas").
    pub async fn list_channels(&self) -> Result<Vec<ChannelInfo>> {
        let mut out = Vec::new();
        let mut dialogs = self.client.iter_dialogs();
        while let Some(dialog) = dialogs
            .next()
            .await
            .map_err(|e| classify_invocation(&e.to_string()))?
        {
            if let Some(info) = channel_info(dialog.peer().clone()) {
                out.push(info);
            }
        }
        Ok(out)
    }

    /// Varre as mensagens de um canal a partir de `min_id` (exclusivo) e chama
    /// `on_doc` para cada documento/foto encontrado. As mensagens vêm da mais
    /// recente para a mais antiga.
    pub async fn scan_channel<F>(&self, info: &ChannelInfo, min_id: i32, mut on_doc: F) -> Result<ScanStats>
    where
        F: FnMut(DocumentInfo),
    {
        let chat = info.chat.clone();
        let mut messages = self.client.iter_messages(&info.input_peer);
        let mut stats = ScanStats::default();
        while let Some(msg) = messages
            .next()
            .await
            .map_err(|e| classify_invocation(&e.to_string()))?
        {
            let id = msg.id();
            if id <= min_id {
                break;
            }
            stats.seen += 1;
            if let Some(doc) = document_info(&msg, &chat) {
                stats.docs += 1;
                on_doc(doc);
            }
        }
        Ok(stats)
    }
}

impl Drop for TelegramClient {
    fn drop(&mut self) {
        self.runner.abort();
    }
}


/// Extrai `ChannelInfo` de um `Peer`; ignora usuários e canais dos quais saímos.
fn channel_info(peer: Peer) -> Option<ChannelInfo> {
    match peer {
        Peer::Channel(c) => {
            let raw = c.raw;
            if raw.left {
                return None;
            }
            let input_peer = tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
                channel_id: raw.id,
                access_hash: raw.access_hash.unwrap_or(0),
            });
            Some(ChannelInfo {
                chat: ChatRef {
                    kind: "channel".to_string(),
                    id: raw.id.to_string(),
                    hash: raw.access_hash.map(|h| h.to_string()),
                },
                title: raw.title,
                username: raw.username,
                is_creator: raw.creator,
                is_admin: raw.admin_rights.is_some(),
                input_peer,
            })
        }
        Peer::Group(g) => {
            let (id, title, creator, access_hash) = match &g.raw {
                tl::enums::Chat::Chat(c) => (c.id, c.title.clone(), c.creator, None),
                tl::enums::Chat::Channel(c) => (c.id, c.title.clone(), c.creator, c.access_hash),
                _ => return None,
            };
            let input_peer = match access_hash {
                Some(hash) => tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
                    channel_id: id,
                    access_hash: hash,
                }),
                None => tl::enums::InputPeer::Chat(tl::types::InputPeerChat { chat_id: id }),
            };
            Some(ChannelInfo {
                chat: ChatRef {
                    kind: "chat".to_string(),
                    id: id.to_string(),
                    hash: access_hash.map(|h| h.to_string()),
                },
                title,
                username: None,
                is_creator: creator,
                is_admin: false,
                input_peer,
            })
        }
        _ => None,
    }
}

/// Constrói um `InputPeer` a partir de um `ChatRef` salvo no índice.
pub fn input_peer_from_chat(chat: &ChatRef) -> Option<tl::enums::InputPeer> {
    match chat.kind.as_str() {
        "channel" => Some(tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
            channel_id: chat.id.parse().ok()?,
            access_hash: chat.hash.as_deref()?.parse().ok()?,
        })),
        "chat" => Some(tl::enums::InputPeer::Chat(tl::types::InputPeerChat {
            chat_id: chat.id.parse().ok()?,
        })),
        "self" => Some(tl::enums::InputPeer::PeerSelf),
        "user" => Some(tl::enums::InputPeer::User(tl::types::InputPeerUser {
            user_id: chat.id.parse().ok()?,
            access_hash: chat.hash.as_deref()?.parse().ok()?,
        })),
        _ => None,
    }
}

/// Fachada bloqueante: roda o cliente num runtime tokio próprio, para uso a partir
/// de código síncrono (engine/app).
pub struct BlockingTelegramClient {
    rt: tokio::runtime::Runtime,
    inner: TelegramClient,
    config: TransferConfig,
    limiter: Limiter,
}

impl BlockingTelegramClient {
    pub fn connect(credentials: &Credentials, data_dir: &Path) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| Error::Session(format!("não consegui criar o runtime: {e}")))?;
        let session = rt.block_on(SessionStore::new(data_dir).open())?;
        let inner = rt.block_on(TelegramClient::connect(credentials, session))?;
        let config = TransferConfig::default();
        let limiter = Limiter::new(&config);
        Ok(Self {
            rt,
            inner,
            config,
            limiter,
        })
    }

    pub fn config(&self) -> &TransferConfig {
        &self.config
    }

    pub fn is_authorized(&self) -> Result<bool> {
        self.rt.block_on(self.inner.is_authorized())
    }

    pub fn validate_session(&self) -> Result<SessionStatus> {
        self.rt.block_on(self.inner.validate_session())
    }

    pub fn get_me(&self) -> Result<UserInfo> {
        self.rt.block_on(self.inner.get_me())
    }

    pub fn list_channels(&self) -> Result<Vec<ChannelInfo>> {
        self.rt.block_on(self.inner.list_channels())
    }

    /// Baixa um arquivo (lista de partes do índice) para `dest`, com retomada e
    /// integridade. Usa o limitador global.
    pub fn download_file(
        &self,
        parts: &[CloudPart],
        dest: &Path,
        cancel: &AtomicBool,
    ) -> Result<crate::download::DownloadReport> {
        self.rt.block_on(crate::download::download_file(
            &self.inner,
            parts,
            dest,
            &self.config,
            &self.limiter,
            cancel,
        ))
    }

    /// Envia um arquivo local para `peer`, devolvendo as partes para o índice.
    pub fn upload_file(
        &self,
        path: &Path,
        peer: &tl::enums::InputPeer,
        chat: &ChatRef,
        cancel: &AtomicBool,
    ) -> Result<Vec<CloudPart>> {
        self.rt.block_on(crate::upload::upload_file(
            &self.inner,
            path,
            peer,
            chat,
            &self.config,
            &self.limiter,
            cancel,
        ))
    }
}

